//! The checkout or graph changes between a readiness check and the answer. Most
//! cases run without a watcher, so each is also one of a missed file event.
use std::{path::Path, sync::atomic::Ordering, sync::Arc, time::Duration};

use rmcp::{model::CallToolRequestParams, service::RunningService, RoleClient, ServiceExt};
use serde_json::{json, Value};

use super::checkout::{Checkout, CheckoutCache};
use super::helpers::detect_current_branch;
use super::readiness::{changed_sources, inspect_checkout, store_busy};
use super::test_support::{commit_file, git, lock_stores, run_async, TempRepo};
use super::tools::GitCortexServer;
use super::tree_jobs::apply_tree_index;
use super::watcher::spawn_watcher_with;
use gitcortex_store::kuzu::KuzuGraphStore;

struct Session {
    client: RunningService<RoleClient, ()>,
    server: GitCortexServer,
    repo: Arc<TempRepo>,
}

impl Session {
    /// `main` and `same` are indexed at one commit, and `main` is checked out.
    async fn start(repo: Arc<TempRepo>) -> Self {
        let head = commit_file(repo.path(), "a.rs", "pub fn base() {}\n", "one");
        git(repo.path(), &["branch", "same"]);
        let server = GitCortexServer::new_daemon(repo.path()).expect("server");
        for branch in ["main", "same"] {
            let store = server.store_context().store;
            let mut store = store.lock().expect("store");
            apply_tree_index(repo.path(), &mut *store, branch, &head).expect("index");
        }
        let (near, far) = tokio::net::UnixStream::pair().expect("socket pair");
        let serving = server.clone_with_mode(true);
        tokio::spawn(async move {
            if let Ok(service) = serving.serve(near).await {
                let _ = service.waiting().await;
            }
        });
        let client = ().serve(far).await.expect("client");
        Self {
            client,
            server,
            repo,
        }
    }

    async fn lookup(&self, extra: Value) -> Value {
        let mut params = json!({"name": "base"});
        for (key, value) in extra.as_object().expect("object") {
            params[key] = value.clone();
        }
        let arguments = json!({"action": "lookup_symbol", "params": params});
        self.client
            .call_tool(
                CallToolRequestParams::new("gcx")
                    .with_arguments(arguments.as_object().expect("object").clone()),
            )
            .await
            .expect("call")
            .structured_content
            .expect("structured")
    }

    async fn assert_ready(&self) {
        let data = self.lookup(json!({})).await;
        assert_eq!(data["index"]["state"], "ready", "{data}");
        assert_eq!(data["items"].as_array().map(Vec::len), Some(1), "{data}");
    }

    /// Polls without pause until a ready answer has `count` items for `base`.
    /// Once the source no longer has `base`, a ready answer must not list it.
    async fn wait_for_items(&self, count: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let data = self.lookup(json!({})).await;
            if data["index"]["state"] == "ready" && data["status"] != "index_changed" {
                assert_eq!(
                    data["items"].as_array().map(Vec::len),
                    Some(count),
                    "{data}"
                );
                return;
            }
            assert!(tokio::time::Instant::now() < deadline, "not ready: {data}");
        }
    }

    async fn stop(self) {
        self.client.cancel().await.expect("cancel");
    }
}

/// The change is refused when it lands during a call, and seen by the next call
/// when it lands between two calls.
fn change_is_noticed(change: fn(&Path), next_state: &'static str) {
    for during_call in [true, false] {
        run_async(|repo| async move {
            let live = Session::start(repo).await;
            live.assert_ready().await;
            live.assert_ready().await;
            let root = live.repo.path().to_owned();
            if during_call {
                *live.server.mid_call.lock().expect("hook") = Some(Box::new(move || change(&root)));
                let data = live.lookup(json!({})).await;
                assert_eq!(data["status"], "index_changed", "{data}");
                assert!(data.get("items").is_none(), "{data}");
            } else {
                change(&root);
            }
            let data = live.lookup(json!({})).await;
            assert_eq!(data["index"]["state"], next_state, "{data}");
            live.stop().await;
        });
    }
}

const EDIT: &str = "pub fn renamed() {}\n";

#[test]
fn a_commit_is_noticed() {
    change_is_noticed(
        |root| {
            commit_file(root, "a.rs", EDIT, "two");
        },
        "stale",
    );
}

#[test]
fn an_edit_is_noticed() {
    change_is_noticed(
        |root| std::fs::write(root.join("a.rs"), EDIT).expect("edit"),
        "unverified",
    );
}

#[test]
fn a_new_file_is_noticed() {
    change_is_noticed(
        |root| std::fs::write(root.join("new.rs"), EDIT).expect("new"),
        "unverified",
    );
}

