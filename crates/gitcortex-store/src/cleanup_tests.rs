use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, SystemTime},
};

use tempfile::TempDir;

use super::*;
use crate::{
    kuzu::recovery_tests::{kill_points, StepHook},
    kuzu::schema_cache_tests::StoreRoot,
    lifecycle::LifecycleLock,
    meta::{read_repo_meta_in_dir, record_repo_open_at, write_repo_meta_in_dir, FolderId},
};

const T0: u64 = 1_700_000_000;
/// Runs on the days before this one have seen the checkout missing.
const DUE: u64 = T0 + 8 * DAY;

/// A store last used at `T0`, whose checkout is `parent/checkout`. The system
/// has no evidence to offer in containers, so tests skip themselves there.
struct Case {
    _root: StoreRoot,
    /// Not a temporary folder of the system, so only its own identity counts.
    outside: TempDir,
    parent: PathBuf,
    checkout: PathBuf,
    dir: PathBuf,
}

/// A folder that is not below a temporary folder of the system.
fn outside_temp() -> TempDir {
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    fs::create_dir_all(&target).unwrap();
    TempDir::new_in(target).unwrap()
}

fn set_age(dir: &Path, secs: u64) {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
    for entry in fs::read_dir(dir).unwrap() {
        let file = fs::File::open(entry.unwrap().path()).unwrap();
        file.set_modified(time).unwrap();
    }
}

fn add_store(checkout: &Path) -> PathBuf {
    let checkout = fs::canonicalize(checkout).unwrap();
    let id = branch::repo_id(&checkout);
    let dir = branch::data_dir(&id);
    fs::create_dir_all(&dir).unwrap();
    for (name, text) in [
        ("graph.kuzu", "graph"),
        ("schema_version", "1"),
        ("serve.lock", ""),
    ] {
        fs::write(dir.join(name), text).unwrap();
    }
    record_repo_open_at(&id, &checkout, T0).unwrap();
    set_age(&dir, T0);
    dir
}

impl Case {
    fn new() -> Option<Self> {
        Self::below("parent/checkout")
    }

    fn below(path: &str) -> Option<Self> {
        let root = StoreRoot::new();
        let outside = outside_temp();
        let checkout = fs::canonicalize(outside.path()).unwrap().join(path);
        fs::create_dir_all(checkout.join(".git")).unwrap();
        let dir = add_store(&checkout);
        let case = Self {
            _root: root,
            outside,
            parent: checkout.parent().unwrap().to_owned(),
            checkout,
            dir,
        };
        if case.meta().checkout_parent.is_none() {
            assert_ne!(std::env::consts::OS, "macos", "no evidence");
            return None;
        }
        Some(case)
    }

    fn meta(&self) -> RepoMeta {
        read_repo_meta_in_dir(&self.dir).unwrap().unwrap()
    }

    fn change_meta(&self, change: impl FnOnce(&mut RepoMeta)) {
        let mut meta = self.meta();
        change(&mut meta);
        write_repo_meta_in_dir(&self.dir, &meta).unwrap();
        set_age(&self.dir, T0);
    }

    fn delete_checkout(&self) {
        fs::remove_dir_all(&self.checkout).unwrap();
    }

    fn name(&self) -> String {
        self.dir.file_name().unwrap().to_string_lossy().into_owned()
    }

    fn seen(&self) -> Option<Missing> {
        read_missing(&branch::data_root(), &self.name())
    }

    fn assert_kept(&self, why: &str) {
        assert_eq!(graph(&self.dir), "graph", "{why}");
    }
}

fn graph(dir: &Path) -> String {
    fs::read_to_string(dir.join("graph.kuzu")).unwrap_or_default()
}

fn run_at(now: u64) {
    run(&branch::data_root(), now).unwrap();
}

/// One run a day up to `last`.
fn run_daily(last: u64) {
    for day in 0..=(last - T0) / DAY {
        run_at(T0 + day * DAY);
    }
}

