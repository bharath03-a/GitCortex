//! Recovery of files left by a compaction, restore or prune that was killed.
#![cfg(feature = "kuzu-backend")]

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{Duration, SystemTime},
};

use gitcortex_core::{
    graph::{GraphDiff, Node, NodeId, NodeMetadata, Span},
    schema::NodeKind,
    store::GraphStore,
};
use gitcortex_store::{
    branch,
    kuzu::{CompactPhase, KuzuGraphStore, ReclaimOutcome, ReclaimSkip},
    usage::{apply_prune, plan_prune, PrunePolicy},
};
use tempfile::TempDir;

static ENV_LOCK: Mutex<()> = Mutex::new(());
const TS: u64 = 1_700_000_000;

/// One repository with a store of its own.
struct Fixture {
    _lock: MutexGuard<'static, ()>,
    root: TempDir,
    repo: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        std::env::set_var("GCX_STORE_PATH", root.path());
        Self {
            _lock: lock,
            root,
            repo: tempfile::tempdir().unwrap(),
        }
    }

    /// A closed graph holding `names`, claimed as indexed at `abc`.
    fn with_symbols(names: &[&str]) -> Self {
        let fixture = Self::new();
        for name in names {
            fixture.add(name);
        }
        fixture
    }

    fn repo(&self) -> &Path {
        self.repo.path()
    }

    fn dir(&self) -> PathBuf {
        branch::data_dir(&branch::storage_repo_id(self.repo()))
    }

    fn live(&self) -> PathBuf {
        self.dir().join("graph.kuzu")
    }

    fn live_wal(&self) -> PathBuf {
        self.dir().join("graph.kuzu.wal")
    }

    fn backup(&self) -> PathBuf {
        self.dir().join(format!("graph.kuzu.pre-compact-{TS}"))
    }

    fn backup_wal(&self) -> PathBuf {
        self.dir().join(format!("graph.kuzu.pre-compact-{TS}.wal"))
    }

    fn discard(&self) -> PathBuf {
        self.dir().join(format!("graph.kuzu.discard-{TS}"))
    }

    fn staging(&self) -> PathBuf {
        self.dir().join(format!("compact-{TS}"))
    }

    fn add(&self, name: &str) {
        drop(self.add_and_keep_open(name));
    }

    fn add_and_keep_open(&self, name: &str) -> KuzuGraphStore {
        let diff = GraphDiff {
            added_nodes: vec![Node {
                id: NodeId::new(),
                kind: NodeKind::Function,
                name: name.to_owned(),
                qualified_name: format!("crate::{name}"),
                file: PathBuf::from(format!("src/{name}.rs")),
                span: Span {
                    start_line: 1,
                    end_line: 2,
                },
                metadata: NodeMetadata::default(),
            }],
            ..Default::default()
        };
        let mut store = KuzuGraphStore::open(self.repo()).unwrap();
        store.apply_diff("main", &diff).unwrap();
        store.set_last_indexed_sha("main", "abc").unwrap();
        store
    }

    /// Add `name` so that its rows exist only in a nonempty live WAL.
    fn add_in_wal(&self, name: &str) {
        let store = self.add_and_keep_open(name);
        let db = fs::read(self.live()).unwrap();
        let wal = fs::read(self.live_wal()).unwrap();
        assert!(!wal.is_empty());
        drop(store);
        fs::write(self.live(), db).unwrap();
        fs::write(self.live_wal(), wal).unwrap();
    }

    fn assert_holds(&self, names: &[&str]) {
        let store = KuzuGraphStore::open(self.repo()).unwrap();
        let mut found: Vec<_> = store
            .list_all_nodes("main")
            .unwrap()
            .into_iter()
            .filter(|n| n.kind == NodeKind::Function)
            .map(|n| n.name)
            .collect();
        found.sort();
        assert_eq!(found, names);
    }

    fn claim(&self) -> Option<String> {
        branch::read_last_sha(&branch::storage_repo_id(self.repo()), "main").unwrap()
    }

    /// Every file except the lock, whose owner text changes on each open.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fs::read_dir(self.dir())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_file() && !p.ends_with("serve.lock"))
            .map(|p| (p.clone(), fs::read(p).unwrap()))
            .collect()
    }

    fn assert_no_leftovers(&self) {
        for path in [
            self.backup(),
            self.backup_wal(),
            self.discard(),
            self.staging(),
        ] {
            assert!(!path.exists(), "{} is left over", path.display());
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::env::remove_var("GCX_STORE_PATH");
    }
}

