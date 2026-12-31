#![cfg(feature = "kuzu-backend")]

use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{Duration, SystemTime},
};

use fs2::FileExt;
use gitcortex_core::{
    graph::{GraphDiff, Node, NodeId, NodeMetadata, Span},
    schema::NodeKind,
    store::GraphStore,
};
use gitcortex_store::{
    branch::{self, IDENTITY_VERSION},
    checkouts::Folder,
    kuzu::KuzuGraphStore,
    meta::{write_repo_meta_in_dir, RepoMeta, META_FORMAT_VERSION},
    unrecorded::{take_offer, write_offer, Policy, Why, UNUSED_DAYS},
    usage::{apply_prune, plan_prune, PrunePlan, PrunePolicy},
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

/// No checkout is found.
fn unused_for(root: &Path, days: u32) -> gitcortex_store::unrecorded::Policy {
    gitcortex_store::unrecorded::Policy::search(root, days, &[]).unwrap()
}

fn create_store_with_meta(
    root: &Path,
    id: &str,
    worktree_root: PathBuf,
    payload: &[u8],
) -> PathBuf {
    let dir = root.join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("graph.kuzu"), payload).unwrap();
    write_repo_meta_in_dir(
        &dir,
        &RepoMeta {
            format: META_FORMAT_VERSION,
            identity_version: IDENTITY_VERSION,
            worktree_root: worktree_root.clone(),
            git_common_dir: worktree_root.join(".git"),
            created_at: 100,
            last_opened_at: 100,
            checkout_parent: None,
            temp_volume: None,
            evidence_complete: false,
        },
    )
    .unwrap();
    dir
}

#[test]
fn dry_run_deletes_nothing() {
    let guard = StoreRootGuard::new();
    let parent = tempfile::tempdir().unwrap();
    let deleted = parent.path().join("gone-repo");
    let orphan_dir = create_store_with_meta(guard.root(), "orphan1", deleted, b"orphan-data");
    let backup_dir = guard.root().join("abc.bak-1787394447");
    fs::create_dir_all(&backup_dir).unwrap();
    fs::write(backup_dir.join("graph.kuzu"), b"backup-data").unwrap();

    let plan = plan_prune(guard.root(), &PrunePolicy::default()).expect("plan_prune");
    assert_eq!(plan.items.len(), 2);
    assert!(plan.bytes > 0);
    // Dry run must leave everything intact on disk.
    assert!(orphan_dir.exists());
    assert!(backup_dir.exists());
}

#[test]
fn apply_removes_orphaned_only() {
    let guard = StoreRootGuard::new();
    let active_repo = tempfile::tempdir().unwrap();
    let active_dir = create_store_with_meta(
        guard.root(),
        "active1",
        active_repo.path().to_path_buf(),
        b"active-data",
    );

    let parent = tempfile::tempdir().unwrap();
    let orphan_dir = create_store_with_meta(
        guard.root(),
        "orphan1",
        parent.path().join("removed-repo"),
        b"orphan-data",
    );

    let backup_dir = guard.root().join("old.bak-1787394447");
    fs::create_dir_all(&backup_dir).unwrap();
    fs::write(backup_dir.join("graph.kuzu"), b"backup-data").unwrap();

    let policy = PrunePolicy {
        orphaned: true,
        backups: false,
        unrecorded: None,
    };
    let plan = plan_prune(guard.root(), &policy).expect("plan");
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.items[0].0.repo_id, "orphan1");
    assert_eq!(plan.items[0].1, "orphaned");

    let report = apply_prune(&plan).expect("apply");
    assert_eq!(report.removed, plan.bytes);
    assert!(report.skipped_locked.is_empty());
    assert!(!orphan_dir.exists());
    assert!(active_dir.exists());
    assert!(backup_dir.exists());
}

#[test]
fn backup_dirs_need_the_backups_flag() {
    let guard = StoreRootGuard::new();
    let backup_dir = guard.root().join("repo1.bak-1787394447");
    fs::create_dir_all(&backup_dir).unwrap();
    fs::write(backup_dir.join("graph.kuzu"), b"backup-bytes").unwrap();

    let no_backups = plan_prune(
        guard.root(),
        &PrunePolicy {
            orphaned: true,
            backups: false,
            unrecorded: None,
        },
    )
    .unwrap();
    assert!(no_backups.items.is_empty());
}