/// A child of another test shares our locks until it runs its program.
fn removed(dir: &Path, now: u64) -> bool {
    for _ in 0..200 {
        for day in 0..=8 {
            run_at(now - (8 - day) * DAY);
        }
        if !dir.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

macro_rules! case {
    () => {
        match Case::new() {
            Some(case) => case,
            None => return,
        }
    };
}

#[test]
fn a_store_goes_a_week_after_its_checkout_and_no_other_does() {
    let case = case!();
    let live = outside_temp();
    let live_store = add_store(live.path());
    let unrecorded = branch::data_dir("00000000000000aa");
    fs::create_dir_all(&unrecorded).unwrap();
    fs::write(unrecorded.join("graph.kuzu"), "graph").unwrap();
    set_age(&unrecorded, 1);

    run_daily(DUE);
    case.assert_kept("its checkout exists");
    assert_eq!(case.seen(), None);

    case.delete_checkout();
    let gone = T0 + 10 * DAY;
    for day in 0..7 {
        run_at(gone + day * DAY);
        case.assert_kept("it has not waited long enough");
    }
    run_at(gone + 7 * DAY - 1);
    case.assert_kept("one second is missing");
    assert!(removed(&case.dir, gone + 8 * DAY));
    assert_eq!(graph(&live_store), "graph");
    assert_eq!(graph(&unrecorded), "graph");

    let root = branch::data_root();
    let log = fs::read_to_string(log_path(&root)).unwrap();
    assert!(
        log.contains("\"removing\"") && log.contains("\"removed\""),
        "{log}"
    );
    assert!(log.contains(&case.name()), "{log}");
    assert_eq!(removed_since(&root, 0).0, 1);
    assert_eq!(removed_since(&root, gone + 9 * DAY).0, 0);
    assert!(!lifecycle::missing_path(&root, &case.name()).exists());
}

#[test]
fn a_store_without_a_recorded_folder_is_never_removed() {
    let case = case!();
    case.delete_checkout();
    fs::remove_file(case.dir.join("repo.json")).unwrap();
    run_daily(T0 + 400 * DAY);
    case.assert_kept("nothing tells which checkout it belongs to");

    fs::write(case.dir.join("repo.json"), "{").unwrap();
    set_age(&case.dir, T0);
    run_daily(DUE);
    case.assert_kept("its record is damaged");
}

#[test]
fn an_unmounted_drive_keeps_its_stores() {
    // The mount point disappears, as in /Volumes and with a network share.
    let case = case!();
    let away = case.outside.path().join("away");
    fs::rename(&case.parent, &away).unwrap();
    run_daily(DUE);
    case.assert_kept("no mount point");
    // An empty mount point stays behind.
    fs::create_dir(&case.parent).unwrap();
    run_daily(DUE);
    case.assert_kept("empty mount point");
    // Another drive is mounted there.
    fs::create_dir(case.parent.join("other")).unwrap();
    run_daily(DUE);
    case.assert_kept("other drive");
    // A link to the checkout on a drive.
    fs::remove_dir_all(&case.parent).unwrap();
    fs::rename(&away, &case.parent).unwrap();
    case.delete_checkout();
    std::os::unix::fs::symlink("/nonexistent/drive", &case.checkout).unwrap();
    run_daily(DUE);
    case.assert_kept("dangling link");
    fs::remove_file(&case.checkout).unwrap();
    assert!(removed(&case.dir, DUE));
}

#[test]
fn a_checkout_at_the_top_of_a_drive_keeps_its_store() {
    let case = case!();
    case.delete_checkout();
    case.change_meta(|meta| meta.checkout_parent = None);
    run_daily(DUE);
    case.assert_kept("no parent folder was recorded");
}

#[test]
fn a_folder_that_cannot_be_read_keeps_its_store() {
    use std::os::unix::fs::PermissionsExt;
    let case = case!();
    case.delete_checkout();
    let allow = |mode| {
        fs::set_permissions(&case.parent, fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o000);
    if fs::symlink_metadata(&case.checkout)
        .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
    {
        run_daily(DUE);
        case.assert_kept("permission denied");
    }
    allow(0o755);
}

#[test]
fn a_renamed_checkout_keeps_its_new_store_only() {
    let case = case!();
    let renamed = case.parent.join("renamed");
    fs::rename(&case.checkout, &renamed).unwrap();
    let new_store = add_store(&renamed);
    assert!(removed(&case.dir, DUE));
    assert_eq!(graph(&new_store), "graph");
}

fn temp_case(path: &str) -> Option<(StoreRoot, TempDir, PathBuf, PathBuf)> {
    let root = StoreRoot::new();
    let top = tempfile::tempdir().unwrap();
    let checkout = top.path().join(path);
    fs::create_dir_all(checkout.join(".git")).unwrap();
    let dir = add_store(&checkout);
    let meta = read_repo_meta_in_dir(&dir).unwrap().unwrap();
    if meta.temp_volume.is_none() {
        // A runner may set TMPDIR to a folder that is not a system one.
        assert!(
            std::env::consts::OS != "macos"
                || std::env::var_os("TMPDIR").is_none()
                || !meta.worktree_root.starts_with("/private/var/folders"),
            "no evidence"
        );
        return None;
    }
    Some((root, top, checkout, dir))
}

#[test]
fn in_a_temporary_folder_the_parent_may_be_gone_too() {
    let Some((_root, top, _, dir)) = temp_case("session/scratch/checkout") else {
        return;
    };
    run_daily(DUE);
    assert_eq!(graph(&dir), "graph");
    fs::remove_dir_all(top.path().join("session")).unwrap();
    run_daily(T0 + 6 * DAY);
    assert_eq!(graph(&dir), "graph");
    assert!(removed(&dir, DUE));
}

#[test]
fn a_temporary_folder_of_another_machine_keeps_its_stores() {
    let Some((_root, top, _, dir)) = temp_case("session/checkout") else {
        return;
    };
    let mut meta = read_repo_meta_in_dir(&dir).unwrap().unwrap();
    let volume = meta.temp_volume.unwrap();
    fs::remove_dir_all(top.path().join("session")).unwrap();
    // Also a drive that was mounted in the temporary folder, which records none.
    let other = FolderId {
        inode: volume.inode + 1,
        ..volume
    };
    for temp_volume in [Some(other), None] {
        meta.temp_volume = temp_volume;
        write_repo_meta_in_dir(&dir, &meta).unwrap();
        set_age(&dir, T0);
        run_daily(DUE);
        assert_eq!(graph(&dir), "graph", "{temp_volume:?}");
    }
}

#[test]
fn outside_temporary_folders_the_parent_must_still_be_there() {
    let case = case!();
    fs::remove_dir_all(&case.parent).unwrap();
    run_daily(DUE);
    case.assert_kept("its parent is gone too");
    assert_eq!(case.meta().temp_volume, None);
}

#[test]
fn facts_that_do_not_fit_keep_the_store() {
    type Change = fn(&mut RepoMeta);
    let changes: [(&str, Change); 6] = [
        ("newer format", |meta| meta.format += 1),
        ("other identity", |meta| meta.identity_version += 1),
        ("other checkout", |meta| {
            meta.worktree_root.set_file_name("other");
        }),
        ("relative path", |meta| meta.worktree_root = "gone".into()),
        ("created another time", |meta| {
            if let Some(parent) = meta.checkout_parent.as_mut() {
                parent.created_ns += 1;
            }
        }),
        ("other inode", |meta| {
            if let Some(parent) = meta.checkout_parent.as_mut() {
                parent.inode += 1;
            }
        }),
    ];
    let case = case!();
    case.delete_checkout();
    let good = case.meta();
    for (why, change) in changes {
        case.change_meta(change);
        run_daily(DUE);
        case.assert_kept(why);
        case.change_meta(|meta| *meta = good.clone());
    }
    let unknown = case.dir.join("notes.txt");
    fs::write(&unknown, "mine").unwrap();
    set_age(&case.dir, T0);
    run_daily(DUE);
    case.assert_kept("a file that gcx did not write");
    fs::remove_file(unknown).unwrap();

    let backup = branch::data_dir(&format!("{}.bak-1", case.name()));
    fs::create_dir(&backup).unwrap();
    for file in ["graph.kuzu", "repo.json"] {
        fs::copy(case.dir.join(file), backup.join(file)).unwrap();
    }
    assert!(removed(&case.dir, DUE));
    assert_eq!(graph(&backup), "graph");
}

fn git(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "user.name=Test", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// The case, with its checkout a linked worktree of the returned repository.
fn linked() -> Option<(Case, PathBuf)> {
    let case = Case::new()?;
    let main = case.outside.path().join("main");
    fs::create_dir(&main).unwrap();
    git(&main, &["init", "-b", "main"]);
    git(&main, &["commit", "--allow-empty", "-m", "first"]);
    add_worktree(&case, &main);
    Some((case, main))
}

fn add_worktree(case: &Case, main: &Path) {
    let _ = fs::remove_dir_all(&case.checkout);
    git(main, &["worktree", "prune"]);
    let path = case.checkout.to_str().unwrap();
    git(main, &["worktree", "add", "--detach", path]);
    add_store(&case.checkout);
}

#[test]
fn removed_worktrees_lose_their_store_but_not_their_repository() {
    let Some((case, main)) = linked() else { return };
    let main_store = add_store(&main);
    git(
        &main,
        &["worktree", "remove", case.checkout.to_str().unwrap()],
    );
    assert!(removed(&case.dir, DUE));

    add_worktree(&case, &main);
    case.delete_checkout();
    // Other worktrees that are locked do not matter.
    let other = case.parent.join("other");
    git(
        &main,
        &["worktree", "add", "--detach", other.to_str().unwrap()],
    );
    git(&main, &["worktree", "lock", other.to_str().unwrap()]);
    fs::remove_dir_all(&other).unwrap();
    assert!(removed(&case.dir, DUE));
    assert_eq!(graph(&main_store), "graph");
}

#[test]
fn a_locked_worktree_keeps_its_store() {
    let Some((case, main)) = linked() else { return };
    git(
        &main,
        &["worktree", "lock", case.checkout.to_str().unwrap()],
    );
    case.delete_checkout();
    run_daily(DUE);
    case.assert_kept("locked");

    // The same worktree under another name of its folder, or an unknown one.
    let admin = main.join(".git/worktrees/checkout");
    for target in [
        "../../../../link/Checkout/.git",
        "/gone/che\u{301}ckout/.git",
    ] {
        fs::write(admin.join("gitdir"), format!("{target}\n")).unwrap();
        run_daily(DUE);
        case.assert_kept(target);
    }
    // The path to it cannot be followed.
    let file = case.outside.path().join("file");
    fs::write(&file, "").unwrap();
    let target = file.join("checkout/.git");
    fs::write(admin.join("gitdir"), target.to_str().unwrap()).unwrap();
    run_daily(DUE);
    case.assert_kept("locked, unreadable target");
    fs::write(admin.join("gitdir"), "").unwrap();
    run_daily(DUE);
    case.assert_kept("locked, empty target");
    fs::remove_file(admin.join("gitdir")).unwrap();
    run_daily(DUE);
    case.assert_kept("locked, unknown target");

    fs::remove_file(admin.join("locked")).unwrap();
    assert!(removed(&case.dir, DUE));
}

#[test]
fn a_worktree_of_a_missing_repository_keeps_its_store_unless_both_were_deleted() {
    let Some((case, main)) = linked() else { return };
    case.delete_checkout();
    fs::remove_dir_all(&main).unwrap();
    run_daily(DUE);
    case.assert_kept("its repository may be on an ejected drive");
    let beside = case.parent.join("main/.git");
    case.change_meta(|meta| meta.git_common_dir = beside);
    run_daily(DUE);
    case.assert_kept("its repository may have been renamed");
    drop(case);

    let Some((_root, top, _, dir)) = temp_case("session/checkout") else {
        return;
    };
    let mut meta = read_repo_meta_in_dir(&dir).unwrap().unwrap();
    meta.git_common_dir = meta.worktree_root.with_file_name("main").join(".git");
    write_repo_meta_in_dir(&dir, &meta).unwrap();
    set_age(&dir, T0);
    fs::remove_dir_all(top.path().join("session")).unwrap();
    assert!(removed(&dir, DUE), "both were in the deleted folder");
}

#[test]
fn a_store_in_use_is_kept_and_waits_again() {
    let case = case!();
    case.delete_checkout();
    run_daily(T0 + 6 * DAY);
    // gcx 0.8.3 and newer.
    let shared = LifecycleLock::try_shared(&branch::data_root(), &case.name())
        .unwrap()
        .unwrap();
    run_at(DUE);
    case.assert_kept("open");
    assert_eq!(case.seen(), None);
    drop(shared);

    // Older versions hold only `serve.lock`, for as long as they run.
    run_daily(T0 + 6 * DAY);
    let old = fs::OpenOptions::new()
        .write(true)
        .open(case.dir.join("serve.lock"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&old).unwrap();
    run_at(DUE);
    case.assert_kept("open in an old daemon");
    assert_eq!(case.seen(), None);
    let listed = preview(&branch::data_root(), DUE).unwrap();
    assert_eq!(listed[0].fate, Fate::InUse);
    // A daemon that runs for weeks does not touch any file.
    for day in 9..=40 {
        run_at(T0 + day * DAY);
        assert_eq!(case.seen(), None, "day {day}");
    }
    drop(old);
    let lock = case.dir.join("serve.lock");
    fs::rename(&lock, case.outside.path().join("lock")).unwrap();
    fs::create_dir(&lock).unwrap();
    assert!(branch::is_store_locked(&case.dir));
    fs::remove_dir(&lock).unwrap();
    assert!(!branch::is_store_locked(&case.dir));
    fs::rename(case.outside.path().join("lock"), &lock).unwrap();

    for day in 41..48 {
        run_at(T0 + day * DAY);
        case.assert_kept("the wait starts when the daemon ends");
    }
    assert!(removed(&case.dir, T0 + 48 * DAY));
}

#[test]
fn any_use_starts_the_wait_again() {
    let case = case!();
    case.delete_checkout();
    // An old binary writes its owner to serve.lock and nothing else.
    fs::File::open(case.dir.join("serve.lock"))
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(T0 + 5 * DAY))
        .unwrap();
    run_daily(T0 + 11 * DAY);
    case.assert_kept("used on day 5");
    assert!(removed(&case.dir, T0 + 13 * DAY));

    fs::create_dir_all(&case.checkout).unwrap();
    add_store(&case.checkout);
    lifecycle::forget_missing(&branch::data_root(), &case.name());
    fs::remove_dir_all(&case.checkout).unwrap();
    run_at(T0);
    assert!(case.seen().is_some());
    fs::create_dir_all(&case.checkout).unwrap();
    while RepositoryLock::try_acquire(&case.checkout)
        .unwrap()
        .is_none()
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(case.seen(), None);
}

#[test]
fn a_wrong_clock_does_not_shorten_the_wait() {
    let case = case!();
    case.delete_checkout();
    // Forward, for one run.
    run_daily(T0 + 3 * DAY);
    run_at(T0 + 300 * DAY);
    case.assert_kept("one wrong reading");
    // Back: a sighting in the future does not count.
    let root = branch::data_root();
    let name = case.name();
    run_at(DUE);
    let again = Missing {
        secs: 0,
        last_seen: DUE,
    };
    assert_eq!(case.seen(), Some(again));
    // Many runs in a short time.
    for _ in 0..20 {
        run_at(DUE + 1);
    }
    assert_eq!(case.seen().unwrap().secs, 1);
    case.assert_kept("no time has passed");
    // Used in the future.
    case.change_meta(|meta| meta.last_opened_at = T0 + 50 * DAY);
    run_daily(T0 + 56 * DAY);
    case.assert_kept("used later than now");
    // Damaged sightings count as none.
    fs::write(lifecycle::missing_path(&root, &name), "x").unwrap();
    run_at(T0 + 90 * DAY);
    case.assert_kept("no sightings");
    assert!(removed(&case.dir, T0 + 100 * DAY));
}

#[test]
fn runs_are_claimed_once_a_day() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    assert!(
        !claim_run(root, T0).unwrap(),
        "first use only notes the time"
    );
    assert!(!claim_run(root, T0 + DAY - 1).unwrap());
    assert!(claim_run(root, T0 + DAY).unwrap());
    assert!(!claim_run(root, T0 + DAY).unwrap());
    // The clock was a year ahead.
    fs::write(last_run_path(root), format!("{}", T0 + 365 * DAY)).unwrap();
    assert!(!claim_run(root, T0 + 3 * DAY).unwrap());
    assert!(claim_run(root, T0 + 4 * DAY).unwrap());

    let hung = try_run_lock(root).unwrap().unwrap();
    assert!(!claim_run(root, T0 + 5 * DAY).unwrap());
    drop(hung);
    set_off(root, true).unwrap();
    assert!(!claim_run(root, T0 + 5 * DAY).unwrap());
    assert_eq!(last_run(root), Some(T0 + 4 * DAY));
    assert!(!claim_run(&root.join("missing"), T0).unwrap());
    run(&root.join("missing"), T0).unwrap();
    assert!(!root.join("missing").exists());
}

#[test]
fn hooks_at_the_same_time_claim_one_run() {
    let root = tempfile::tempdir().unwrap();
    claim_run(root.path(), T0).unwrap();
    let claims = std::thread::scope(|scope| {
        let hooks: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| claim_run(root.path(), T0 + DAY).unwrap()))
            .collect();
        hooks
            .into_iter()
            .map(|hook| hook.join().unwrap())
            .filter(|claimed| *claimed)
            .count()
    });
    assert!(claims <= 1, "{claims}");
}

#[test]
fn the_switch_stops_a_run_that_has_started() {
    let case = case!();
    case.delete_checkout();
    run_daily(T0 + 6 * DAY);
    let root = branch::data_root();
    let switch = root.clone();
    BEFORE_REMOVAL.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            // As if the run wrote its record after the switch deleted it.
            fs::write(switch.join(".lifecycle/off"), "").unwrap();
        }));
    });
    run_at(DUE);
    case.assert_kept("switched off");
    run_at(DUE + DAY);
    case.assert_kept("still off");
    assert!(is_off(&root) && case.seen().is_some());
    set_off(&root, false).unwrap();
    assert!(!is_off(&root));
    assert_eq!(case.seen(), None);
    run_at(DUE + 2 * DAY);
    case.assert_kept("the wait starts again");
    assert!(removed(&case.dir, DUE + 20 * DAY));
}

