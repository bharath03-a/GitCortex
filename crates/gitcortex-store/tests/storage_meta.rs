#![cfg(feature = "kuzu-backend")]

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

use gitcortex_core::store::GraphStore;
use gitcortex_store::{
    branch::{self, BranchKind, IDENTITY_VERSION},
    kuzu::KuzuGraphStore,
    meta::{
        self, read_branch_registry, read_repo_meta, record_repo_open_at, write_repo_meta, RepoMeta,
        LAST_OPENED_THROTTLE_SECS, META_FORMAT_VERSION,
    },
    usage::{data_dir_inventory, scan_store_root, EntryClass, RepoStatus},
};
use tempfile::TempDir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct StoreRootGuard {
    _lock: MutexGuard<'static, ()>,
    _dir: TempDir,
    prev: Option<std::ffi::OsString>,
    root: PathBuf,
}

impl StoreRootGuard {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().expect("temp store root");
        let root = dir.path().to_path_buf();
        let prev = std::env::var_os("GCX_STORE_PATH");
        std::env::set_var("GCX_STORE_PATH", &root);
        Self {
            _lock: lock,
            _dir: dir,
            prev,
            root,
        }
    }

    fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for StoreRootGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var("GCX_STORE_PATH", v),
            None => std::env::remove_var("GCX_STORE_PATH"),
        }
    }
}

#[test]
fn meta_written_on_open() {
    let _guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().expect("repo dir");
    fs::create_dir_all(repo.path().join(".git")).expect("create .git dir");

    let store = KuzuGraphStore::open(repo.path()).expect("open store");
    let repo_id = store.repo_id().to_owned();
    drop(store);

    let meta = read_repo_meta(&repo_id)
        .expect("read repo.json")
        .expect("repo.json should exist");
    let expected_root = fs::canonicalize(repo.path()).expect("canonical repo root");
    let expected_common = fs::canonicalize(repo.path().join(".git")).expect("canonical .git");

    assert_eq!(meta.format, META_FORMAT_VERSION);
    assert_eq!(meta.identity_version, IDENTITY_VERSION);
    assert_eq!(meta.worktree_root, expected_root);
    assert_eq!(meta.git_common_dir, expected_common);
    assert!(meta.created_at > 0);
    assert_eq!(meta.created_at, meta.last_opened_at);
}

#[test]
fn meta_last_opened_throttled() {
    let _guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().expect("repo dir");
    let repo_id = branch::storage_repo_id(repo.path());

    let t0 = 1_700_000_000u64;
    let first = record_repo_open_at(&repo_id, repo.path(), t0).expect("first open");
    assert_eq!(first.created_at, t0);
    assert_eq!(first.last_opened_at, t0);

    // Within 3600s window: must NOT rewrite last_opened_at.
    let within = record_repo_open_at(&repo_id, repo.path(), t0 + LAST_OPENED_THROTTLE_SECS - 1)
        .expect("throttled open");
    assert_eq!(within.last_opened_at, t0);
    assert_eq!(within.created_at, t0);

    // At or past 3600s window: updates last_opened_at while preserving created_at.
    let t2 = t0 + LAST_OPENED_THROTTLE_SECS;
    let refreshed = record_repo_open_at(&repo_id, repo.path(), t2).expect("refreshed open");
    assert_eq!(refreshed.created_at, t0);
    assert_eq!(refreshed.last_opened_at, t2);
}

