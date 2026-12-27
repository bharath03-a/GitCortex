mod common;
use common::*;

use gitcortex_store::branch;

fn repo_id(f: &Fixture) -> String {
    branch::repo_id(&std::fs::canonicalize(f.repo.path()).unwrap())
}

/// Lock the store the way another short-lived gcx command would.
fn hold_lock(f: &Fixture) -> std::fs::File {
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.data.path().join(repo_id(f)).join("serve.lock"))
        .unwrap();
    lock.lock().unwrap();
    lock
}

fn commit(f: &Fixture, name: &str) {
    std::fs::write(
        f.repo.path().join(format!("{name}.rs")),
        format!("pub fn {name}() {{}}\n"),
    )
    .unwrap();
    f.git(&["add", "."]);
    f.git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "commit",
        "-m",
        name,
    ]);
}

#[test]
fn a_hook_reports_a_commit_it_could_not_index_and_the_next_one_catches_up() {
    let f = Fixture::new();
    f.init();
    commit(&f, "first_missed");
    let lock = hold_lock(&f);
    let busy = f.run(&["hook"]);
    assert!(!busy.status.success(), "{}", message(&busy));
    assert!(message(&busy).contains("in use"), "{}", message(&busy));
    drop(lock);

    commit(&f, "second");
    let hook = f.run(&["hook"]);
    assert!(hook.status.success(), "{}", message(&hook));
    let found = f.run(&["query", "lookup-symbol", "first_missed"]);
    assert!(
        message(&found).contains("first_missed.rs"),
        "{}",
        message(&found)
    );
}

#[test]
fn a_hook_defers_to_a_daemon_that_answers() {
    let f = Fixture::new();
    f.init();
    commit(&f, "later");
    let _lock = hold_lock(&f);
    let _daemon =
        std::os::unix::net::UnixListener::bind(f.data.path().join(repo_id(&f)).join("mcp.sock"))
            .unwrap();
    let hook = f.run(&["hook"]);
    assert!(hook.status.success(), "{}", message(&hook));
}

#[test]
fn only_an_init_that_creates_the_graph_records_its_size() {
    let f = Fixture::new();
    let state = f.data.path().join(repo_id(&f)).join("last_storage_reclaim");
    // Opening the store to read it creates an empty graph.
    f.run(&["query", "lookup-symbol", "greet"]);
    f.init();
    assert!(!state.exists());

    let clean = f.run(&["clean"]);
    assert!(clean.status.success(), "{}", message(&clean));
    f.init();
    assert!(state.exists());
}
