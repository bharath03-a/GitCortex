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
