mod common;

use common::{message, Fixture};

fn indexed_branches(fixture: &Fixture) -> Vec<String> {
    let output = fixture.run(&["storage", "list", "--json"]);
    assert!(output.status.success(), "{}", message(&output));
    let stores: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    stores[0]["branches"]
        .as_array()
        .expect("branches")
        .iter()
        .map(|b| b["name"].as_str().expect("name").to_owned())
        .collect()
}

#[test]
fn gc_keeps_checked_out_branch_that_shares_a_tag_name() {
    let fixture = Fixture::new();
    fixture.git(&["tag", "main"]);
    fixture.init();
    assert_eq!(indexed_branches(&fixture), ["heads/main"]);

    // Control: an index for a branch that really is gone must still be dropped.
    fixture.git(&["switch", "-c", "gone"]);
    fixture.init();
    fixture.git(&["switch", "main"]);
    fixture.git(&["branch", "-D", "gone"]);
    assert!(indexed_branches(&fixture).contains(&"gone".to_owned()));

    let output = fixture.run(&["storage", "gc", "--apply"]);
    assert!(output.status.success(), "{}", message(&output));
    assert_eq!(indexed_branches(&fixture), ["heads/main"]);

    let query = fixture.run(&["query", "lookup-symbol", "greet"]);
    assert!(message(&query).contains("greet"), "{}", message(&query));
}

#[test]
fn compact_if_needed_skips_small_graph_without_touching_it() {
    let fixture = Fixture::new();
    fixture.init();
    let output = fixture.run(&["storage", "list", "--json"]);
    let stores: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let graph = std::path::Path::new(stores[0]["dir"].as_str().expect("dir")).join("graph.kuzu");
    let before = std::fs::read(&graph).unwrap();

    let output = fixture.run(&["storage", "compact", "--if-needed", "--apply"]);
    assert!(output.status.success(), "{}", message(&output));
    assert!(
        message(&output).contains("Skipped compaction:"),
        "{}",
        message(&output)
    );
    assert!(std::fs::read(&graph).unwrap() == before);

    let output = fixture.run(&["storage", "compact", "--apply"]);
    assert!(output.status.success(), "{}", message(&output));
    assert!(
        message(&output).contains("reclaimed"),
        "{}",
        message(&output)
    );
}

#[test]
fn gc_keeps_index_after_case_only_branch_rename() {
    let fixture = Fixture::new();
    fixture.git(&["switch", "-c", "Foo"]);
    fixture.init();
    fixture.git(&["branch", "-M", "Foo", "foo"]);
    fixture.init();
    assert!(indexed_branches(&fixture).contains(&"foo".to_owned()));

    let output = fixture.run(&["storage", "gc", "--apply"]);
    assert!(output.status.success(), "{}", message(&output));
    let status = fixture.run(&["status"]);
    assert!(status.status.success(), "{}", message(&status));
    let query = fixture.run(&["query", "lookup-symbol", "greet"]);
    assert!(query.status.success(), "{}", message(&query));
    assert!(message(&query).contains("sample.rs"), "{}", message(&query));

    // Once the branch itself is gone, both spellings are dropped.
    fixture.git(&["switch", "main"]);
    fixture.git(&["branch", "-D", "foo"]);
    fixture.init();
    let output = fixture.run(&["storage", "gc", "--apply"]);
    assert!(output.status.success(), "{}", message(&output));
    assert_eq!(indexed_branches(&fixture), ["main"]);
}
