//! A rules file that cannot be compared with the indexed one makes every
//! commit re-index the whole repository.
mod common;
use common::*;

fn commit(f: &Fixture, name: &str) -> String {
    std::fs::write(
        f.repo.path().join("changed.rs"),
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
    let hook = f.run(&["hook"]);
    assert!(hook.status.success(), "{}", message(&hook));
    message(&hook)
}

fn with_rules(place: impl FnOnce(&std::path::Path)) -> Fixture {
    let f = Fixture::new();
    std::fs::write(f.repo.path().join("hidden.rs"), "pub fn hidden() {}\n").unwrap();
    std::fs::create_dir_all(f.repo.path().join(".gitcortex")).unwrap();
    place(&f.repo.path().join(".gitcortex/ignore"));
    commit(&f, "first");
    f
}

fn assert_only_the_change_is_indexed(f: &Fixture) {
    let second = commit(f, "second");
    assert!(second.contains("-1 files"), "{second}");
    let hidden = f.run(&["query", "lookup-symbol", "hidden"]);
    assert!(
        !message(&hidden).contains("hidden.rs"),
        "{}",
        message(&hidden)
    );
    let status = message(&f.run(&["query", "lookup-symbol", "second"]));
    assert!(!status.contains("unverified"), "{status}");
}

#[test]
fn commits_under_large_rules_index_only_the_change() {
    let f = with_rules(|path| {
        let rules = format!("hidden.rs\n{}", "nothing/here\n".repeat(40_000));
        std::fs::write(path, rules).unwrap();
    });
    assert_only_the_change_is_indexed(&f);
}

#[test]
fn commits_under_symlinked_rules_index_only_the_change() {
    let f = with_rules(|path| {
        std::fs::write(path.with_file_name("shared"), "hidden.rs\n").unwrap();
        std::os::unix::fs::symlink("shared", path).unwrap();
    });
    assert_only_the_change_is_indexed(&f);

    // The link is unchanged, but the rules it leads to are not.
    std::fs::write(f.repo.path().join(".gitcortex/shared"), "none.rs\n").unwrap();
    commit(&f, "third");
    let hidden = message(&f.run(&["query", "lookup-symbol", "hidden"]));
    assert!(hidden.contains("hidden.rs"), "{hidden}");
}

#[test]
fn a_hook_says_that_it_cannot_read_the_rules() {
    let f = with_rules(|path| std::fs::create_dir(path).unwrap());
    let second = commit(&f, "second");
    assert!(second.contains("cannot read the ignore rules"), "{second}");
}
