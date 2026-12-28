//! Kills and failures at every file step of a swap, rollback, recovery and
//! prune. Copying the store before each step gives the files a SIGKILL there
//! would leave: no graph is open at that point.

use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
};

use gitcortex_core::{
    error::{GitCortexError, Result},
    graph::{GraphDiff, Node, NodeId, NodeMetadata, Span},
    schema::NodeKind,
    store::GraphStore,
};
use kuzu::{Connection, Database, SystemConfig};
use tempfile::TempDir;

use super::{
    recovery::{recover_dir, Recovery},
    schema_cache_tests::StoreRoot,
    values::str_val,
    CompactPhase, KuzuGraphStore,
};
use crate::{
    branch,
    swap::BEFORE_STEP,
    usage::{apply_prune, plan_prune, PrunePolicy},
};

fn func(name: &str) -> Node {
    Node {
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
    }
}

fn add(store: &mut KuzuGraphStore, branch: &str, names: &[String]) {
    let diff = GraphDiff {
        added_nodes: names.iter().map(|name| func(name)).collect(),
        ..Default::default()
    };
    store.apply_diff(branch, &diff).unwrap();
}

fn copy_dir(from: &Path) -> TempDir {
    fn copy_into(from: &Path, to: &Path) {
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                fs::create_dir(&target).unwrap();
                copy_into(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    let copy = tempfile::tempdir().unwrap();
    copy_into(from, copy.path());
    copy
}

/// A closed store with free space to reclaim, whose newest row (`in_wal`) is
/// only in the WAL.
struct Store {
    repo: TempDir,
    dir: PathBuf,
    _root: StoreRoot,
}

impl Store {
    fn new() -> Self {
        let root = StoreRoot::new();
        let repo = tempfile::tempdir().unwrap();
        let mut store = KuzuGraphStore::open(repo.path()).unwrap();
        let gone: Vec<_> = (0..4000).map(|i| format!("gone_{i}")).collect();
        add(&mut store, "gone", &gone);
        add(&mut store, "main", &["in_db".to_owned()]);
        store.set_last_indexed_sha("main", "abc").unwrap();
        store.prune_branches(&|entry| entry.name == "main").unwrap();
        drop(store);

        let mut store = KuzuGraphStore::open(repo.path()).unwrap();
        add(&mut store, "main", &["in_wal".to_owned()]);
        let dir = branch::data_dir(store.repo_id());
        let payload = branch::payload_files_in_dir(&dir);
        let saved = payload.each_ref().map(|path| fs::read(path).unwrap());
        assert!(!saved[1].is_empty(), "the WAL must hold rows");
        drop(store);
        for (path, bytes) in payload.iter().zip(saved) {
            fs::write(path, bytes).unwrap();
        }
        Self {
            repo,
            dir,
            _root: root,
        }
    }

    fn reset_to(&self, saved: &Path) {
        fs::remove_dir_all(&self.dir).unwrap();
        let copy = copy_dir(saved);
        fs::rename(copy.path(), &self.dir).unwrap();
    }
}

pub(super) struct StepHook;

impl StepHook {
    pub(super) fn set(hook: impl FnMut(&Path) -> Result<()> + 'static) -> Self {
        BEFORE_STEP.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Self
    }
}

impl Drop for StepHook {
    fn drop(&mut self) {
        BEFORE_STEP.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Copies of `dir` before each file step `run` takes.
pub(super) fn kill_points(dir: &Path, run: impl FnOnce()) -> Vec<TempDir> {
    let copies = Rc::new(RefCell::new(Vec::new()));
    let hook = {
        let (copies, dir) = (Rc::clone(&copies), dir.to_owned());
        StepHook::set(move |_| {
            copies.borrow_mut().push(copy_dir(&dir));
            Ok(())
        })
    };
    run();
    drop(hook);
    copies.take()
}

/// Every committed row is there, the index claim stands, and nothing is left to
/// block a later reclaim.
fn assert_recovered(dir: &Path, context: &str) {
    assert_eq!(
        recover_dir(dir).unwrap_or_else(|e| panic!("{context}: {e}")),
        Recovery::Usable,
        "{context}"
    );
    let [live_db, _] = branch::payload_files_in_dir(dir);
    let db = Database::new(&live_db, SystemConfig::default().read_only(true)).unwrap();
    let conn = Connection::new(&db).unwrap();
    let mut names: Vec<_> = conn
        .query("MATCH (n:main_nodes) WHERE n.kind = 'function' RETURN n.name")
        .unwrap()
        .map(|row| str_val(&row[0]).unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["in_db", "in_wal"], "{context}");
    let sha = fs::read_to_string(dir.join("main.sha")).ok();
    assert_eq!(sha.as_deref(), Some("abc"), "{context}");
    let leftovers: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("compact-") || n.contains("pre-compact") || n.contains("discard"))
        .collect();
    assert!(leftovers.is_empty(), "{context}: {leftovers:?}");
}

/// Recover each kill point, including when recovery itself is killed.
fn assert_all_recover(points: &[TempDir], context: &str) {
    let recover = |(i, point): (usize, &TempDir)| {
        let context = format!("{context}, killed at step {i}");
        let nested = kill_points(point.path(), || assert_recovered(point.path(), &context));
        for (j, again) in nested.iter().enumerate() {
            assert_recovered(
                again.path(),
                &format!("{context}, recovery killed at step {j}"),
            );
        }
    };
    const THREADS: usize = 4;
    std::thread::scope(|scope| {
        for worker in 0..THREADS {
            let mine = points.iter().enumerate().skip(worker).step_by(THREADS);
            scope.spawn(move || mine.for_each(recover));
        }
    });
}

#[derive(Debug, Clone, Copy)]
enum Mode {
    Manual,
    Reclaim,
}

fn swap(store: &Store, mode: Mode, fail_at: Option<CompactPhase>) -> Result<()> {
    let hook = |phase| {
        if fail_at == Some(phase) {
            return Err(GitCortexError::Store("injected".to_owned()));
        }
        Ok(())
    };
    match mode {
        Mode::Manual => KuzuGraphStore::compact_with_hook(store.repo.path(), hook).map(drop),
        Mode::Reclaim => {
            KuzuGraphStore::reclaim_with_hook(store.repo.path(), 1, hook).map(|outcome| {
                assert!(
                    matches!(outcome, super::ReclaimOutcome::Reclaimed(_)),
                    "{outcome:?}"
                );
            })
        }
    }
}

#[test]
fn a_kill_at_any_step_of_a_swap_or_rollback_loses_nothing() {
    let store = Store::new();
    let saved = copy_dir(&store.dir);
    for mode in [Mode::Manual, Mode::Reclaim] {
        for fail_at in [
            None,
            Some(CompactPhase::Imported),
            Some(CompactPhase::OldMovedAside),
            Some(CompactPhase::NewInPlace),
            Some(CompactPhase::Verified),
        ] {
            store.reset_to(saved.path());
            let context = format!("{mode:?}, failing at {fail_at:?}");
            let points = kill_points(&store.dir, || {
                assert_eq!(
                    swap(&store, mode, fail_at).is_err(),
                    fail_at.is_some(),
                    "{context}"
                );
            });
            assert!(!points.is_empty(), "{context}");
            assert_all_recover(&points, &context);
            assert_recovered(&store.dir, &context);
        }
    }
}

#[test]
fn a_failed_step_in_a_swap_or_rollback_loses_nothing() {
    let store = Store::new();
    let saved = copy_dir(&store.dir);
    for fail_at in [None, Some(CompactPhase::NewInPlace)] {
        let mut wal_restore_failed = false;
        for step in 0.. {
            store.reset_to(saved.path());
            let failed = Rc::new(RefCell::new(None));
            let hook = {
                let (failed, mut taken) = (Rc::clone(&failed), 0);
                StepHook::set(move |path| {
                    taken += 1;
                    if taken == step + 1 {
                        *failed.borrow_mut() = Some(path.to_owned());
                        return Err(GitCortexError::Store("injected step failure".to_owned()));
                    }
                    Ok(())
                })
            };
            let result = swap(&store, Mode::Reclaim, fail_at);
            drop(hook);
            let Some(path) = failed.take() else {
                assert!(step > 5, "only {step} steps were exercised");
                assert_eq!(wal_restore_failed, fail_at.is_some());
                break;
            };
            let context = format!("{} failed, phase {fail_at:?}", path.display());
            assert!(result.is_err(), "{context}");
            // A WAL that could not be restored must hold back its database.
            let [live_db, live_wal] = branch::payload_files_in_dir(&store.dir);
            let is_backup_wal = path.to_string_lossy().ends_with(".wal") && path != live_wal;
            if is_backup_wal && fail_at.is_some() {
                wal_restore_failed = true;
                assert!(!live_db.exists(), "{context}");
            }
            assert_recovered(&store.dir, &context);
        }
    }
}

#[test]
fn a_kill_at_any_step_of_a_prune_loses_nothing() {
    let store = Store::new();
    let [live_db, live_wal] = branch::payload_files_in_dir(&store.dir);
    fs::copy(&live_db, store.dir.join("graph.kuzu.pre-compact-5")).unwrap();
    fs::copy(&live_wal, store.dir.join("graph.kuzu.pre-compact-5.wal")).unwrap();
    // Plan over a root that holds only this store.
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("store");
    fs::rename(copy_dir(&store.dir).path(), &target).unwrap();

    let policy = PrunePolicy {
        orphaned: false,
        backups: true,
        unknown_older_than_days: None,
    };
    let plan = plan_prune(root.path(), &policy).unwrap();
    assert_eq!(plan.items.len(), 2);
    let points = kill_points(&target, || {
        let report = apply_prune(&plan).unwrap();
        assert_eq!(report.removed, plan.bytes, "{report:?}");
    });
    assert_eq!(points.len(), 3);
    // Before its first step prune has decided nothing, so the backup stays.
    assert_all_recover(&points[1..], "prune");
    assert_recovered(&target, "prune");
}

#[test]
fn a_kill_at_any_step_of_restoring_an_older_backup_is_resumed() {
    let store = Store::new();
    let [live_db, live_wal] = branch::payload_files_in_dir(&store.dir);
    let backup = |suffix: &str| store.dir.join(format!("graph.kuzu.pre-compact-7{suffix}"));
    fs::rename(&live_db, backup("")).unwrap();
    fs::rename(&live_wal, backup(".wal")).unwrap();

    let points = kill_points(&store.dir, || {
        assert_eq!(recover_dir(&store.dir).unwrap(), Recovery::Usable);
    });
    assert!(points.len() >= 2, "{}", points.len());
    for dir in points.iter().map(TempDir::path).chain([&*store.dir]) {
        assert_eq!(recover_dir(dir).unwrap(), Recovery::Usable);
        for file in branch::payload_files_in_dir(dir) {
            assert!(fs::metadata(file).unwrap().len() > 0);
        }
        assert!(!dir.join("main.sha").exists());
        assert!(!dir.join("compact-7").exists());
    }
}

const RULES: &str = "0123456789abcdef0123456789abcdef01234567";

/// Without its WAL, the graph may still hold symbols of deleted files. Only a
/// marker that matches neither its old rules nor "no rules" gets them replaced.
fn assert_uncertifiable_without_wal(dir: &Path, branch: &str) {
    let [live_db, live_wal] = branch::payload_files_in_dir(dir);
    assert!(live_db.exists() || !live_wal.exists());
    if live_wal.exists() || !live_db.exists() {
        return;
    }
    assert!(!dir.join(format!("{branch}.sha")).exists());
    let marker = fs::read_to_string(dir.join(format!("{branch}.ignore"))).unwrap();
    assert!(!["", "none", RULES].contains(&marker.trim()), "{marker:?}");
}

#[test]
fn a_store_killed_while_it_is_wiped_is_never_certified_without_its_wal() {
    let store = Store::new();
    fs::write(store.dir.join("main.ignore"), RULES).unwrap();
    let repo_id = store.dir.file_name().unwrap().to_str().unwrap();
    let points = kill_points(&store.dir, || branch::wipe_repo_data(repo_id).unwrap());
    assert!(points.len() > 3, "{}", points.len());
    for point in &points {
        assert_uncertifiable_without_wal(point.path(), "main");
        assert_eq!(recover_dir(point.path()).unwrap(), Recovery::Usable);
    }
}

#[test]
fn a_store_killed_while_it_is_wiped_on_a_full_disk_is_never_certified() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("store");
    fs::create_dir(&dir).unwrap();
    // The name leaves no room for the suffix of a temporary file, so like on a
    // full disk no new marker can be written.
    let branch = "b".repeat(245);
    let marker = dir.join(format!("{branch}.ignore"));
    fs::write(&marker, RULES).unwrap();
    assert!(branch::write_atomic(&marker, b"x").is_err());
    fs::write(dir.join(format!("{branch}.sha")), "abc").unwrap();
    for payload in branch::payload_files_in_dir(&dir) {
        fs::write(payload, "x").unwrap();
    }

    let points = kill_points(&dir, || branch::remove_store_dir(&dir).unwrap());
    assert!(!dir.exists());
    let without_wal = points.iter().filter(|point| {
        let [live_db, live_wal] = branch::payload_files_in_dir(point.path());
        live_db.exists() && !live_wal.exists()
    });
    assert_eq!(without_wal.count(), 1);
    for point in &points {
        assert_uncertifiable_without_wal(point.path(), &branch);
    }
}

#[test]
fn an_empty_rules_marker_does_not_mean_that_there_are_no_rules() {
    let _root = StoreRoot::new();
    branch::write_indexed_ignore_hash("repo", "main", None).unwrap();
    let recorded = || branch::read_indexed_ignore_hash("repo", "main").unwrap();
    assert_eq!(recorded(), Some(None));
    fs::write(branch::indexed_ignore_path("repo", "main"), "").unwrap();
    assert_ne!(recorded(), Some(None));
}