#[test]
fn a_checkout_created_again_before_the_lock_keeps_its_store() {
    let case = case!();
    case.delete_checkout();
    run_daily(T0 + 6 * DAY);
    let checkout = case.checkout.clone();
    BEFORE_REMOVAL.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || fs::create_dir(checkout).unwrap()));
    });
    run_at(DUE);
    case.assert_kept("the checkout is back");
}

#[test]
fn an_opener_during_the_removal_gets_a_whole_new_store() {
    let case = case!();
    case.delete_checkout();
    run_daily(T0 + 6 * DAY);
    let checkout = case.checkout.clone();
    let dir = case.dir.clone();
    let steps = Rc::new(Cell::new(0));
    let opened = Rc::new(RefCell::new(None));
    let (count, kept) = (steps.clone(), opened.clone());
    let hook = StepHook::set(move |_| {
        count.set(count.get() + 1);
        if kept.borrow().is_some() {
            return Ok(());
        }
        // The checkout comes back at the moment the store is moved.
        fs::create_dir_all(&checkout)?;
        let lock = RepositoryLock::try_acquire(&checkout)?;
        if count.get() == 1 {
            assert!(lock.is_none(), "opened a store that is being removed");
            assert_eq!(graph(&dir), "graph");
        }
        if let Some(lock) = lock {
            assert_eq!(graph(&dir), "", "a new store has no old files");
            fs::write(dir.join("graph.kuzu"), "new").unwrap();
            *kept.borrow_mut() = Some(lock);
        }
        Ok(())
    });
    run_at(DUE);
    drop(hook);
    if steps.get() == 0 {
        return; // A child of another test held the lock.
    }
    assert!(opened.borrow().is_some());
    assert_eq!(graph(&case.dir), "new");
}