#[cfg(unix)]
#[test]
fn evidence_about_the_checkout_is_recorded_and_restored() {
    use std::os::unix::fs::MetadataExt;
    let _guard = StoreRootGuard::new();
    let parent = tempfile::tempdir().expect("parent dir");
    let checkout = parent.path().join("repo");
    fs::create_dir(&checkout).unwrap();
    let repo_id = branch::storage_repo_id(&checkout);

    let t0 = 1_700_000_000u64;
    let first = record_repo_open_at(&repo_id, &checkout, t0).expect("first open");
    let Some(evidence) = first.checkout_parent else {
        // Containers and filesystems without creation times give none.
        assert_ne!(std::env::consts::OS, "macos", "no evidence");
        return;
    };
    assert_eq!(evidence.inode, fs::metadata(parent.path()).unwrap().ino());
    let second = record_repo_open_at(&repo_id, &checkout, t0 + 1).expect("second open");
    assert_eq!(second, first);

    // As gcx 0.8.1 rewrites it.
    let path = meta::repo_meta_path(&repo_id);
    let mut json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    json.as_object_mut().unwrap().remove("checkout_parent");
    fs::write(&path, json.to_string()).unwrap();
    assert_eq!(
        read_repo_meta(&repo_id).unwrap().unwrap().checkout_parent,
        None
    );
    record_repo_open_at(&repo_id, &checkout, t0 + 2).expect("open within the hour");
    let restored = read_repo_meta(&repo_id).unwrap().unwrap();
    assert_eq!(restored.checkout_parent, Some(evidence));
    assert_eq!(restored.created_at, t0);
}

#[test]
fn a_checkout_replaced_by_a_linked_worktree_updates_the_common_dir_at_once() {
    let _guard = StoreRootGuard::new();
    let parent = tempfile::tempdir().expect("parent dir");
    let main = parent.path().join("main");
    let checkout = parent.path().join("checkout");
    for dir in [&main, &checkout] {
        fs::create_dir(dir).unwrap();
        init_git_repo(dir);
    }
    let repo_id = branch::storage_repo_id(&checkout);
    let t0 = 1_700_000_000u64;
    record_repo_open_at(&repo_id, &checkout, t0).expect("first open");

    fs::remove_dir_all(&checkout).unwrap();
    let path = checkout.to_str().unwrap();
    run_git(&main, &["worktree", "add", "-b", "linked", path]);
    record_repo_open_at(&repo_id, &checkout, t0 + 1).expect("second open");
    assert_eq!(
        read_repo_meta(&repo_id).unwrap().unwrap().git_common_dir,
        fs::canonicalize(main.join(".git")).unwrap()
    );
}

#[test]
fn registry_records_branch_and_detached() {
    let _guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().expect("repo dir");

    let mut store = KuzuGraphStore::open(repo.path()).expect("open store");
    let repo_id = store.repo_id().to_owned();

    // Calling graph_stats exercises ensure_branch; set_last_indexed_sha exercises indexing path.
    let _ = store.graph_stats("main").expect("ensure main");
    store
        .set_last_indexed_sha("feat/auth", "deadbeef1234567890")
        .expect("record feat/auth");
    store
        .set_last_indexed_sha("a1b2c3d", "a1b2c3d4e5f67890")
        .expect("record short-sha detached");
    store
        .set_last_indexed_sha("detached_01234567_a1b2c3d", "a1b2c3d4e5f67890")
        .expect("record worktree detached");
    drop(store);

    let entries = read_branch_registry(&repo_id).expect("read branches.json");
    let by_name: HashMap<&str, &meta::BranchEntry> =
        entries.iter().map(|e| (e.name.as_str(), e)).collect();

    assert_eq!(by_name["main"].kind, BranchKind::Branch);
    assert_eq!(by_name["main"].key, "main");
    assert_eq!(by_name["main"].worktree_id, None);

    assert_eq!(by_name["feat/auth"].kind, BranchKind::Branch);
    assert_eq!(by_name["feat/auth"].key, branch::sanitize("feat/auth"));
    assert_eq!(by_name["feat/auth"].worktree_id, None);

    assert_eq!(by_name["a1b2c3d"].kind, BranchKind::Detached);
    assert_eq!(by_name["a1b2c3d"].worktree_id, None);

    assert_eq!(
        by_name["detached_01234567_a1b2c3d"].kind,
        BranchKind::Detached
    );
    assert_eq!(
        by_name["detached_01234567_a1b2c3d"].worktree_id.as_deref(),
        Some("01234567")
    );
}

