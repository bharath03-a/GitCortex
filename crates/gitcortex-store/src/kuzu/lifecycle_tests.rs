//! Openers and removal of whole stores, with the other process acting at the
//! point where it does the most harm.

use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use tempfile::TempDir;

use super::{
    recovery_tests::{kill_points, StepHook},
    schema_cache_tests::StoreRoot,
    KuzuGraphStore,
};
use crate::{
    branch::{self, RepositoryLock, AFTER_RESOLVE, BEFORE_LOCK},
    lifecycle::{empty_trash, trash_bytes, LifecycleLock, LIFECYCLE_DIR},
    meta::{write_repo_meta_in_dir, RepoMeta, META_FORMAT_VERSION},
    usage::{apply_prune, plan_prune, PrunePlan, PrunePolicy},
};

/// A child process that another test starts shares our locks until it runs its
/// program, so a released lock can stay busy for a moment.
fn soon<T>(mut attempt: impl FnMut() -> Option<T>) -> T {
    for _ in 0..500 {
        if let Some(value) = attempt() {
            return value;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("still busy");
}

fn acquire(repo: &Path) -> RepositoryLock {
    soon(|| RepositoryLock::try_acquire(repo).unwrap())
}

fn legacy_dir(repo: &Path) -> PathBuf {
    branch::data_dir(&branch::legacy_repo_id(repo))
}

fn stable_dir(repo: &Path) -> PathBuf {
    branch::data_dir(&branch::repo_id(repo))
}

/// A store that initialization wipes, because its schema is outdated.
fn write_outdated_store(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("graph.kuzu"), "graph").unwrap();
    fs::write(dir.join("schema_version"), "1").unwrap();
}

fn graph(dir: &Path) -> String {
    fs::read_to_string(dir.join("graph.kuzu")).unwrap()
}

fn remove_store(dir: &Path) {
    let _lock = soon(|| RepositoryLock::try_acquire_for_removal(dir).unwrap());
    branch::remove_store_dir(dir).unwrap();
}

#[test]
fn an_open_store_cannot_be_claimed_for_removal() {
    let _root = StoreRoot::new();
    let [a, b] = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let root = branch::data_root();
    let lock_a = acquire(a.path());
    let lock_b = acquire(b.path());
    let exclusive =
        |lock: &RepositoryLock| LifecycleLock::try_exclusive(&root, lock.repo_id()).unwrap();
    assert!(exclusive(&lock_a).is_none());
    // Sharing is what lets a second opener reach `serve.lock` and its owner.
    assert!(LifecycleLock::try_shared(&root, lock_a.repo_id())
        .unwrap()
        .is_some());

    let id_a = lock_a.repo_id().to_owned();
    drop(lock_a);
    let _removal = soon(|| LifecycleLock::try_exclusive(&root, &id_a).unwrap());
    assert!(exclusive(&lock_b).is_none());
}

#[test]
fn no_store_is_created_while_it_is_being_removed() {
    let _root = StoreRoot::new();
    let repo = tempfile::tempdir().unwrap();
    let id = branch::storage_repo_id(repo.path());
    let removal = LifecycleLock::try_exclusive(&branch::data_root(), &id)
        .unwrap()
        .unwrap();
    assert!(RepositoryLock::try_acquire(repo.path()).unwrap().is_none());
    assert!(!branch::data_dir(&id).exists());
    drop(removal);
    acquire(repo.path());
}

#[test]
fn an_opener_does_not_touch_the_store_that_replaced_the_one_it_chose() {
    let _root = StoreRoot::new();
    let repo = tempfile::tempdir().unwrap();
    write_outdated_store(&legacy_dir(repo.path()));

    let other = Rc::new(RefCell::new(None));
    let (path, held) = (repo.path().to_owned(), other.clone());
    AFTER_RESOLVE.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            remove_store(&legacy_dir(&path));
            *held.borrow_mut() = Some(acquire(&path));
            write_outdated_store(&stable_dir(&path));
        }));
    });
    let Err(error) = KuzuGraphStore::open_for_init(repo.path()) else {
        panic!("opened a store that another process holds");
    };
    assert!(error.to_string().contains("busy"), "{error}");
    assert_eq!(graph(&stable_dir(repo.path())), "graph");
    assert!(!legacy_dir(repo.path()).exists());

    other.borrow_mut().take();
    assert_eq!(acquire(repo.path()).repo_id(), branch::repo_id(repo.path()));
}

#[test]
fn a_store_pruned_by_an_older_gcx_is_not_used_again() {
    pruned_by_an_older_gcx(false);
    // Another opener of the older version had chosen the pruned store.
    pruned_by_an_older_gcx(true);
}