#[test]
fn a_staged_edit_is_noticed() {
    change_is_noticed(
        |root| {
            std::fs::write(root.join("a.rs"), EDIT).expect("edit");
            git(root, &["add", "a.rs"]);
        },
        "unverified",
    );
}

#[test]
fn a_checkout_of_another_branch_at_the_same_commit_is_noticed() {
    run_async(|repo| async move {
        let live = Session::start(repo).await;
        live.assert_ready().await;
        let root = live.repo.path().to_owned();
        *live.server.mid_call.lock().expect("hook") = Some(Box::new(move || {
            git(&root, &["switch", "same"]);
        }));
        let data = live.lookup(json!({})).await;
        assert_eq!(data["status"], "index_changed", "{data}");
        let data = live.lookup(json!({})).await;
        assert_eq!(data["index"]["branch"], "same", "{data}");
        assert_eq!(data["index"]["checkout_branch"], "same", "{data}");
        live.stop().await;
    });
}

#[test]
fn a_graph_write_during_the_call_is_noticed() {
    run_async(|repo| async move {
        let live = Session::start(repo).await;
        let revision = live.server.store_context().graph_revision;
        *live.server.mid_call.lock().expect("hook") = Some(Box::new(move || {
            revision.fetch_add(1, Ordering::AcqRel);
        }));
        let data = live.lookup(json!({})).await;
        assert_eq!(data["status"], "index_changed", "{data}");
        live.assert_ready().await;
        live.stop().await;
    });
}

#[test]
fn a_failed_watcher_degrades_a_session_that_was_ready() {
    run_async(|repo| async move {
        let live = Session::start(repo).await;
        live.assert_ready().await;
        let watch = live.server.store_context();
        watch.unhealthy.store(true, Ordering::Release);
        let data = live.lookup(json!({})).await;
        assert_eq!(data["index"]["state"], "degraded", "{data}");
        assert_eq!(data["status"], "index_not_ready", "{data}");
        live.stop().await;
    });
}

/// Polling notices a change seconds late. Until it does, no answer may come
/// from the old graph, and afterwards the new graph must answer.
#[test]
fn a_polling_watcher_never_leaves_an_old_answer_ready() {
    let changes: [fn(&Path); 2] = [
        |root| std::fs::write(root.join("a.rs"), EDIT).expect("edit"),
        |root| {
            commit_file(root, "a.rs", EDIT, "two");
        },
    ];
    for change in changes {
        run_async(|repo| async move {
            let live = Session::start(repo).await;
            let watch = live.server.store_context();
            let watcher = spawn_watcher_with(
                live.repo.path().to_owned(),
                watch.store,
                watch.branch,
                watch.graph_revision,
                watch.unhealthy,
                watch.pending,
                watch.rebuild,
                |_, _| Err(notify::Error::generic("no watches left")),
            );
            live.wait_for_items(1).await;
            change(live.repo.path());
            live.wait_for_items(0).await;
            watcher.abort();
            let _ = watcher.await;
            live.stop().await;
        });
    }
}

/// The committed-graph check ignores the disk, so a wrong remembered name must
/// not send the checked-out branch there.
#[test]
fn a_wrong_remembered_name_cannot_hide_edits() {
    run_async(|repo| async move {
        let live = Session::start(repo).await;
        std::fs::write(live.repo.path().join("a.rs"), EDIT).expect("edit");
        let cache = CheckoutCache::default();
        for scope in ["main", "same"] {
            cache.poison(live.repo.path(), "same");
            let checkout = cache.read_for(live.repo.path(), &[scope.to_owned()]);
            let store = live.server.store_context().store;
            let store = store.lock().expect("store");
            let state = live
                .server
                .scope_readiness(&*store, checkout.as_ref(), scope);
            assert_eq!(state.state, "unverified", "{scope}: {state:?}");
        }
        live.stop().await;
    });
}

#[test]
fn a_checkout_that_moves_during_the_check_is_not_ready() {
    let moves: [fn(&Path); 3] = [
        |root| {
            commit_file(root, "a.rs", EDIT, "two");
        },
        |root| {
            git(root, &["switch", "same"]);
        },
        |root| {
            git(root, &["checkout", "--detach"]);
        },
    ];
    let _stores = lock_stores();
    for change in moves {
        let repo = TempRepo::init();
        let root = repo.path();
        let head = commit_file(root, "a.rs", "pub fn base() {}\n", "one");
        git(root, &["branch", "same"]);
        let mut store = KuzuGraphStore::open(root).expect("store");
        apply_tree_index(root, &mut store, "main", &head).expect("index");
        let check = |change: Option<fn(&Path)>| {
            let checkout = Checkout::read(root);
            inspect_checkout(root, &store, "main", false, checkout.as_ref(), || {
                if let Some(change) = change {
                    change(root);
                }
                changed_sources(root)
            })
        };
        assert_eq!(check(None).state, "ready");
        let state = check(Some(change));
        assert_eq!(state.state, "unavailable", "{state:?}");
        assert!(!state.working_tree_verified && !state.only_uncommitted_edits);
        assert!(state.next_action.contains("changed"), "{state:?}");
    }
}