#[test]
fn registry_records_commit_key() {
    let _guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().expect("repo dir");

    let mut store = KuzuGraphStore::open(repo.path()).expect("open store");
    let repo_id = store.repo_id().to_owned();
    let full_sha = "0123456789abcdef0123456789abcdef01234567";
    store
        .set_last_indexed_sha(full_sha, full_sha)
        .expect("record commit key");
    drop(store);

    let entries = read_branch_registry(&repo_id).expect("read branches.json");
    let entry = entries
        .iter()
        .find(|e| e.name == full_sha)
        .expect("commit entry recorded");
    assert_eq!(entry.kind, BranchKind::Commit);
    assert_eq!(entry.worktree_id, None);
    assert_eq!(entry.key, branch::sanitize(full_sha));
    assert!(entry.last_indexed_at > 0);
}

#[test]
fn key_kind_distinguishes_commit_detached_branch() {
    let sha1 = "0123456789abcdef0123456789abcdef01234567";
    let sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    assert_eq!(branch::key_kind(sha1), BranchKind::Commit);
    assert_eq!(branch::key_kind(sha256), BranchKind::Commit);

    assert_eq!(branch::key_kind("a1b2c3d"), BranchKind::Detached);
    assert_eq!(branch::key_kind("0123456789ab"), BranchKind::Detached);
    assert_eq!(
        branch::key_kind("detached_deadbeef_a1b2c3d"),
        BranchKind::Detached
    );

    assert_eq!(branch::key_kind("main"), BranchKind::Branch);
    assert_eq!(branch::key_kind("feat/auth"), BranchKind::Branch);
    assert_eq!(branch::key_kind("release/v1.0"), BranchKind::Branch);
    // Short English hex words must remain Branch, not Detached.
    assert_eq!(branch::key_kind("cafe"), BranchKind::Branch);
    assert_eq!(branch::key_kind("dead"), BranchKind::Branch);
    // Uppercase hex is not a git SHA key.
    assert_eq!(branch::key_kind("ABCDEF12"), BranchKind::Branch);
}

#[test]
fn inventory_classifies_every_known_entry() {
    let _guard = StoreRootGuard::new();
    let repo_id = "testrepo00000001";
    let dir = branch::data_dir(repo_id);
    fs::create_dir_all(dir.join("worktrees/wt01")).expect("create worktrees dir");

    // Payload
    fs::write(dir.join("graph.kuzu"), b"db").unwrap();
    fs::write(dir.join("graph.kuzu.wal"), b"wal").unwrap();
    // Durable
    for name in [
        "schema_version",
        "main.sha",
        "main.dirty",
        "main.mutating",
        "main.overlay",
        "main.ignore",
        "main.epoch",
        "main.derivation",
        "main.rebuild",
        "embeddings_main.bin",
        "editor_prompted",
        "repo.json",
        "branches.json",
        "last_branch_gc",
    ] {
        fs::write(dir.join(name), b"x").unwrap();
    }
    // Runtime
    for name in [
        "serve.lock",
        "mcp.sock",
        "daemon.log",
        "calls.jsonl",
        "calls.jsonl.1",
        "last_storage_reclaim",
        "worktrees/wt01/state",
    ] {
        fs::write(dir.join(name), b"r").unwrap();
    }

    let inv = data_dir_inventory(repo_id).expect("inventory");
    assert!(
        !inv.has_unknown(),
        "unexpected unknown entries: {:?}",
        inv.unknown_entries()
    );

    let by_rel: HashMap<PathBuf, EntryClass> = inv
        .entries
        .iter()
        .map(|(p, c)| (p.strip_prefix(&dir).unwrap().to_path_buf(), *c))
        .collect();

    assert_eq!(by_rel[Path::new("graph.kuzu")], EntryClass::Payload);
    assert_eq!(by_rel[Path::new("graph.kuzu.wal")], EntryClass::Payload);

    for name in [
        "schema_version",
        "main.sha",
        "main.dirty",
        "main.mutating",
        "main.overlay",
        "main.ignore",
        "main.epoch",
        "main.derivation",
        "main.rebuild",
        "embeddings_main.bin",
        "editor_prompted",
        "repo.json",
        "branches.json",
        "last_branch_gc",
    ] {
        assert_eq!(by_rel[Path::new(name)], EntryClass::Durable, "for {name}");
    }

    for name in [
        "serve.lock",
        "mcp.sock",
        "daemon.log",
        "calls.jsonl",
        "calls.jsonl.1",
        "last_storage_reclaim",
        "worktrees/wt01/state",
    ] {
        assert_eq!(by_rel[Path::new(name)], EntryClass::Runtime, "for {name}");
    }

    // Closed snapshot contract: returns only Payload + Durable, never Runtime.
    let snap = inv.snapshot_entries().expect("snapshot entries");
    assert_eq!(snap.len(), 16);
    for p in snap {
        let rel = p.strip_prefix(&dir).unwrap();
        assert_ne!(by_rel[rel], EntryClass::Runtime);
    }
}