/// A live store plus a `*.bak-*` directory copied from it.
fn store_with_backup_dir(repo: &Path) -> (PathBuf, PathBuf) {
    drop(add_symbol(repo, "original"));
    let store = branch::data_dir(&branch::storage_repo_id(repo));
    let backup = store.with_extension("bak-1787394447");
    fs::create_dir(&backup).unwrap();
    for name in ["graph.kuzu", "graph.kuzu.wal", "main.sha"] {
        if store.join(name).exists() {
            fs::copy(store.join(name), backup.join(name)).unwrap();
        }
    }
    (store, backup)
}

fn assert_backup_dir_kept(root: &Path, backup: &Path) {
    let graph = fs::read(backup.join("graph.kuzu")).unwrap();
    let report = apply_prune(&plan_prune(root, &PrunePolicy::default()).unwrap()).unwrap();
    assert!(
        report
            .skipped_recovery
            .iter()
            .any(|(p, why)| p == backup && !why.is_empty()),
        "{report:?}"
    );
    assert_eq!(fs::read(backup.join("graph.kuzu")).unwrap(), graph);
}

#[test]
fn backup_dir_removed_only_when_its_store_holds_the_same_graph() {
    let guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().unwrap();
    let (store, backup) = store_with_backup_dir(repo.path());

    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(store.join("serve.lock"))
        .unwrap();
    lock.try_lock_exclusive().unwrap();
    let plan = plan_prune(guard.root(), &BACKUPS_ONLY).unwrap();
    assert_eq!(plan.items.len(), 1);
    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.skipped_locked, vec![backup.clone()]);
    assert!(backup.exists());
    drop(lock);

    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.removed, plan.bytes, "{report:?}");
    assert!(!backup.exists());
    assert!(store.join("graph.kuzu").exists());
}

#[test]
fn backup_dir_survives_a_lost_damaged_or_different_store() {
    let guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().unwrap();
    let (store, backup) = store_with_backup_dir(repo.path());

    drop(add_symbol(repo.path(), "newer"));
    assert_backup_dir_kept(guard.root(), &backup);

    fs::write(store.join("graph.kuzu"), b"not a database").unwrap();
    assert_backup_dir_kept(guard.root(), &backup);

    fs::remove_file(store.join("graph.kuzu")).unwrap();
    assert_backup_dir_kept(guard.root(), &backup);

    fs::remove_dir_all(&store).unwrap();
    assert_backup_dir_kept(guard.root(), &backup);
    assert!(!store.exists(), "prune must not recreate the store");
}

#[test]
fn backup_dir_holding_its_own_recovery_copy_is_kept() {
    let guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().unwrap();
    let (_, backup) = store_with_backup_dir(repo.path());
    fs::write(backup.join("graph.kuzu.pre-compact-5"), b"older graph").unwrap();
    assert_backup_dir_kept(guard.root(), &backup);
}