fn error_of<T>(result: gitcortex_core::error::Result<T>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(err) => err.to_string(),
    }
}

#[test]
fn orphan_wal_refuses_every_open_and_changes_nothing() {
    let fx = Fixture::with_symbols(&["a"]);
    fs::write(fx.backup_wal(), b"rows this graph may be missing").unwrap();
    let before = fx.files();

    for error in [
        error_of(KuzuGraphStore::open(fx.repo())),
        error_of(KuzuGraphStore::open_for_init(fx.repo())),
        error_of(KuzuGraphStore::open_for_daemon(fx.repo())),
        error_of(KuzuGraphStore::open_for_viz(fx.repo())),
        error_of(KuzuGraphStore::try_open_if_unlocked(fx.repo(), "test")),
        error_of(KuzuGraphStore::compact(fx.repo())),
    ] {
        assert!(error.contains("gcx clean && gcx init"), "{error}");
    }
    let reclaim = KuzuGraphStore::reclaim_with_hook(fx.repo(), 1, |_| Ok(())).unwrap();
    assert_eq!(
        reclaim,
        ReclaimOutcome::Skipped(ReclaimSkip::RecoveryArtifacts)
    );
    assert!(fx.files() == before, "a refused open must not write");
    assert_eq!(fx.claim().as_deref(), Some("abc"));

    branch::wipe_repo_data(&branch::storage_repo_id(fx.repo())).unwrap();
    fx.add("a");
    fx.assert_holds(&["a"]);
}

#[test]
fn restore_refuses_to_choose_between_two_wals() {
    let fx = Fixture::with_symbols(&["a"]);
    fs::rename(fx.live(), fx.backup()).unwrap();
    fs::write(fx.live_wal(), b"one").unwrap();
    fs::write(fx.backup_wal(), b"two").unwrap();
    let before = fx.files();

    let error = error_of(KuzuGraphStore::open(fx.repo()));
    assert!(error.contains("nothing was changed"), "{error}");
    assert!(fx.files() == before);
}

#[test]
fn interrupted_swap_restores_rows_held_only_in_the_wal() {
    // Killed before or after the WAL followed the database aside.
    for wal_moved in [false, true] {
        let fx = Fixture::with_symbols(&["a"]);
        fx.add_in_wal("b");
        fs::create_dir(fx.staging()).unwrap();
        fs::write(fx.staging().join("graph.kuzu"), b"staged").unwrap();
        fs::rename(fx.live(), fx.backup()).unwrap();
        if wal_moved {
            fs::rename(fx.live_wal(), fx.backup_wal()).unwrap();
        }
        fx.assert_holds(&["a", "b"]);
        fx.assert_no_leftovers();
        assert_eq!(fx.claim().as_deref(), Some("abc"));
    }
}

#[test]
fn published_graph_equal_to_its_backup_is_finished_on_open() {
    let fx = Fixture::with_symbols(&["a"]);
    fs::copy(fx.live(), fx.backup()).unwrap();
    fs::write(fx.backup_wal(), b"").unwrap();
    fs::create_dir(fx.staging()).unwrap();
    fx.assert_holds(&["a"]);
    fx.assert_no_leftovers();
    assert_eq!(fx.claim().as_deref(), Some("abc"));
}

#[test]
fn backup_that_differs_from_the_live_graph_is_kept() {
    let fx = Fixture::with_symbols(&["a"]);
    fs::copy(fx.live(), fx.backup()).unwrap();
    let saved = fs::read(fx.backup()).unwrap();
    fx.add("b");
    fs::create_dir(fx.staging()).unwrap();

    fx.assert_holds(&["a", "b"]);
    assert_eq!(fs::read(fx.backup()).unwrap(), saved);
    // Its removal marks the comparison as done, so later opens do not repeat it.
    assert!(!fx.staging().exists());
    let reclaim = KuzuGraphStore::reclaim_with_hook(fx.repo(), 1, |_| Ok(())).unwrap();
    assert_eq!(
        reclaim,
        ReclaimOutcome::Skipped(ReclaimSkip::RecoveryArtifacts)
    );
}