fn pruned_by_an_older_gcx(created_again: bool) {
    let _root = StoreRoot::new();
    let repo = tempfile::tempdir().unwrap();
    write_outdated_store(&legacy_dir(repo.path()));

    let path = repo.path().to_owned();
    BEFORE_LOCK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            // Older versions take only `serve.lock`.
            let dir = legacy_dir(&path);
            let _lock = soon(|| RepositoryLock::try_acquire_in(&dir).unwrap().flatten());
            branch::remove_store_dir(&dir).unwrap();
            write_outdated_store(&stable_dir(&path));
            if created_again {
                fs::create_dir(&dir).unwrap();
            }
        }));
    });
    let lock = acquire(repo.path());
    assert_eq!(lock.repo_id(), branch::repo_id(repo.path()));
    assert_eq!(legacy_dir(repo.path()).exists(), created_again);
}

#[test]
fn an_opener_works_on_the_store_it_locked() {
    let _root = StoreRoot::new();
    let repo = tempfile::tempdir().unwrap();
    write_outdated_store(&legacy_dir(repo.path()));
    let lock = acquire(repo.path());
    assert_eq!(lock.repo_id(), branch::legacy_repo_id(repo.path()));

    // The name now resolves to a store that this lock does not cover.
    write_outdated_store(&stable_dir(repo.path()));
    let store = KuzuGraphStore::open_with_schema_policy(repo.path(), true, lock).unwrap();
    assert_eq!(store.repo_id(), branch::legacy_repo_id(repo.path()));
    assert_eq!(graph(&stable_dir(repo.path())), "graph");
}

/// A store whose checkout is gone, planned for removal.
fn orphan() -> (TempDir, PathBuf, PrunePlan) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("00000000000000aa");
    write_outdated_store(&dir);
    let worktree_root = root.path().join("gone");
    let meta = RepoMeta {
        format: META_FORMAT_VERSION,
        identity_version: branch::IDENTITY_VERSION,
        git_common_dir: worktree_root.join(".git"),
        worktree_root,
        created_at: 100,
        last_opened_at: 100,
        checkout_parent: None,
        temp_volume: None,
        evidence_complete: false,
    };
    write_repo_meta_in_dir(&dir, &meta).unwrap();
    let plan = plan_prune(root.path(), &PrunePolicy::default()).unwrap();
    assert_eq!(plan.items.len(), 1);
    (root, dir, plan)
}

/// Prune, waiting out children of other tests that share its locks.
fn prune(plan: &PrunePlan) {
    soon(|| {
        let report = apply_prune(plan).unwrap();
        report.skipped_locked.is_empty().then_some(())
    });
}

#[test]
fn prune_skips_a_store_that_is_about_to_be_opened() {
    let (root, dir, plan) = orphan();
    let opener = LifecycleLock::try_shared(root.path(), "00000000000000aa")
        .unwrap()
        .unwrap();
    let report = apply_prune(&plan).unwrap();
    assert_eq!(report.skipped_locked, std::slice::from_ref(&dir));
    assert_eq!(graph(&dir), "graph");
    drop(opener);
    prune(&plan);
    assert!(!dir.exists());
    assert_eq!(trash_bytes(root.path()), 0);
}

#[test]
fn a_killed_prune_leaves_a_whole_store_or_none() {
    let (root, dir, plan) = orphan();
    let name = dir.file_name().unwrap();
    let points = kill_points(root.path(), || prune(&plan));
    assert!(!dir.exists());
    let whole = points
        .iter()
        .filter(|point| point.path().join(name).exists());
    assert_eq!(whole.count(), 1);
    assert!(points.len() > 2, "{}", points.len());
    for point in &points {
        let dir = point.path().join(name);
        if dir.exists() {
            assert_eq!(graph(&dir), "graph");
            assert!(dir.join("repo.json").exists() && dir.join("schema_version").exists());
        }
        empty_trash(point.path()).unwrap();
        let trash = point.path().join(LIFECYCLE_DIR).join("trash");
        assert_eq!(fs::read_dir(trash).unwrap().count(), 0);
    }
}

#[test]
fn prune_deletes_in_place_if_the_store_cannot_be_moved() {
    let (root, dir, plan) = orphan();
    fs::write(root.path().join(LIFECYCLE_DIR), "").unwrap();
    prune(&plan);
    assert!(!dir.exists());

    let (_root, dir, plan) = orphan();
    let moved = dir.clone();
    let hook = StepHook::set(move |path| {
        if path == moved {
            return Err(std::io::Error::other("cannot move").into());
        }
        Ok(())
    });
    prune(&plan);
    drop(hook);
    assert!(!dir.exists());
}

#[test]
fn trash_that_another_prune_is_deleting_is_left_to_it() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join(LIFECYCLE_DIR).join("trash/store-1");
    write_outdated_store(&dir);
    let lock = crate::usage::try_lock_store_dir(&dir).unwrap().unwrap();
    assert_eq!(empty_trash(root.path()).unwrap(), 0);
    assert_eq!(graph(&dir), "graph");
    drop(lock);
    soon(|| (empty_trash(root.path()).unwrap() > 0).then_some(()));
    assert!(!dir.exists());
}