#[test]
fn a_killed_run_leaves_a_whole_store_or_none() {
    let case = case!();
    case.delete_checkout();
    run_daily(T0 + 6 * DAY);
    let root = branch::data_root();
    let points = kill_points(&root, || run_at(DUE));
    if case.dir.exists() {
        return; // A child of another test held the lock.
    }
    assert!(points.len() > 2, "{}", points.len());
    for (step, point) in points.iter().enumerate() {
        let dir = point.path().join(case.name());
        assert_eq!(dir.exists(), step == 0, "step {step}");
        if step == 0 {
            assert_eq!(graph(&dir), "graph");
            assert!(dir.join("repo.json").exists() && dir.join("schema_version").exists());
        }
        run(point.path(), T0).unwrap();
        let trash = point.path().join(".lifecycle/trash");
        assert!(fs::read_dir(trash).map_or(true, |mut left| left.next().is_none()));
    }
}

#[test]
fn a_store_is_not_removed_without_a_log_a_lock_or_a_place_to_move_it() {
    let state = |name: &str| branch::data_root().join(".lifecycle").join(name);
    let case = case!();
    case.delete_checkout();
    run_daily(T0 + 6 * DAY);
    fs::create_dir(state("cleanup.log")).unwrap();
    assert!(run(&branch::data_root(), DUE).is_err());
    case.assert_kept("no log");
    fs::remove_dir(state("cleanup.log")).unwrap();

    let lock = state("locks").join(format!("{}.lock", case.name()));
    let _ = fs::remove_file(&lock);
    fs::create_dir_all(&lock).unwrap();
    run_at(DUE);
    case.assert_kept("no lifecycle lock");
    fs::remove_dir(&lock).unwrap();

    let trash = state("trash");
    let _ = fs::remove_dir(&trash);
    std::os::unix::fs::symlink("/nonexistent/x", &trash).unwrap();
    run_at(DUE);
    case.assert_kept("no trash folder");
    fs::remove_file(&trash).unwrap();
    assert!(removed(&case.dir, DUE));
}