#[test]
fn prune_rechecks_live_database_before_deleting_recovery_files() {
    let guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().unwrap();
    let dir = create_store_with_meta(
        guard.root(),
        "active1",
        repo.path().to_path_buf(),
        b"live-db",
    );
    let old = dir.join("graph.kuzu.pre-compact-1700000000");
    let wal = dir.join("graph.kuzu.pre-compact-1700000000.wal");
    fs::write(&old, b"old-db").unwrap();
    fs::write(&wal, b"old-wal").unwrap();
    let plan = plan_prune(
        guard.root(),
        &PrunePolicy {
            backups: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(plan.items.len(), 2);

    fs::remove_file(dir.join("graph.kuzu")).unwrap();
    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.removed, 0);
    let kept: Vec<_> = report.skipped_recovery.iter().map(|(p, _)| p).collect();
    assert_eq!(kept, vec![&old, &wal]);
    assert_eq!(fs::read(old).unwrap(), b"old-db");
    assert_eq!(fs::read(wal).unwrap(), b"old-wal");
}

const BACKUPS_ONLY: PrunePolicy = PrunePolicy {
    orphaned: false,
    backups: true,
    unrecorded: None,
};

fn add_symbol(repo: &Path, symbol: &str) -> KuzuGraphStore {
    let diff = GraphDiff {
        added_nodes: vec![Node {
            id: NodeId::new(),
            kind: NodeKind::Function,
            name: symbol.to_owned(),
            qualified_name: format!("crate::{symbol}"),
            file: PathBuf::from(format!("src/{symbol}.rs")),
            span: Span {
                start_line: 1,
                end_line: 2,
            },
            metadata: NodeMetadata::default(),
        }],
        ..Default::default()
    };
    let mut store = KuzuGraphStore::open(repo).unwrap();
    store.apply_diff("main", &diff).unwrap();
    store
}

/// A real graph plus a byte-for-byte recovery copy, as left by a compaction
/// that stopped before removing its backup.
fn graph_with_recovery_copy(repo: &Path) -> (PathBuf, PathBuf) {
    drop(add_symbol(repo, "original"));
    let dir = branch::data_dir(&branch::storage_repo_id(repo));
    let live = dir.join("graph.kuzu");
    let backup = dir.join("graph.kuzu.pre-compact-1700000000");
    fs::copy(&live, &backup).unwrap();
    let live_wal = dir.join("graph.kuzu.wal");
    if live_wal.exists() {
        fs::copy(live_wal, dir.join("graph.kuzu.pre-compact-1700000000.wal")).unwrap();
    }
    (live, backup)
}

fn assert_backup_kept(plan: &gitcortex_store::usage::PrunePlan, backup: &Path) {
    let before = fs::read(backup).unwrap();
    let report = apply_prune(plan).unwrap();
    assert_eq!(report.removed, 0);
    assert!(report.skipped_recovery.iter().any(|(p, _)| p == backup));
    assert!(report.skipped_recovery.iter().all(|(_, r)| !r.is_empty()));
    assert_eq!(fs::read(backup).unwrap(), before);
}

#[test]
fn pre_compact_leftover_removed_when_live_graph_matches_it() {
    let guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().unwrap();
    let (live, backup) = graph_with_recovery_copy(repo.path());
    let wal = backup.with_file_name("graph.kuzu.pre-compact-1700000000.wal");
    fs::write(&wal, b"").unwrap();

    let plan = plan_prune(guard.root(), &BACKUPS_ONLY).unwrap();
    assert_eq!(plan.items.len(), 2);
    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.removed, plan.bytes, "{report:?}");
    assert!(!backup.exists());
    assert!(!wal.exists());
    assert!(live.exists());
    let store = KuzuGraphStore::open(repo.path()).unwrap();
    assert_eq!(
        store
            .lookup_symbol("main", "original", false)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn corrupt_live_graph_preserves_recovery_copy() {
    let guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().unwrap();
    let (live, backup) = graph_with_recovery_copy(repo.path());
    fs::write(&live, b"not a database").unwrap();

    let plan = plan_prune(guard.root(), &BACKUPS_ONLY).unwrap();
    assert_backup_kept(&plan, &backup);
    assert_eq!(fs::read(&live).unwrap(), b"not a database");
}

#[test]
fn unverified_replacement_preserves_recovery_copy() {
    let guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().unwrap();
    let (live, backup) = graph_with_recovery_copy(repo.path());
    // A valid database that lost the original content.
    // Opening restores a visible recovery copy, so hide it while rebuilding.
    let hidden = backup.with_file_name("hidden");
    fs::rename(&backup, &hidden).unwrap();
    fs::remove_file(&live).unwrap();
    drop(add_symbol(repo.path(), "replacement"));
    fs::rename(&hidden, &backup).unwrap();

    let plan = plan_prune(guard.root(), &BACKUPS_ONLY).unwrap();
    assert_backup_kept(&plan, &backup);
}

#[test]
fn live_graph_damaged_after_preview_preserves_recovery_copy() {
    let guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().unwrap();
    let (live, backup) = graph_with_recovery_copy(repo.path());
    let plan = plan_prune(guard.root(), &BACKUPS_ONLY).unwrap();
    assert!(!plan.items.is_empty());
    fs::write(&live, b"damaged after preview").unwrap();
    assert_backup_kept(&plan, &backup);
}

#[test]
fn changes_held_only_in_the_backup_wal_are_compared() {
    let guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().unwrap();
    let (live, backup) = graph_with_recovery_copy(repo.path());
    let live_wal = live.with_file_name("graph.kuzu.wal");
    let read_live = || [&live, &live_wal].map(|path| fs::read(path).unwrap_or_default());
    let write_live = |[db, wal]: [Vec<u8>; 2]| {
        fs::write(&live, db).unwrap();
        fs::write(&live_wal, wal).unwrap();
    };
    let older = read_live();
    fs::remove_file(&backup).unwrap();

    let open = add_symbol(repo.path(), "newer");
    let wal = backup.with_file_name("graph.kuzu.pre-compact-1700000000.wal");
    fs::copy(&live, &backup).unwrap();
    fs::copy(&live_wal, &wal).unwrap();
    assert!(fs::metadata(&wal).unwrap().len() > 0);
    drop(open);
    let newer = read_live();

    write_live(older);
    let plan = plan_prune(guard.root(), &BACKUPS_ONLY).unwrap();
    assert_backup_kept(&plan, &backup);
    assert!(wal.exists());

    write_live(newer);
    let report = apply_prune(&plan).unwrap();
    assert!(!backup.exists(), "{report:?}");
    assert!(!wal.exists());
}

#[test]
fn recovery_wal_without_its_database_is_preserved() {
    let guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().unwrap();
    let (_, backup) = graph_with_recovery_copy(repo.path());
    let wal = backup.with_file_name("graph.kuzu.pre-compact-1700000000.wal");
    fs::write(&wal, b"uncheckpointed changes").unwrap();
    fs::remove_file(&backup).unwrap();

    let plan = plan_prune(guard.root(), &BACKUPS_ONLY).unwrap();
    assert_backup_kept(&plan, &wal);
}

#[test]
fn unknown_dirs_not_pruned_without_flag() {
    let guard = StoreRootGuard::new();
    let unknown_dir = guard.root().join("upgraded-user-repo");
    fs::create_dir_all(&unknown_dir).unwrap();
    fs::write(unknown_dir.join("graph.kuzu"), b"legacy-db").unwrap();

    let plan = plan_prune(guard.root(), &PrunePolicy::default()).unwrap();
    assert!(plan.items.is_empty());

    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.removed, 0);
    assert!(unknown_dir.exists());
}

#[test]
fn only_unused_unrecorded_stores_are_pruned() {
    let guard = StoreRootGuard::new();
    let old_dir = guard.root().join("00000000000000a1");
    let fresh_dir = guard.root().join("00000000000000a2");
    fs::create_dir_all(&old_dir).unwrap();
    fs::create_dir_all(&fresh_dir).unwrap();

    let old_graph = old_dir.join("graph.kuzu");
    let fresh_graph = fresh_dir.join("graph.kuzu");
    fs::write(&old_graph, b"old-unknown-graph").unwrap();
    fs::write(&fresh_graph, b"fresh-unknown-graph").unwrap();

    // Set old_graph mtime to 45 days ago.
    let old_time = SystemTime::now() - Duration::from_secs(45 * 86_400);
    let f = File::options().write(true).open(&old_graph).unwrap();
    f.set_modified(old_time).unwrap();
    drop(f);

    let plan = plan_prune(
        guard.root(),
        &PrunePolicy {
            orphaned: false,
            backups: false,
            unrecorded: Some(unused_for(guard.root(), 30)),
        },
    )
    .unwrap();
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.items[0].0.repo_id, "00000000000000a1");

    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.removed, b"old-unknown-graph".len() as u64);
    assert!(!old_dir.exists());
    assert!(fresh_dir.exists());
}