#[test]
fn unknown_entry_is_reported_not_copied() {
    let _guard = StoreRootGuard::new();
    let repo_id = "testrepo00000002";
    let dir = branch::data_dir(repo_id);
    fs::create_dir_all(dir.join("compact-1700000000")).unwrap();
    fs::write(dir.join("graph.kuzu"), b"db").unwrap();
    fs::write(dir.join("graph.kuzu.pre-compact-1700000000"), b"old").unwrap();
    fs::write(dir.join("stray.tmp"), b"junk").unwrap();

    let inv = data_dir_inventory(repo_id).expect("inventory");
    assert!(inv.has_unknown());
    let unknowns: Vec<PathBuf> = inv
        .unknown_entries()
        .into_iter()
        .map(|p| p.strip_prefix(&dir).unwrap().to_path_buf())
        .collect();
    assert!(unknowns.contains(&PathBuf::from("compact-1700000000")));
    assert!(unknowns.contains(&PathBuf::from("graph.kuzu.pre-compact-1700000000")));
    assert!(unknowns.contains(&PathBuf::from("stray.tmp")));

    // Closed snapshot must refuse while any Unknown entry exists.
    let err = inv
        .snapshot_entries()
        .expect_err("snapshot must refuse when unknown entries exist");
    assert!(err.to_string().contains("unknown entries"));
}

#[test]
fn scan_classifies_active() {
    let guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().expect("active repo");
    let store = KuzuGraphStore::open(repo.path()).expect("open store");
    let repo_id = store.repo_id().to_owned();
    drop(store);

    let usages = scan_store_root(guard.root()).expect("scan");
    assert_eq!(usages.len(), 1);
    assert_eq!(usages[0].repo_id, repo_id);
    assert_eq!(usages[0].status, RepoStatus::Active);
    assert!(usages[0].bytes > 0);
    assert!(usages[0].meta.is_some());
}

#[test]
fn scan_classifies_orphaned() {
    let guard = StoreRootGuard::new();
    let parent = tempfile::tempdir().expect("existing parent");
    let deleted_repo = parent.path().join("deleted-repo");
    fs::create_dir_all(&deleted_repo).unwrap();

    let repo_id = "orphan0000000001";
    write_repo_meta(
        repo_id,
        &RepoMeta {
            format: META_FORMAT_VERSION,
            identity_version: IDENTITY_VERSION,
            worktree_root: deleted_repo.clone(),
            git_common_dir: deleted_repo.join(".git"),
            created_at: 100,
            last_opened_at: 100,
            checkout_parent: None,
        },
    )
    .expect("write meta");
    fs::remove_dir_all(&deleted_repo).unwrap();

    let usages = scan_store_root(guard.root()).expect("scan");
    assert_eq!(usages.len(), 1);
    assert_eq!(usages[0].repo_id, repo_id);
    assert_eq!(usages[0].status, RepoStatus::Orphaned);
}

#[test]
fn missing_parent_is_unreachable() {
    let guard = StoreRootGuard::new();
    let base = tempfile::tempdir().expect("temp base");
    let unmounted_repo = base.path().join("unmounted-volume").join("my-repo");
    // Neither unmounted-volume nor my-repo exists.

    let repo_id = "unreach000000001";
    write_repo_meta(
        repo_id,
        &RepoMeta {
            format: META_FORMAT_VERSION,
            identity_version: IDENTITY_VERSION,
            worktree_root: unmounted_repo.clone(),
            git_common_dir: unmounted_repo.join(".git"),
            created_at: 100,
            last_opened_at: 100,
            checkout_parent: None,
        },
    )
    .expect("write meta");

    let usages = scan_store_root(guard.root()).expect("scan");
    assert_eq!(usages.len(), 1);
    assert_eq!(usages[0].repo_id, repo_id);
    assert_eq!(usages[0].status, RepoStatus::Unreachable);
}