#[test]
fn two_runs_at_once_do_not_disturb_each_other() {
    let case = case!();
    case.delete_checkout();
    run_daily(T0 + 6 * DAY);
    let root = branch::data_root();
    let other = try_run_lock(&root).unwrap().unwrap();
    run_at(DUE);
    case.assert_kept("another run is active");
    drop(other);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| run(&root, DUE).unwrap());
        }
    });
    assert!(removed(&case.dir, DUE));
    assert_eq!(removed_since(&root, 0).0, 1);
}

#[test]
fn the_preview_changes_nothing_and_says_why() {
    let case = case!();
    let root = branch::data_root();
    assert_eq!(preview(&root, DUE).unwrap(), []);
    case.delete_checkout();
    let listed = preview(&root, T0 + DAY).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].checkout, case.checkout);
    assert_eq!(listed[0].fate, Fate::Waiting(T0 + DAY + WAIT_SECS));
    assert_eq!(case.seen(), None);
    run_daily(T0 + 7 * DAY - 1);
    let seen = case.seen();
    assert_eq!(preview(&root, DUE).unwrap()[0].fate, Fate::Removable);
    assert_eq!(case.seen(), seen);
    case.assert_kept("only a preview");

    case.change_meta(|meta| meta.checkout_parent = None);
    let listed = preview(&root, DUE).unwrap();
    assert!(matches!(listed[0].fate, Fate::Kept(_)), "{listed:?}");
}