#[test]
fn locked_dir_skipped() {
    let guard = StoreRootGuard::new();
    let parent = tempfile::tempdir().unwrap();
    let orphan_dir = create_store_with_meta(
        guard.root(),
        "locked-orphan",
        parent.path().join("gone-repo"),
        b"locked-data",
    );

    // Hold exclusive fs2 lock on serve.lock.
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(orphan_dir.join("serve.lock"))
        .unwrap();
    lock_file.try_lock_exclusive().expect("acquire serve.lock");

    let plan = plan_prune(guard.root(), &PrunePolicy::default()).unwrap();
    assert_eq!(plan.items.len(), 1);

    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.removed, 0);
    assert_eq!(report.skipped_locked, vec![orphan_dir.clone()]);
    assert!(orphan_dir.exists());

    // Releasing the lock allows pruning to succeed.
    drop(lock_file);
    let report2 = apply_prune(&plan).unwrap();
    assert_eq!(report2.removed, plan.bytes);
    assert!(report2.skipped_locked.is_empty());
    assert!(!orphan_dir.exists());
}

#[test]
fn unreachable_never_pruned() {
    let guard = StoreRootGuard::new();
    let base = tempfile::tempdir().unwrap();
    let unmounted_repo = base.path().join("unmounted-drive").join("project");
    let unreach_dir =
        create_store_with_meta(guard.root(), "unreach1", unmounted_repo, b"unreach-data");

    let plan = plan_prune(
        guard.root(),
        &PrunePolicy {
            orphaned: true,
            backups: true,
            unrecorded: Some(unused_for(guard.root(), 0)),
        },
    )
    .unwrap();
    assert!(plan.items.is_empty());

    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.removed, 0);
    assert!(unreach_dir.exists());
}