#[test]
fn discarded_backup_is_cleaned_up_and_never_restored() {
    let fx = Fixture::with_symbols(&["a"]);
    let plant = || {
        fs::write(fx.discard(), b"old graph").unwrap();
        fs::write(fx.backup_wal(), b"old wal").unwrap();
        fs::create_dir(fx.staging()).unwrap();
    };
    plant();
    fx.assert_holds(&["a"]);
    fx.assert_no_leftovers();
    assert_eq!(fx.claim().as_deref(), Some("abc"));

    plant();
    fs::remove_file(fx.live()).unwrap();
    let _ = fs::remove_file(fx.live_wal());
    fx.assert_holds(&[]);
    fx.assert_no_leftovers();
    assert_eq!(fx.claim(), None);
}

#[test]
fn staging_leftover_is_removed_and_no_longer_blocks_reclaim() {
    let fx = Fixture::with_symbols(&["a"]);
    fs::create_dir(fx.staging()).unwrap();
    fs::write(fx.staging().join("graph.kuzu"), b"partial copy").unwrap();
    let reclaim = KuzuGraphStore::reclaim_with_hook(fx.repo(), u64::MAX, |_| Ok(())).unwrap();
    assert_eq!(
        reclaim,
        ReclaimOutcome::Skipped(ReclaimSkip::PayloadTooSmall)
    );
    fx.assert_no_leftovers();
    fx.assert_holds(&["a"]);
}

#[test]
fn manual_compaction_publishes_a_sealed_graph() {
    let fx = Fixture::with_symbols(&["a", "b"]);
    let mut seen = Vec::new();
    KuzuGraphStore::compact_with_hook(fx.repo(), |phase| {
        if matches!(phase, CompactPhase::NewInPlace | CompactPhase::Verified) {
            seen.push(phase);
            assert!(!fx.live_wal().exists(), "WAL beside the graph at {phase:?}");
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, [CompactPhase::NewInPlace, CompactPhase::Verified]);
    fx.assert_no_leftovers();
    fx.assert_holds(&["a", "b"]);
}

#[test]
fn prune_counts_the_wal_deleted_with_its_backup() {
    let fx = Fixture::with_symbols(&["a"]);
    fx.add_in_wal("b");
    fs::copy(fx.live(), fx.backup()).unwrap();
    fs::copy(fx.live_wal(), fx.backup_wal()).unwrap();
    let plan = plan_prune(fx.root.path(), &PrunePolicy::default()).unwrap();
    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.removed, plan.bytes);
    assert!(report.skipped_changed.is_empty(), "{report:?}");
    fx.assert_no_leftovers();
}

#[test]
fn prune_finishes_a_discarded_backup() {
    let fx = Fixture::with_symbols(&["a"]);
    fs::write(fx.discard(), b"old graph").unwrap();
    fs::write(fx.backup_wal(), b"old wal").unwrap();
    let plan = plan_prune(fx.root.path(), &PrunePolicy::default()).unwrap();
    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.removed, plan.bytes, "{report:?}");
    fx.assert_no_leftovers();
    fx.assert_holds(&["a"]);
}

/// No checkout was found.
fn unused_for(days: u32) -> gitcortex_store::unrecorded::Policy {
    gitcortex_store::unrecorded::Policy {
        unused_days: days,
        checkouts: Default::default(),
    }
}

#[test]
fn unknown_store_with_a_recent_wal_is_not_old() {
    let fx = Fixture::new();
    let dir = fx.root.path().join("00000000000000aa");
    fs::create_dir(&dir).unwrap();
    let old = SystemTime::now() - Duration::from_secs(45 * 86_400);
    let write = |name: &str, modified: Option<SystemTime>| {
        fs::write(dir.join(name), b"x").unwrap();
        if let Some(time) = modified {
            let file = fs::File::options()
                .write(true)
                .open(dir.join(name))
                .unwrap();
            file.set_modified(time).unwrap();
        }
    };
    let policy = PrunePolicy {
        orphaned: false,
        backups: false,
        unrecorded: Some(unused_for(30)),
    };
    write("graph.kuzu", Some(old));
    write("graph.kuzu.wal", Some(old));
    let plan = plan_prune(fx.root.path(), &policy).unwrap();
    assert_eq!(plan.items.len(), 1);

    // Same size as before, so only its time shows that the store is in use.
    write("graph.kuzu.wal", None);
    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.skipped_changed, vec![dir.clone()]);
    assert!(plan_prune(fx.root.path(), &policy)
        .unwrap()
        .items
        .is_empty());
}