fn assert_matches_git(cache: &CheckoutCache, root: &Path) {
    for _ in 0..2 {
        let seen = cache.read(root).expect("checkout");
        assert_eq!(Some(seen.branch), detect_current_branch(root));
        let head = std::process::Command::new("git")
            .args(["rev-parse", "--verify", "HEAD"])
            .current_dir(root)
            .output()
            .expect("git");
        let head = head
            .status
            .success()
            .then(|| String::from_utf8_lossy(&head.stdout).trim().to_owned());
        assert_eq!(seen.head, head);
    }
}

#[test]
fn the_cached_checkout_always_matches_git() {
    let repo = TempRepo::init();
    let root = repo.path();
    let cache = CheckoutCache::default();
    assert_matches_git(&cache, root);
    commit_file(root, "a.rs", "pub fn base() {}\n", "one");
    assert_matches_git(&cache, root);
    git(root, &["tag", "main"]);
    assert_matches_git(&cache, root);
    assert_eq!(cache.read(root).expect("checkout").branch, "heads/main");
    git(root, &["pack-refs", "--all"]);
    assert_matches_git(&cache, root);
    git(root, &["tag", "-d", "main"]);
    assert_matches_git(&cache, root);
    git(root, &["switch", "-c", "feat/x"]);
    assert_matches_git(&cache, root);
    commit_file(root, "a.rs", EDIT, "two");
    assert_matches_git(&cache, root);
    git(root, &["checkout", "--detach"]);
    assert_matches_git(&cache, root);
    git(root, &["config", "core.abbrev", "12"]);
    assert_matches_git(&cache, root);
    git(root, &["checkout", "main"]);
    assert_matches_git(&cache, root);

    let linked = TempRepo::bare_tempdir();
    let tree = linked.path().join("tree");
    let path = tree.to_str().expect("utf8");
    git(root, &["worktree", "add", path, "feat/x"]);
    let linked_cache = CheckoutCache::default();
    assert_matches_git(&linked_cache, &tree);
    git(root, &["tag", "feat/x"]);
    assert_matches_git(&linked_cache, &tree);
    commit_file(&tree, "a.rs", "pub fn linked() {}\n", "three");
    assert_matches_git(&linked_cache, &tree);
}

#[test]
fn head_is_read_even_when_its_file_looks_unchanged() {
    let repo = TempRepo::init();
    let root = repo.path();
    commit_file(root, "a.rs", "pub fn base() {}\n", "one");
    git(root, &["branch", "same"]);
    let head = root.join(".git/HEAD");
    let modified = std::fs::metadata(&head)
        .and_then(|meta| meta.modified())
        .expect("mtime");
    let cache = CheckoutCache::default();
    assert_eq!(cache.read(root).expect("checkout").branch, "main");
    std::fs::write(&head, "ref: refs/heads/same\n").expect("HEAD");
    std::fs::File::options()
        .write(true)
        .open(&head)
        .and_then(|file| file.set_modified(modified))
        .expect("restore mtime");
    assert_eq!(cache.read(root).expect("checkout").branch, "same");
}

/// Runs itself in a child process: the environment is shared by all threads.
#[test]
fn an_ambient_git_dir_does_not_name_the_checkout() {
    const ROOT: &str = "GCX_TEST_CHECKOUT_ROOT";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = Path::new(&root);
        let seen = Checkout::read(root).expect("checkout");
        assert_eq!(seen.branch, "main");
        assert_eq!(store_busy(root, "main").target_revision, seen.head);
        return;
    }
    let (repo, other) = (TempRepo::init(), TempRepo::init());
    for repo in [&repo, &other] {
        commit_file(repo.path(), "a.rs", "pub fn base() {}\n", "one");
    }
    commit_file(other.path(), "a.rs", EDIT, "two");
    git(other.path(), &["switch", "-c", "elsewhere"]);
    let child = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", "--nocapture"])
        .arg("mcp::readiness_race_tests::an_ambient_git_dir_does_not_name_the_checkout")
        .env(ROOT, repo.path())
        .env("GIT_DIR", other.path().join(".git"))
        .output()
        .expect("child");
    let log = String::from_utf8_lossy(&child.stdout);
    assert!(child.status.success() && log.contains("1 passed"), "{log}");
}
