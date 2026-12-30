//! Sources that cannot be read are left out and named; the rest is indexed.
mod common;
use common::*;

use std::os::unix::fs::PermissionsExt;

fn write(f: &Fixture, rel: &str, text: &str) {
    let path = f.repo.path().join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn commit(f: &Fixture, message: &str) {
    commit_only(f, "-A", message);
}

fn commit_only(f: &Fixture, added: &str, message: &str) {
    f.git(&["add", "--sparse", added]);
    f.git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "commit",
        "-m",
        message,
    ]);
}

fn hook(f: &Fixture) -> String {
    let out = f.run(&["hook"]);
    assert!(out.status.success(), "{}", message(&out));
    message(&out)
}

fn lookup(f: &Fixture, name: &str) -> String {
    let out = f.run(&["query", "lookup-symbol", name]);
    assert!(out.status.success(), "{}", message(&out));
    message(&out)
}

/// Every definition and caller of `names`, to compare two graphs.
fn answers(f: &Fixture, names: &[&str]) -> Vec<String> {
    names
        .iter()
        .flat_map(|name| {
            let callers = message(&f.run(&["query", "find-callers", name]));
            [lookup(f, name), callers]
        })
        .collect()
}

#[test]
fn init_in_a_sparse_checkout_indexes_what_is_not_checked_out() {
    let f = Fixture::new();
    write(&f, "in/a.rs", "pub fn inside() { outside(); }\n");
    write(&f, "out/b.rs", "pub fn outside() {}\n");
    commit(&f, "two directories");
    f.git(&["sparse-checkout", "set", "in"]);
    assert!(!f.repo.path().join("out/b.rs").exists());

    f.init();
    let found = lookup(&f, "outside");
    assert!(found.contains("out/b.rs"), "{found}");
    assert!(!found.contains("unverified"), "{found}");
}