#[test]
fn revived_worktree_and_replaced_backup_survive_stale_plan() {
    let guard = StoreRootGuard::new();
    let repo = tempfile::tempdir().unwrap();
    let revived = repo.path().join("revived");
    let orphan = create_store_with_meta(guard.root(), "gone", revived.clone(), b"original");
    let live = create_store_with_meta(guard.root(), "live", repo.path().to_owned(), b"db");
    let backup = live.join("graph.kuzu.pre-compact-42");
    fs::write(&backup, b"old").unwrap();
    let plan = plan_prune(guard.root(), &PrunePolicy::default()).unwrap();
    assert_eq!(plan.items.len(), 2);
    fs::create_dir(revived).unwrap();
    fs::remove_file(&backup).unwrap();
    fs::create_dir(&backup).unwrap();
    fs::write(backup.join("sentinel"), b"keep").unwrap();
    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.removed, 0);
    assert_eq!(report.skipped_changed.len(), 2);
    assert!(orphan.join("graph.kuzu").is_file());
    assert!(backup.join("sentinel").is_file());
    assert!(plan_prune(guard.root(), &PrunePolicy::default())
        .unwrap()
        .items
        .is_empty());
}

#[test]
fn unknown_directory_without_graph_is_never_a_store_candidate() {
    let guard = StoreRootGuard::new();
    let dir = guard.root().join("00000000000000a3");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("sentinel"), []).unwrap();
    let policy = PrunePolicy {
        unrecorded: Some(unused_for(guard.root(), 0)),
        ..PrunePolicy::default()
    };
    assert!(plan_prune(guard.root(), &policy).unwrap().items.is_empty());
}

#[test]
fn changed_unknown_graph_survives_old_plan() {
    let guard = StoreRootGuard::new();
    let dir = guard.root().join("00000000000000a3");
    fs::create_dir(&dir).unwrap();
    let graph = dir.join("graph.kuzu");
    fs::write(&graph, b"old").unwrap();
    File::open(&graph)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(123456))
        .unwrap();
    let policy = PrunePolicy {
        unrecorded: Some(unused_for(guard.root(), 30)),
        ..PrunePolicy::default()
    };
    let plan = plan_prune(guard.root(), &policy).unwrap();
    assert_eq!(plan.items.len(), 1);
    fs::write(&graph, b"new").unwrap();
    assert_eq!(apply_prune(&plan).unwrap().removed, 0);
    assert_eq!(fs::read(graph).unwrap(), b"new");
}