#[test]
fn scan_unknown_without_meta() {
    let guard = StoreRootGuard::new();
    let dir = guard.root().join("legacy0000000001");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("graph.kuzu"), b"legacy-payload").unwrap();

    let usages = scan_store_root(guard.root()).expect("scan");
    assert_eq!(usages.len(), 1);
    assert_eq!(usages[0].repo_id, "legacy0000000001");
    assert_eq!(usages[0].status, RepoStatus::Unknown);
    assert!(usages[0].meta.is_none());
    assert_eq!(usages[0].bytes, b"legacy-payload".len() as u64);
}

#[test]
fn scan_backup_suffix() {
    let guard = StoreRootGuard::new();
    let dir = guard.root().join("x.bak-1787394447");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("graph.kuzu"), b"backup-bytes").unwrap();

    let usages = scan_store_root(guard.root()).expect("scan");
    assert_eq!(usages.len(), 1);
    assert_eq!(usages[0].repo_id, "x.bak-1787394447");
    assert_eq!(usages[0].status, RepoStatus::Backup);
    assert_eq!(usages[0].bytes, b"backup-bytes".len() as u64);
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {:?} failed in {}: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("create repo dir");
    run_git(dir, &["init"]);
    run_git(
        dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
}

#[test]
fn identity_v2_main_linked_and_separate_clones() {
    assert_eq!(IDENTITY_VERSION, 1);
    assert_eq!(branch::IDENTITY_VERSION_V2, 2);

    let base = tempfile::tempdir().expect("tempdir");
    let main_repo = base.path().join("main-repo");
    let linked_wt = base.path().join("linked-wt");
    let clone_repo = base.path().join("clone-repo");

    init_git_repo(&main_repo);
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/wt",
            linked_wt.to_str().unwrap(),
        ],
    );
    run_git(
        base.path(),
        &[
            "clone",
            main_repo.to_str().unwrap(),
            clone_repo.to_str().unwrap(),
        ],
    );

    let main_id = branch::resolve_worktree_identity_v2(&main_repo).expect("main identity");
    let linked_id = branch::resolve_worktree_identity_v2(&linked_wt).expect("linked identity");
    let clone_id = branch::resolve_worktree_identity_v2(&clone_repo).expect("clone identity");

    assert_eq!(main_id.git_common_dir, linked_id.git_common_dir);
    assert_eq!(main_id.common_repo_id, linked_id.common_repo_id);
    assert_ne!(main_id.git_dir, linked_id.git_dir);
    assert_ne!(main_id.worktree_admin_id, linked_id.worktree_admin_id);

    assert_eq!(
        main_id.common_repo_id,
        branch::repo_id(&main_id.git_common_dir)
    );
    assert_eq!(
        main_id.worktree_admin_id,
        branch::worktree_id(&main_id.git_dir)
    );
    assert_eq!(
        linked_id.worktree_admin_id,
        branch::worktree_id(&linked_id.git_dir)
    );
    assert_eq!(main_id.common_repo_id.len(), 16);
    assert_eq!(main_id.worktree_admin_id.len(), 8);
    assert_eq!(linked_id.worktree_admin_id.len(), 8);

    assert_ne!(clone_id.git_common_dir, main_id.git_common_dir);
    assert_ne!(clone_id.common_repo_id, main_id.common_repo_id);
    assert_ne!(clone_id.git_dir, main_id.git_dir);
    assert_ne!(clone_id.worktree_admin_id, main_id.worktree_admin_id);
}

