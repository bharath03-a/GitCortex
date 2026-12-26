mod common;
use common::*;

fn derivation_markers(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(derivation_markers(&path));
        } else if path.extension().is_some_and(|ext| ext == "derivation") {
            found.push(path);
        }
    }
    found
}

/// Leaves the store as gcx <= 0.8.1 wrote it: no recorded derivation version.
fn forget_derivation(f: &Fixture) {
    let markers = derivation_markers(f.data.path());
    assert!(
        !markers.is_empty(),
        "gcx init must record a derivation version"
    );
    for marker in markers {
        std::fs::remove_file(marker).unwrap();
    }
}

fn commit_without_hooks(f: &Fixture, rel: &str, contents: &str) {
    std::fs::write(f.repo.path().join(rel), contents).unwrap();
    f.git(&["add", "."]);
    f.git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "commit",
        "-m",
        rel,
    ]);
}

#[test]
fn fresh_init_is_ready_without_outdated_warning() {
    let f = Fixture::new();
    f.init();
    let o = f.run(&["status"]);
    assert_eq!(o.status.code(), Some(0), "{}", message(&o));
    assert!(!message(&o).contains("index_derivation_outdated"));
}

#[test]
fn status_and_doctor_report_store_from_older_extractor() {
    let f = Fixture::new();
    f.init();
    forget_derivation(&f);

    let status = f.run(&["status"]);
    assert_eq!(status.status.code(), Some(3), "{}", message(&status));
    assert!(
        message(&status).contains("degraded"),
        "{}",
        message(&status)
    );
    assert!(
        message(&status).contains("index_derivation_outdated"),
        "{}",
        message(&status)
    );
    assert!(
        message(&status).contains("gcx init"),
        "{}",
        message(&status)
    );

    let doctor = f.run(&["doctor"]);
    assert!(!doctor.status.success(), "{}", message(&doctor));
    assert!(
        message(&doctor).contains("index_derivation_outdated"),
        "{}",
        message(&doctor)
    );

    f.init();
    let after = f.run(&["status"]);
    assert_eq!(after.status.code(), Some(0), "{}", message(&after));
    assert!(message(&after).contains("ready"), "{}", message(&after));
}

#[test]
fn incremental_hook_does_not_certify_an_outdated_store() {
    let f = Fixture::new();
    f.init();
    forget_derivation(&f);
    commit_without_hooks(&f, "extra.rs", "pub fn extra() {}\n");
    let hook = f.run(&["hook"]);
    assert!(hook.status.success(), "{}", message(&hook));
    assert!(derivation_markers(f.data.path()).is_empty());
    let status = f.run(&["status"]);
    assert_eq!(status.status.code(), Some(3), "{}", message(&status));
    assert!(message(&status).contains("index_derivation_outdated"));
}

#[test]
fn hook_without_sha_rebuilds_and_drops_stale_nodes() {
    let f = Fixture::new();
    commit_without_hooks(&f, "gone.rs", "pub fn vanished_symbol() {}\n");
    f.init();
    forget_derivation(&f);
    for entry in std::fs::read_dir(f.data.path()).unwrap() {
        let dir = entry.unwrap().path();
        if dir.is_dir() {
            for file in std::fs::read_dir(&dir).unwrap() {
                let path = file.unwrap().path();
                if path.extension().is_some_and(|ext| ext == "sha") {
                    std::fs::remove_file(path).unwrap();
                }
            }
        }
    }
    f.git(&["rm", "-q", "gone.rs"]);
    f.git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "commit",
        "-m",
        "drop gone.rs",
    ]);
    let hook = f.run(&["hook"]);
    assert!(hook.status.success(), "{}", message(&hook));
    assert!(!derivation_markers(f.data.path()).is_empty());
    let lookup = f.run(&["query", "lookup-symbol", "vanished_symbol"]);
    assert!(lookup.status.success(), "{}", message(&lookup));
    assert!(
        !String::from_utf8_lossy(&lookup.stdout).contains("gone.rs"),
        "{}",
        message(&lookup)
    );
}

#[test]
fn query_on_outdated_store_warns_and_answers() {
    let f = Fixture::new();
    f.init();
    forget_derivation(&f);
    let lookup = f.run(&["query", "lookup-symbol", "greet"]);
    assert!(lookup.status.success(), "{}", message(&lookup));
    assert!(String::from_utf8_lossy(&lookup.stdout).contains("sample.rs"));
    assert!(
        String::from_utf8_lossy(&lookup.stderr).contains("index_derivation_outdated"),
        "{}",
        message(&lookup)
    );
}

#[test]
fn query_refuses_stale_store_even_when_outdated() {
    let f = Fixture::new();
    f.init();
    forget_derivation(&f);
    commit_without_hooks(&f, "extra.rs", "pub fn extra() {}\n");
    let lookup = f.run(&["query", "lookup-symbol", "greet"]);
    assert!(!lookup.status.success(), "{}", message(&lookup));
    assert!(message(&lookup).contains("stale"), "{}", message(&lookup));
    assert!(
        !message(&lookup).contains("index_derivation_outdated"),
        "{}",
        message(&lookup)
    );
}
