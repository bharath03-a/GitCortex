mod common;

use common::{message, Fixture, GCX};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DAY: u64 = 86_400;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn stores(f: &Fixture) -> Vec<PathBuf> {
    let mut dirs: Vec<_> = fs::read_dir(f.data.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|dir| dir.join("graph.kuzu").is_file())
        .collect();
    dirs.sort();
    dirs
}

fn state(f: &Fixture, name: &str) -> PathBuf {
    f.data.path().join(".lifecycle").join(name)
}

/// Create a linked worktree, index it, and return it with its store.
fn indexed_worktree(f: &Fixture, path: &Path) -> PathBuf {
    let before = stores(f);
    f.git(&["worktree", "add", "--detach", path.to_str().unwrap()]);
    let indexed = f.run_at(path, &["hook"]);
    assert!(indexed.status.success(), "{}", message(&indexed));
    let new: Vec<_> = stores(f)
        .into_iter()
        .filter(|dir| !before.contains(dir))
        .collect();
    assert_eq!(new.len(), 1, "{}", message(&indexed));
    new[0].clone()
}

/// Move everything that the cleanup knows about `days` into the past.
fn pass_days(f: &Fixture, days: u64) {
    let back = Duration::from_secs(days * DAY);
    for store in stores(f) {
        let files: Vec<_> = fs::read_dir(&store)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .map(|path| (fs::metadata(&path).unwrap().modified().unwrap(), path))
            .collect();
        let path = store.join("repo.json");
        let mut meta: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        for key in ["created_at", "last_opened_at"] {
            meta[key] = (meta[key].as_u64().unwrap() - back.as_secs()).into();
        }
        fs::write(&path, meta.to_string()).unwrap();
        for (modified, path) in files {
            let file = fs::File::open(path).unwrap();
            file.set_modified(modified - back).unwrap();
        }
    }
    let last_run = state(f, "last_run");
    let last: u64 = fs::read_to_string(&last_run)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    fs::write(&last_run, format!("{}\n", last - back.as_secs())).unwrap();
    for mark in fs::read_dir(state(f, "missing")).into_iter().flatten() {
        let mark = mark.unwrap().path();
        let text = fs::read_to_string(&mark).unwrap();
        let (secs, seen) = text.trim().split_once(' ').unwrap();
        let seen: u64 = seen.parse().unwrap();
        fs::write(&mark, format!("{secs} {}\n", seen - back.as_secs())).unwrap();
    }
}