#[test]
fn unfinished_swap_wins_over_a_kept_backup_with_a_later_number() {
    for wal_moved in [false, true] {
        let fx = Fixture::with_symbols(&["a"]);
        // Kept from before the clock was set back.
        let kept = fx
            .dir()
            .join(format!("graph.kuzu.pre-compact-{}", TS + 1000));
        fs::copy(fx.live(), &kept).unwrap();
        let saved = fs::read(&kept).unwrap();
        fx.add_in_wal("b");
        fs::create_dir(fx.staging()).unwrap();
        fs::write(fx.staging().join("graph.kuzu"), b"staged").unwrap();
        fs::rename(fx.live(), fx.backup()).unwrap();
        if wal_moved {
            fs::rename(fx.live_wal(), fx.backup_wal()).unwrap();
        }

        fx.assert_holds(&["a", "b"]);
        fx.assert_no_leftovers();
        assert_eq!(fx.claim().as_deref(), Some("abc"));
        assert_eq!(fs::read(&kept).unwrap(), saved);
    }
}

#[test]
fn a_new_swap_is_numbered_after_every_leftover() {
    let fx = Fixture::with_symbols(&["a"]);
    let future = 9_000_000_000u64;
    let kept = fx.dir().join(format!("graph.kuzu.pre-compact-{future}"));
    fs::copy(fx.live(), &kept).unwrap();
    fx.add("b");
    let expected = fx
        .dir()
        .join(format!("graph.kuzu.pre-compact-{}", future + 1));
    let mut seen = false;
    KuzuGraphStore::compact_with_hook(fx.repo(), |phase| {
        if phase == CompactPhase::OldMovedAside {
            seen = expected.exists();
        }
        Ok(())
    })
    .unwrap();
    assert!(seen);
    assert!(kept.exists() && !expected.exists());
}

#[test]
fn unreadable_backup_is_compared_again_later() {
    let fx = Fixture::with_symbols(&["a"]);
    let good = fs::read(fx.live()).unwrap();
    fs::write(fx.backup(), b"cannot be read").unwrap();
    fs::create_dir(fx.staging()).unwrap();
    fx.assert_holds(&["a"]);
    assert!(fx.staging().exists() && fx.backup().exists());

    fs::write(fx.backup(), good).unwrap();
    fx.assert_holds(&["a"]);
    fx.assert_no_leftovers();
}

#[test]
fn directories_gcx_did_not_name_are_never_deleted() {
    let fx = Fixture::with_symbols(&["a"]);
    let foreign = fx.dir().join("compact-notes");
    fs::create_dir(&foreign).unwrap();
    fs::write(fx.dir().join("graph.kuzu.discard-notes"), b"old").unwrap();
    fx.assert_holds(&["a"]);
    assert!(foreign.exists());
}

/// As 0.8.x left it when killed after publishing the new database and before
/// publishing its WAL. The published file alone lacks rows.
fn partly_published(fx: &Fixture) {
    fx.add_in_wal("b");
    fs::create_dir(fx.staging()).unwrap();
    fs::copy(fx.live(), fx.backup()).unwrap();
    fs::rename(fx.live_wal(), fx.backup_wal()).unwrap();
    fs::copy(fx.backup_wal(), fx.staging().join("graph.kuzu.wal")).unwrap();
}

#[test]
fn graph_published_without_its_wal_is_rolled_back() {
    let fx = Fixture::with_symbols(&["a"]);
    partly_published(&fx);
    fx.assert_holds(&["a", "b"]);
    fx.assert_no_leftovers();
    assert_eq!(fx.claim(), None);
}

#[test]
fn graph_published_without_its_wal_and_written_since_is_not_certified() {
    let fx = Fixture::with_symbols(&["a"]);
    partly_published(&fx);
    fs::copy(fx.backup_wal(), fx.live_wal()).unwrap();
    drop(KuzuGraphStore::open(fx.repo()));
    assert_eq!(fx.claim(), None);
}

#[test]
fn a_wal_is_not_replayed_into_an_unrelated_backup() {
    for with_backup in [true, false] {
        let fx = Fixture::with_symbols(&["a"]);
        if with_backup {
            fs::copy(fx.live(), fx.backup()).unwrap();
        }
        fx.add_in_wal("b");
        fs::remove_file(fx.live()).unwrap();
        let wal = fs::read(fx.live_wal()).unwrap();

        let err = error_of(KuzuGraphStore::open(fx.repo()));
        assert!(err.contains("gcx clean && gcx init"), "{err}");
        assert_eq!(fs::read(fx.live_wal()).unwrap(), wal);
        assert_eq!(fx.backup().exists(), with_backup);
        assert!(!fx.live().exists());
    }
}