fn unrecorded_store(root: &Path, name: &str, days_old: u64) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir(&dir).unwrap();
    for file in ["graph.kuzu", "schema_version", "main.sha"] {
        fs::write(dir.join(file), b"old").unwrap();
        set_days_old(&dir.join(file), days_old);
    }
    dir
}

fn set_days_old(file: &Path, days: u64) {
    let time = SystemTime::now() - Duration::from_secs(days * 86_400);
    let file = File::options().write(true).open(file).unwrap();
    file.set_modified(time).unwrap();
}

fn unrecorded_only(policy: Policy) -> PrunePolicy {
    PrunePolicy {
        orphaned: false,
        backups: false,
        unrecorded: Some(policy),
    }
}

fn why(plan: &PrunePlan, dir: &Path) -> Option<Why> {
    let kept = plan.kept.iter();
    kept.clone()
        .find(|kept| kept.store.dir == dir)
        .map(|kept| kept.why.clone())
}

#[test]
fn an_unrecorded_store_of_an_existing_checkout_is_kept() {
    let guard = StoreRootGuard::new();
    let root = guard.root();
    let home = tempfile::tempdir().unwrap();
    let checkout = fs::canonicalize(home.path()).unwrap().join("work/repo");
    fs::create_dir_all(&checkout).unwrap();
    let wanted = unrecorded_store(root, &gitcortex_store::branch::repo_id(&checkout), 400);
    let gone = unrecorded_store(root, "00000000000000b1", 400);

    let folders = [Folder::Home(home.path().to_path_buf())];
    let policy = Policy::search(root, UNUSED_DAYS, &folders).unwrap();
    let plan = plan_prune(root, &unrecorded_only(policy)).unwrap();
    assert_eq!(why(&plan, &wanted), Some(Why::Checkout(checkout)));
    assert_eq!(plan.items.len(), 1);
    apply_prune(&plan).unwrap();
    assert!(wanted.join("graph.kuzu").exists());
    assert!(!gone.exists());
}

#[test]
fn an_unrecorded_store_in_doubt_is_kept() {
    let guard = StoreRootGuard::new();
    let root = guard.root();
    let recent = unrecorded_store(root, "00000000000000c1", 400);
    // Queries change no graph, but every open writes the name of its process.
    fs::write(recent.join("serve.lock"), "serve pid=1").unwrap();
    let odd_file = unrecorded_store(root, "00000000000000c2", 400);
    fs::write(odd_file.join("notes.txt"), "mine").unwrap();
    let odd_name = unrecorded_store(root, "my-store", 400);
    let future = unrecorded_store(root, "00000000000000c3", 400);
    let next_year = SystemTime::now() + Duration::from_secs(365 * 86_400);
    File::open(future.join("graph.kuzu"))
        .unwrap()
        .set_modified(next_year)
        .unwrap();
    let held = unrecorded_store(root, "00000000000000c4", 400);
    let lock = File::create(held.join("serve.lock")).unwrap();
    lock.try_lock_exclusive().unwrap();
    let damaged = unrecorded_store(root, "00000000000000c5", 400);
    fs::write(damaged.join("repo.json"), "{").unwrap();
    set_days_old(&damaged.join("repo.json"), 400);

    let plan = plan_prune(root, &unrecorded_only(unused_for(root, 30))).unwrap();
    assert!(plan.items.is_empty(), "{:?}", plan.items);
    assert_eq!(why(&plan, &recent), Some(Why::UsedRecently));
    assert_eq!(why(&plan, &odd_file), Some(Why::NotRecognized));
    assert_eq!(why(&plan, &odd_name), Some(Why::NotRecognized));
    assert_eq!(why(&plan, &future), Some(Why::UsedRecently));
    assert_eq!(why(&plan, &held), Some(Why::InUse));
    assert_eq!(why(&plan, &damaged), None);

    let default = plan_prune(root, &PrunePolicy::default()).unwrap();
    assert!(default.items.is_empty() && default.kept.is_empty());
}