fn hook(f: &Fixture, other: &Fixture) {
    let output = Command::new(GCX)
        .arg("hook")
        .current_dir(other.repo.path())
        .env("GCX_STORE_PATH", f.data.path())
        .env("HOME", f.home.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", message(&output));
}

/// Run hooks until the cleanup they start is done. A hook starts none while the
/// previous one is still active.
fn settle(f: &Fixture, other: &Fixture, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        hook(f, other);
        if done() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{}",
            message(&f.run(&["storage", "auto-cleanup"]))
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// For how many days runs have found the checkout missing.
fn missing_days(f: &Fixture, store: &Path) -> Option<u64> {
    let text = fs::read_to_string(state(f, "missing").join(store.file_name().unwrap())).ok()?;
    let secs: u64 = text.trim().split_once(' ')?.0.parse().ok()?;
    Some(secs / DAY)
}

fn records_evidence(store: &Path) -> bool {
    fs::read_to_string(store.join("repo.json"))
        .unwrap()
        .contains("checkout_parent")
}

fn contents(store: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files: Vec<_> = fs::read_dir(store)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .map(|path| (path.clone(), fs::read(&path).unwrap()))
        .collect();
    files.sort();
    files
}

#[test]
fn stores_of_deleted_worktrees_disappear_by_themselves() {
    let f = Fixture::new();
    f.init();
    let main_store = stores(&f)[0].clone();
    // Once below a folder that stays, once with its parent folder.
    let kept_parent = tempfile::tempdir().unwrap();
    let near = kept_parent.path().join("near");
    let session = tempfile::tempdir().unwrap();
    let far = session.path().join("a/b/far");
    fs::create_dir_all(far.parent().unwrap()).unwrap();
    let near_store = indexed_worktree(&f, &near);
    let far_store = indexed_worktree(&f, &far);
    let live = kept_parent.path().join("live");
    let live_store = indexed_worktree(&f, &live);
    let other = Fixture::new();
    hook(&f, &other);
    if !records_evidence(&near_store) {
        assert_ne!(std::env::consts::OS, "macos", "no evidence");
        return;
    }
    let temporary = fs::read_to_string(far_store.join("repo.json"))
        .unwrap()
        .contains("temp_volume");

    f.git(&["worktree", "remove", near.to_str().unwrap()]);
    fs::remove_dir_all(session.path().join("a")).unwrap();
    for day in 1..=7 {
        pass_days(&f, 1);
        settle(&f, &other, || {
            missing_days(&f, &near_store) == Some(day - 1)
                && missing_days(&f, &far_store) == temporary.then_some(day - 1)
        });
        assert!(near_store.exists() && far_store.exists(), "day {day}");
    }
    let preview = message(&f.run(&["storage", "auto-cleanup"]));
    assert!(preview.contains("in about 1 day"), "{preview}");

    let (main_before, live_before) = (contents(&main_store), contents(&live_store));
    pass_days(&f, 1);
    let preview = message(&f.run(&["storage", "auto-cleanup"]));
    assert!(preview.contains("removed by the next run"), "{preview}");
    settle(&f, &other, || {
        !(near_store.exists() || temporary && far_store.exists())
    });
    assert_eq!(far_store.exists(), !temporary);
    let strip = |files: Vec<(PathBuf, Vec<u8>)>| {
        files
            .into_iter()
            .filter(|(path, _)| !path.ends_with("repo.json"))
            .collect::<Vec<_>>()
    };
    assert!(strip(main_before) == strip(contents(&main_store)));
    assert!(strip(live_before) == strip(contents(&live_store)));

    let status = message(&f.run(&["status"]));
    assert!(status.contains("Automatic cleanup removed"), "{status}");
    let found = f.run(&["query", "lookup-symbol", "greet"]);
    assert!(message(&found).contains("sample.rs"), "{}", message(&found));
}

#[test]
fn it_can_be_switched_off() {
    let f = Fixture::new();
    f.init();
    let parent = tempfile::tempdir().unwrap();
    let store = indexed_worktree(&f, &parent.path().join("gone"));
    fs::remove_dir_all(parent.path().join("gone")).unwrap();
    let off = message(&f.run(&["storage", "auto-cleanup", "off"]));
    assert!(off.contains("off"), "{off}");
    pass_days(&f, 30);
    assert!(f.run(&["hook"]).status.success());
    assert!(f.run(&["__storage-cleanup"]).status.success());
    assert_eq!(missing_days(&f, &store), None);
    assert!(store.exists());
    let on = message(&f.run(&["storage", "auto-cleanup", "on"]));
    assert!(on.contains(" on,"), "{on}");
    assert!(!state(&f, "off").exists());
}

/// Lets a run that reads this pipe go on.
struct Release<'a>(&'a Path);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        // Reading too, so that it does not block if the run never came here.
        let _ = fs::OpenOptions::new().read(true).write(true).open(self.0);
    }
}

#[test]
fn a_hook_does_not_wait_for_the_cleanup() {
    let f = Fixture::new();
    f.init();
    assert!(f.run(&["hook"]).status.success());
    // A pipe without a writer blocks whoever opens it.
    let stuck = f.data.path().join("00000000000000aa");
    fs::create_dir(&stuck).unwrap();
    let pipe = stuck.join("repo.json");
    let made = Command::new("mkfifo").arg(&pipe).status().unwrap();
    assert!(made.success());
    let _release = Release(&pipe);
    let last_run = state(&f, "last_run");
    fs::write(&last_run, format!("{}\n", now() - 2 * DAY)).unwrap();

    let mut hook = Command::new(GCX)
        .arg("hook")
        .current_dir(f.repo.path())
        .env("GCX_STORE_PATH", f.data.path())
        .env("HOME", f.home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = hook.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the hook waits for the cleanup");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success());
    // The run is still active: nobody else gets its lock.
    fs::write(&last_run, format!("{}\n", now() - 2 * DAY)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(f.run(&["hook"]).status.success());
    let last: u64 = fs::read_to_string(&last_run)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(last < now() - DAY, "a second run was claimed");
}