/// `gcx storage prune --orphaned` offers what a run would remove, and does not
/// wait.
#[test]
fn prune_offers_the_stores_that_runs_remove() {
    use crate::usage::{plan_prune, PrunePolicy};
    let policy = PrunePolicy {
        orphaned: true,
        backups: false,
        unrecorded: None,
    };
    let offered = || {
        plan_prune(&branch::data_root(), &policy)
            .unwrap()
            .items
            .len()
    };
    if let Some((_root, top, _, dir)) = temp_case("a/b/checkout") {
        fs::write(top.path().join("other"), "").unwrap();
        assert_eq!(offered(), 0);
        fs::remove_dir_all(top.path().join("a")).unwrap();
        assert_eq!(offered(), 1);
        // Another volume was mounted there.
        let mut meta = read_repo_meta_in_dir(&dir).unwrap().unwrap();
        meta.temp_volume = None;
        write_repo_meta_in_dir(&dir, &meta).unwrap();
        assert_eq!(offered(), 0);
        // As gcx 0.8.3 and 0.8.1 record it, which do not notice that.
        meta.evidence_complete = false;
        write_repo_meta_in_dir(&dir, &meta).unwrap();
        assert_eq!(offered(), 1);
        meta.checkout_parent = None;
        write_repo_meta_in_dir(&dir, &meta).unwrap();
        assert_eq!(offered(), 1);
        // A drive that was mounted in the temporary folder.
        fs::create_dir_all(top.path().join("a/b")).unwrap();
        meta.checkout_parent = Some(FolderId {
            inode: 1,
            created_ns: 1,
        });
        write_repo_meta_in_dir(&dir, &meta).unwrap();
        assert_eq!(offered(), 0);
        fs::write(top.path().join("a/b/file"), "").unwrap();
        assert_eq!(offered(), 0);
    }

    let case = case!();
    case.delete_checkout();
    assert_eq!(offered(), 1);
    let good = case.meta();
    case.change_meta(|meta| meta.checkout_parent = None);
    assert_eq!(offered(), 0, "the checkout was a mount point");
    case.change_meta(|meta| *meta = good);
    assert_eq!(offered(), 1);
    fs::remove_dir(&case.parent).unwrap();
    fs::create_dir(&case.parent).unwrap();
    assert_eq!(offered(), 0, "perhaps an ejected drive");
}

#[test]
fn the_log_does_not_grow_without_limit() {
    let case = case!();
    let root = branch::data_root();
    case.delete_checkout();
    assert!(removed(&case.dir, DUE));
    let line = fs::read_to_string(log_path(&root)).unwrap();
    let filler = "x\n".repeat(MAX_LOG_BYTES as usize / 2);
    fs::write(log_path(&root), line + &filler).unwrap();

    fs::create_dir_all(&case.checkout).unwrap();
    add_store(&case.checkout);
    fs::remove_dir_all(&case.checkout).unwrap();
    assert!(removed(&case.dir, DUE));
    assert!(fs::metadata(log_path(&root)).unwrap().len() < 4096);
    assert_eq!(removed_since(&root, 0).0, 2);
}

#[test]
fn a_volume_mounted_over_a_temporary_folder_is_noticed() {
    let Some((_root, top, _, dir)) = temp_case("session/checkout") else {
        return;
    };
    // Stands in for the volume: something that is not a folder of this one.
    fs::remove_dir_all(top.path().join("session")).unwrap();
    std::os::unix::fs::symlink("/dev", top.path().join("session")).unwrap();
    run_daily(DUE);
    assert_eq!(graph(&dir), "graph");
}