#[test]
fn an_unrecorded_store_used_after_the_preview_is_kept() {
    let guard = StoreRootGuard::new();
    let root = guard.root();
    let dirs = ["d1", "d2", "d3", "d4", "d5"]
        .map(|end| unrecorded_store(root, &format!("00000000000000{end}"), 400));
    let plan = plan_prune(root, &unrecorded_only(unused_for(root, 30))).unwrap();
    assert_eq!(plan.items.len(), 5);

    let lock = File::create(dirs[0].join("serve.lock")).unwrap();
    lock.try_lock_exclusive().unwrap();
    fs::write(dirs[1].join("serve.lock"), "query pid=1").unwrap();
    fs::write(dirs[2].join("repo.json"), "{}").unwrap();
    // The same size as before.
    fs::write(dirs[3].join("main.sha"), "new").unwrap();
    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.skipped_locked, [dirs[0].clone()]);
    assert_eq!(report.skipped_changed, dirs[1..4]);
    assert_eq!(
        dirs.map(|dir| dir.exists()),
        [true, true, true, true, false]
    );
}

#[test]
fn a_store_that_the_user_names_is_kept() {
    let guard = StoreRootGuard::new();
    let root = guard.root();
    let named = unrecorded_store(root, "00000000000000e1", 400);
    let by_path = unrecorded_store(root, "00000000000000e2", 400);
    let other = unrecorded_store(root, "00000000000000e3", 400);
    let plan = || plan_prune(root, &unrecorded_only(unused_for(root, 30))).unwrap();
    let all = plan();

    for typo in ["00000000000000e", "", "/"] {
        assert!(plan().keeping(&[PathBuf::from(typo)]).is_err(), "{typo}");
    }
    let keep = [PathBuf::from("00000000000000e1"), by_path.join("")];
    let plan = plan().keeping(&keep).unwrap();
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.bytes, all.bytes / 3);
    assert_eq!(why(&plan, &named), Some(Why::Asked));
    // Naming a store that is kept anyway is not an error.
    let plan = plan.keeping(&keep).unwrap();
    apply_prune(&plan).unwrap();
    assert!(named.exists() && by_path.exists() && !other.exists());
}

#[test]
fn only_stores_that_a_preview_offered_are_deleted() {
    let guard = StoreRootGuard::new();
    let root = guard.root();
    let offered = unrecorded_store(root, "00000000000000f1", 400);
    let plan = || plan_prune(root, &unrecorded_only(unused_for(root, 30))).unwrap();
    assert!(plan()
        .only_offered(&take_offer(root).unwrap())
        .items
        .is_empty());

    write_offer(root, &plan()).unwrap();
    let later = unrecorded_store(root, "00000000000000f2", 400);
    let now = plan();
    assert_eq!(now.items.len(), 2);
    let now = now.only_offered(&take_offer(root).unwrap());
    assert_eq!(why(&now, &later), Some(Why::NotOffered));

    assert!(take_offer(root).unwrap().is_empty(), "it counts once");

    write_offer(root, &plan()).unwrap();
    let file = root.join(".lifecycle/offered");
    let offer = fs::read_to_string(&file).unwrap();
    let (time, names) = offer.split_once('\n').unwrap();
    let time: u64 = time.parse().unwrap();
    for other_day in [time - 2 * 86_400, time + 2 * 86_400] {
        fs::write(&file, format!("{other_day}\n{names}")).unwrap();
        assert!(take_offer(root).unwrap().is_empty());
    }
    apply_prune(&now).unwrap();
    assert!(!offered.exists() && later.exists());
}

#[test]
fn a_store_that_appears_during_the_search_is_kept() {
    let guard = StoreRootGuard::new();
    let root = guard.root();
    let policy = unrecorded_only(unused_for(root, 30));
    let new = unrecorded_store(root, "00000000000000f3", 400);
    let plan = plan_prune(root, &policy).unwrap();
    assert!(plan.items.is_empty());
    assert_eq!(why(&plan, &new), Some(Why::New));
}
