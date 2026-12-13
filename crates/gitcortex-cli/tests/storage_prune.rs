mod common;

use common::{message, Fixture};
use std::fs;

#[test]
fn prune_keeps_the_only_usable_graph_copy() {
    let fixture = Fixture::new();
    fixture.init();
    let store = fs::read_dir(fixture.data.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.join("graph.kuzu").is_file())
        .expect("initialized store");
    let live = store.join("graph.kuzu");
    let backup = store.join("graph.kuzu.pre-compact-123456");
    fs::rename(&live, &backup).unwrap();
    fs::write(&live, b"invalid replacement").unwrap();
    let saved = fs::read(&backup).unwrap();

    let output = fixture.run(&["storage", "prune", "--backups", "--apply"]);
    let text = message(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("the live graph cannot be read"), "{text}");
    assert_eq!(fs::read(&backup).unwrap(), saved);

    fs::copy(&backup, &live).unwrap();
    let output = fixture.run(&["storage", "prune", "--backups", "--apply"]);
    assert!(output.status.success(), "{}", message(&output));
    assert!(!backup.exists(), "{}", message(&output));
}
