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
