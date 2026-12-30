mod common;

use common::{message, Fixture};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

/// The only store, as gcx before 0.8.0 left it after its last use long ago.
fn age_store(f: &Fixture) -> PathBuf {
    let store = fs::read_dir(f.data.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|dir| dir.join("graph.kuzu").is_file() && dir.join("repo.json").is_file())
        .expect("a store that was just made");
    fs::remove_file(store.join("repo.json")).unwrap();
    let time = SystemTime::now() - Duration::from_secs(90 * 86_400);
    for entry in fs::read_dir(&store).unwrap() {
        let path = entry.unwrap().path();
        fs::File::open(path).unwrap().set_modified(time).unwrap();
    }
    store
}

fn copy_repo(f: &Fixture, to: &Path) -> PathBuf {
    let to = to.to_str().unwrap();
    f.git(&["clone", "-q", ".", to]);
    let output = f.run_at(Path::new(to), &["init", "--editor", "none"]);
    assert!(output.status.success(), "{}", message(&output));
    age_store(f)
}

#[test]
fn only_stores_without_any_checkout_are_deleted() {
    let f = Fixture::new();
    let other_drive = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let at_home = copy_repo(&f, &f.home.path().join("work/repo"));
    let elsewhere = copy_repo(&f, &other_drive.path().join("repo"));
    let gone_checkout = f.home.path().join("gone");
    let gone = copy_repo(&f, &gone_checkout);
    let named = copy_repo(&f, &f.home.path().join("gone-too"));
    fs::remove_dir_all(&gone_checkout).unwrap();
    fs::remove_dir_all(f.home.path().join("gone-too")).unwrap();
    let name = |store: &Path| store.file_name().unwrap().to_str().unwrap().to_owned();
    let all = [&at_home, &elsewhere, &gone, &named];

    let unseen = f.run(&["storage", "prune", "--unrecorded", "--apply"]);
    assert!(unseen.status.success(), "{}", message(&unseen));
    assert!(message(&unseen).contains("run without --apply first"));
    assert!(all.iter().all(|store| store.exists()));

    let preview = f.run(&["storage", "prune", "--unrecorded"]);
    let text = message(&preview);
    assert!(preview.status.success(), "{text}");
    let line = |store: &Path| {
        let name = name(store);
        text.lines()
            .find(|line| line.contains(&name))
            .unwrap()
            .to_owned()
    };
    assert!(line(&at_home).starts_with("kept"), "{text}");
    assert!(line(&at_home).contains("work/repo"), "{text}");
    for store in [&elsewhere, &gone, &named] {
        let line = line(store);
        assert!(line.starts_with("unrecorded"), "{text}");
        assert!(line.contains("last used 90 days ago"), "{text}");
        assert!(line.contains("branches: main"), "{text}");
    }
    assert!(text.contains("on another drive or in another folder, cannot be recognised"));
    assert!(text.contains("Re-run with `--apply`"), "{text}");
    assert!(all.iter().all(|store| store.exists()));

    let drive = other_drive.path().to_str().unwrap();
    let keep = name(&named);
    let with = |more: &[&str]| {
        let args = ["storage", "prune", "--unrecorded", "--search", drive];
        f.run(&[&args[..], more].concat())
    };
    // A typing error must not delete the store that was meant.
    let typo = with(&["--keep", &keep[1..], "--apply"]);
    assert!(!typo.status.success(), "{}", message(&typo));
    let missing = f.run(&[
        "storage",
        "prune",
        "--unrecorded",
        "--search",
        "/no/such/folder",
        "--apply",
    ]);
    assert!(!missing.status.success(), "{}", message(&missing));
    assert!(all.iter().all(|store| store.exists()));

    let applied = with(&["--keep", &keep, "--apply"]);
    assert!(applied.status.success(), "{}", message(&applied));
    assert_eq!(all.map(|store| store.exists()), [true, true, false, true]);

    // What was kept then needs a new preview, also without the same flags.
    let again = f.run(&["storage", "prune", "--unrecorded", "--apply"]);
    assert!(again.status.success(), "{}", message(&again));
    assert_eq!(all.map(|store| store.exists()), [true, true, false, true]);
}

#[test]
fn unknown_older_than_also_keeps_stores_of_checkouts() {
    let f = Fixture::new();
    f.init();
    let store = age_store(&f);
    let args = ["storage", "prune", "--unknown-older-than", "7", "--apply"];
    let output = f.run(&args);
    assert!(output.status.success(), "{}", message(&output));
    assert!(
        message(&output).contains("belongs to"),
        "{}",
        message(&output)
    );
    assert!(store.join("graph.kuzu").exists());

    for refused in [
        &["--search", "/tmp"][..],
        &["--orphaned", "--keep", "0123456789abcdef"],
        &["--unrecorded", "--unknown-older-than", "7"],
    ] {
        let output = f.run(&[&["storage", "prune"], refused].concat());
        assert!(!output.status.success(), "{}", message(&output));
    }
}