#[test]
fn identity_v2_detached_head_preserves_identity() {
    let base = tempfile::tempdir().expect("tempdir");
    let main_repo = base.path().join("main-repo");
    let linked_wt = base.path().join("linked-wt");
    let detached_wt = base.path().join("detached-wt");

    init_git_repo(&main_repo);
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/detach",
            linked_wt.to_str().unwrap(),
        ],
    );

    let main_attached = branch::resolve_worktree_identity_v2(&main_repo).expect("main attached");
    let linked_attached =
        branch::resolve_worktree_identity_v2(&linked_wt).expect("linked attached");

    run_git(&main_repo, &["checkout", "--detach", "HEAD"]);
    run_git(&linked_wt, &["checkout", "--detach", "HEAD"]);
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "--detach",
            detached_wt.to_str().unwrap(),
            "HEAD",
        ],
    );

    let main_detached = branch::resolve_worktree_identity_v2(&main_repo).expect("main detached");
    let linked_detached =
        branch::resolve_worktree_identity_v2(&linked_wt).expect("linked detached");
    let detached_id = branch::resolve_worktree_identity_v2(&detached_wt).expect("detached wt");

    assert_eq!(main_detached, main_attached);
    assert_eq!(linked_detached, linked_attached);
    assert_eq!(detached_id.git_common_dir, main_attached.git_common_dir);
    assert_eq!(detached_id.common_repo_id, main_attached.common_repo_id);
    assert_ne!(detached_id.git_dir, main_attached.git_dir);
    assert_ne!(
        detached_id.worktree_admin_id,
        main_attached.worktree_admin_id
    );
}

#[cfg(unix)]
#[test]
fn identity_v2_symlink_alias_matches_canonical() {
    let base = tempfile::tempdir().expect("tempdir");
    let main_repo = base.path().join("main-repo");
    let linked_wt = base.path().join("linked-wt");
    let main_alias = base.path().join("main-alias");
    let linked_alias = base.path().join("linked-alias");

    init_git_repo(&main_repo);
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/alias",
            linked_wt.to_str().unwrap(),
        ],
    );
    std::os::unix::fs::symlink(&main_repo, &main_alias).expect("symlink main");
    std::os::unix::fs::symlink(&linked_wt, &linked_alias).expect("symlink linked");

    assert_eq!(
        branch::resolve_worktree_identity_v2(&main_alias).expect("main alias"),
        branch::resolve_worktree_identity_v2(&main_repo).expect("main real")
    );
    assert_eq!(
        branch::resolve_worktree_identity_v2(&linked_alias).expect("linked alias"),
        branch::resolve_worktree_identity_v2(&linked_wt).expect("linked real")
    );
}

#[test]
fn identity_v2_fails_closed_on_invalid_or_mismatched_paths() {
    let base = tempfile::tempdir().expect("tempdir");
    let main_repo = base.path().join("main-repo");
    let linked_wt = base.path().join("linked-wt");
    init_git_repo(&main_repo);
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/fail",
            linked_wt.to_str().unwrap(),
        ],
    );

    // Non-git directory and missing path.
    let non_git = base.path().join("non-git");
    fs::create_dir_all(&non_git).expect("non-git dir");
    assert!(branch::resolve_worktree_identity_v2(&non_git).is_err());
    assert!(branch::resolve_worktree_identity_v2(&base.path().join("missing")).is_err());

    // Subdirectory of a valid worktree is not itself a worktree root.
    let subdir = main_repo.join("nested");
    fs::create_dir_all(&subdir).expect("subdir");
    assert!(branch::resolve_worktree_identity_v2(&subdir).is_err());

    // Bare repository is not a worktree.
    let bare_repo = base.path().join("bare.git");
    fs::create_dir_all(&bare_repo).expect("bare dir");
    run_git(&bare_repo, &["init", "--bare"]);
    assert!(branch::resolve_worktree_identity_v2(&bare_repo).is_err());

    // Empty fake .git directory.
    let fake_dir = base.path().join("fake-dir");
    fs::create_dir_all(fake_dir.join(".git")).expect("fake .git");
    assert!(branch::resolve_worktree_identity_v2(&fake_dir).is_err());

    // Spoofed .git file pointing directly to main repo .git (no commondir/backlink).
    let spoof_main = base.path().join("spoof-main");
    fs::create_dir_all(&spoof_main).expect("spoof-main dir");
    fs::write(
        spoof_main.join(".git"),
        format!("gitdir: {}\n", main_repo.join(".git").display()),
    )
    .expect("write spoof-main .git");
    assert!(branch::resolve_worktree_identity_v2(&spoof_main).is_err());

    // Copied linked-worktree .git pointer in a different directory (mismatched backlink).
    let spoof_linked = base.path().join("spoof-linked");
    fs::create_dir_all(&spoof_linked).expect("spoof-linked dir");
    fs::copy(linked_wt.join(".git"), spoof_linked.join(".git")).expect("copy linked .git");
    assert!(branch::resolve_worktree_identity_v2(&spoof_linked).is_err());
}