#[test]
fn a_blob_missing_from_git_does_not_stop_later_commits() {
    let f = Fixture::new();
    f.init();
    write(&f, "part/gone.rs", "pub fn gone() { greet(); }\n");
    write(&f, "first.rs", "pub fn first() {}\n");
    commit(&f, "with gone");
    let blob = f.git(&["rev-parse", "HEAD:part/gone.rs"]);
    let object = f
        .repo
        .path()
        .join(".git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    let aside = f.data.path().join("aside");
    std::fs::rename(&object, &aside).unwrap();

    let first = hook(&f);
    assert!(first.contains("gone.rs"), "{first}");
    for name in ["first", "gone"] {
        let found = lookup(&f, name);
        assert!(found.contains("files_not_indexed"), "{found}");
        assert!(found.contains("gone.rs"), "{found}");
    }
    let unused = f.run(&["query", "find-unused"]);
    assert!(!unused.status.success(), "{}", message(&unused));

    write(&f, "second.rs", "pub fn second() {}\n");
    commit_only(&f, "second.rs", "second");
    assert!(!object.exists());
    let second = hook(&f);
    assert!(second.contains("-2 files"), "{second}");
    assert!(lookup(&f, "second").contains("second.rs"));

    std::fs::rename(&aside, &object).unwrap();
    write(&f, "third.rs", "pub fn third() {}\n");
    commit_only(&f, "third.rs", "third");
    hook(&f);
    let names = ["gone", "greet", "first", "second", "third"];
    let caught_up = answers(&f, &names);
    assert!(
        !caught_up.concat().contains("index unverified"),
        "{caught_up:?}"
    );
    let clean = f.run(&["clean"]);
    assert!(clean.status.success(), "{}", message(&clean));
    f.init();
    assert_eq!(caught_up, answers(&f, &names));
}

/// Index `args` while the blobs of `count` files are missing from Git, bring
/// them back, run the `advised` command, and return what it prints.
fn follow_advice(f: &Fixture, count: usize, args: &[&str], advised: &[&str]) -> String {
    let objects = f.repo.path().join(".git/objects");
    let aside = f.data.path().join("aside");
    std::fs::create_dir_all(&aside).unwrap();
    let blobs: Vec<String> = f
        .git(&["ls-tree", "-r", "other"])
        .lines()
        .filter(|line| line.contains("gone_"))
        .map(|line| line.split_whitespace().nth(2).unwrap().to_owned())
        .collect();
    assert_eq!(blobs.len(), count);
    let object = |blob: &str| objects.join(&blob[..2]).join(&blob[2..]);
    for blob in &blobs {
        std::fs::rename(object(blob), aside.join(blob)).unwrap();
    }
    let out = f.run(args);
    assert!(out.status.success(), "{}", message(&out));
    let advice = message(&out);
    assert!(advice.contains("missing from the graph"), "{advice}");
    let named = if advised[0] == "index" {
        advised[1]
    } else {
        "gcx init"
    };
    assert!(advice.contains(named), "{advice}");

    for blob in &blobs {
        std::fs::rename(aside.join(blob), object(blob)).unwrap();
    }
    let out = f.run(advised);
    assert!(out.status.success(), "{}", message(&out));
    message(&out)
}

/// `count` files on the branch `other`, whose commit is returned.
fn other_branch(f: &Fixture, count: usize) -> String {
    f.init();
    // Keeps every blob in a file of its own.
    f.git(&["config", "maintenance.auto", "false"]);
    f.git(&["checkout", "-b", "other"]);
    for n in 0..count {
        write(
            f,
            &format!("gone_{n}.rs"),
            &format!("pub fn gone_{n}() {{}}\n"),
        );
    }
    commit(f, "files");
    f.git(&["rev-parse", "HEAD"])
}

#[test]
fn the_advice_completes_the_checked_out_branch() {
    for count in [1, 1_001] {
        let f = Fixture::new();
        other_branch(&f, count);
        let done = follow_advice(&f, count, &["hook"], &["init", "--editor", "none"]);
        assert!(!done.contains("missing from the graph"), "{count}: {done}");
        let found = lookup(&f, "gone_0");
        assert!(found.contains("gone_0.rs"), "{found}");
        assert!(!found.contains("unverified"), "{found}");
    }
}

#[test]
fn the_advice_completes_another_branch_and_a_commit() {
    // More files than an incremental run tries again.
    for count in [1, 1_001] {
        for by_commit in [false, true] {
            let f = Fixture::new();
            let sha = other_branch(&f, count);
            f.git(&["checkout", "main"]);
            let command = if by_commit {
                ["index", "--commit", sha.as_str()]
            } else {
                ["index", "--branch", "other"]
            };
            let done = follow_advice(&f, count, &command, &command);
            assert!(!done.contains("missing from the graph"), "{count}: {done}");
            let out = f.run(&["query", "lookup-symbol", "gone_0", "--branch", command[2]]);
            let found = message(&out);
            assert!(found.contains("gone_0.rs"), "{found}");
            assert!(!found.contains("unverified"), "{found}");
        }
    }
}

#[test]
fn a_go_mod_missing_from_git_is_tried_again() {
    let f = Fixture::new();
    f.init();
    write(&f, "go.mod", "module example.com/m\n");
    write(&f, "pkg/lib.go", "package pkg\n\nfunc Help() {}\n");
    write(&f, "other/lib.go", "package other\n\nfunc Help() {}\n");
    write(
        &f,
        "cmd/main.go",
        "package main\n\nimport \"example.com/m/pkg\"\n\nfunc main() { pkg.Help() }\n",
    );
    commit(&f, "go");
    let blob = f.git(&["rev-parse", "HEAD:go.mod"]);
    let objects = f.repo.path().join(".git/objects");
    let object = objects.join(&blob[..2]).join(&blob[2..]);
    let aside = f.data.path().join("aside");
    std::fs::rename(&object, &aside).unwrap();
    assert!(hook(&f).contains("go.mod"));
    assert!(lookup(&f, "main").contains("files_not_indexed"));
    assert!(hook(&f).contains("go.mod"));

    std::fs::rename(&aside, &object).unwrap();
    hook(&f);
    let names = ["main", "Help"];
    let caught_up = answers(&f, &names);
    assert!(
        !caught_up.concat().contains("index unverified"),
        "{caught_up:?}"
    );
    let clean = f.run(&["clean"]);
    assert!(clean.status.success(), "{}", message(&clean));
    f.init();
    assert_eq!(caught_up, answers(&f, &names));
}

#[test]
fn init_leaves_out_a_file_it_may_not_read_until_it_can() {
    let f = Fixture::new();
    write(&f, "locked.rs", "pub fn locked() {}\n");
    commit(&f, "locked");
    let path = f.repo.path().join("locked.rs");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&path).is_ok() {
        return; // root ignores permissions
    }
    f.init();
    let found = lookup(&f, "greet");
    assert!(found.contains("sample.rs"), "{found}");
    assert!(found.contains("locked.rs"), "{found}");

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    f.init();
    let found = lookup(&f, "locked");
    assert!(found.contains("locked.rs"), "{found}");
    assert!(!found.contains("unverified"), "{found}");
}

#[test]
fn a_too_deeply_nested_file_is_named_and_the_rest_is_indexed() {
    let f = Fixture::new();
    let deep = format!("{}{}", "mod m {".repeat(30_000), "}".repeat(30_000));
    write(&f, "deep.rs", &deep);
    commit(&f, "deep");
    let out = hook(&f);
    assert!(out.contains("deep.rs") && out.contains("nested"), "{out}");
    let found = lookup(&f, "greet");
    assert!(found.contains("sample.rs"), "{found}");
    assert!(found.contains("files_not_indexed"), "{found}");

    // Its content is known, so it is neither parsed nor reported as new again.
    write(&f, "next.rs", "pub fn next() {}\n");
    commit(&f, "next");
    let out = hook(&f);
    assert!(out.contains("-1 files"), "{out}");
    assert!(out.contains("deep.rs"), "{out}");

    write(&f, "deep.rs", "pub fn shallow() {}\n");
    commit(&f, "shallow");
    hook(&f);
    let found = lookup(&f, "shallow");
    assert!(found.contains("deep.rs"), "{found}");
    assert!(!found.contains("unverified"), "{found}");
}