#[test]
fn identity_v2_rejects_bare_repo_at_dot_git() {
    let base = tempfile::tempdir().expect("tempdir");
    let repo = base.path().join("bare-dot-git-repo");
    let dot_git = repo.join(".git");
    fs::create_dir_all(&dot_git).expect("create repo/.git");
    run_git(&dot_git, &["init", "--bare"]);

    assert!(branch::resolve_worktree_identity_v2(&repo).is_err());
}

#[test]
fn rebuild_attempts_are_bounded_and_expire() {
    let _guard = StoreRootGuard::new();
    let id = "rebuild-attempts";
    let may = |version| branch::may_rebuild(id, "main", version).expect("may");
    let claim = || branch::claim_rebuild(id, "main", 7).expect("claim");
    assert!(claim() && claim());
    branch::release_rebuild(id, "main", 7).expect("release");
    assert!(claim() && claim());
    assert!(!may(7) && !claim());
    assert!(may(8), "another target version starts again");
    assert!(branch::may_rebuild(id, "other", 7).expect("may"));

    let path = branch::rebuild_attempts_path(id, "main");
    let day = branch::REBUILD_ATTEMPTS_EXPIRE;
    let age = |time| {
        let file = fs::File::options().write(true).open(&path).expect("open");
        file.set_modified(time).expect("age");
    };
    age(std::time::SystemTime::now() - day / 2);
    assert!(!may(7));
    age(std::time::SystemTime::now() - day);
    assert!(may(7));
    age(std::time::SystemTime::now() + day);
    assert!(may(7), "a wrong clock must not block rebuilds for good");

    branch::write_derivation_version(id, "main", 7).expect("version");
    assert!(!path.exists(), "a finished rebuild clears the record");
}

#[test]
fn derivation_version_round_trips_per_branch() {
    let _guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().expect("repo");
    let mut store = KuzuGraphStore::open(repo.path()).expect("store");
    assert_eq!(store.index_derivation_version("main").expect("read"), None);
    store
        .set_index_derivation_version("main", 7)
        .expect("write");
    assert_eq!(
        store.index_derivation_version("main").expect("read"),
        Some(7)
    );
    assert_eq!(store.index_derivation_version("other").expect("read"), None);
    let path = branch::derivation_version_path(store.repo_id(), "main");
    fs::write(&path, b"garbage").expect("corrupt");
    assert_eq!(store.index_derivation_version("main").expect("read"), None);
}

#[test]
fn unindexed_files_round_trip_and_damage_is_an_error() {
    use gitcortex_core::graph::UnindexedFile;
    use std::os::unix::ffi::OsStrExt;
    let _guard = StoreRootGuard::new();
    let files = [("a.rs", "denied", true), ("b.rs", "", false)].map(|(path, reason, retry)| {
        UnindexedFile {
            path: path.into(),
            reason: reason.to_owned(),
            retry,
        }
    });
    let odd = UnindexedFile {
        path: std::ffi::OsStr::from_bytes(b"new\nline\xff.rs").into(),
        ..files[0].clone()
    };
    let files = [files.to_vec(), vec![odd]].concat();
    let repo_id = "unindexed-round-trip";
    let read = || branch::read_unindexed_files(repo_id, "feat/x");
    assert!(read().unwrap().is_empty());
    branch::write_unindexed_files(repo_id, "feat/x", &files).unwrap();
    assert_eq!(read().unwrap(), files);
    std::fs::write(branch::unindexed_files_path(repo_id, "feat/x"), "a.rs").unwrap();
    assert!(read().is_err());
    branch::write_unindexed_files(repo_id, "feat/x", &[]).unwrap();
    assert!(!branch::unindexed_files_path(repo_id, "feat/x").exists());
}
