//! CI guard for `INDEX_DERIVATION_VERSION`: canonical extractor output for a
//! small multi-language fixture must not change without a version bump.
use std::path::Path;

use gitcortex_indexer::{IncrementalIndexer, INDEX_DERIVATION_VERSION};
use serde_json::Value;

/// `(INDEX_DERIVATION_VERSION, blake3 of canonical output)` last accepted.
const GOLDEN: (u32, &str) = (
    5,
    "e5255e8aa6fa6800415e09b4a3a0e62831bf7062e776e2e6f287203afc0e7110",
);

const FIXTURE: &[(&str, &str)] = &[
    (
        "src/lib.rs",
        "pub mod shapes;\n\npub trait Area {\n    fn area(&self) -> f64;\n}\n\npub struct Square {\n    pub side: f64,\n}\n\nimpl Area for Square {\n    fn area(&self) -> f64 {\n        scale(self.side * self.side)\n    }\n}\n\nimpl Square {\n    pub fn new(side: f64) -> Self {\n        Self { side }\n    }\n\n    pub fn doubled(&mut self) -> f64 {\n        self.times(2.0)\n    }\n\n    fn times(&self, by: f64) -> f64 {\n        self.side * by\n    }\n}\n\nfn scale(value: f64) -> f64 {\n    value\n}\n",
    ),
    (
        "src/shapes.rs",
        "use crate::{Area, Square};\n\npub fn total(items: &[Square]) -> f64 {\n    items.iter().map(|s| s.area()).sum()\n}\n\npub fn one(item: &Square) -> f64 {\n    item.area()\n}\n",
    ),
    (
        "py/service.py",
        "from py.models import User\n\n\nclass Service:\n    def find(self, name: str) -> User:\n        return User(name)\n\n    def greet(self, name: str) -> str:\n        return self.find(name).label()\n",
    ),
    (
        "py/models.py",
        "class User:\n    def __init__(self, name):\n        self.name = name\n\n    def label(self):\n        return self.name.title()\n",
    ),
    (
        "web/app.ts",
        "import { format } from './util';\n\nexport interface Named { name: string }\n\nexport class Greeter implements Named {\n  constructor(public name: string) {}\n  greet(): string {\n    return format(this.name);\n  }\n}\n",
    ),
    (
        "web/util.ts",
        "export function format(value: string): string {\n  return value.trim();\n}\n",
    ),
    (
        "go/main.go",
        "package main\n\ntype Store struct{ items []string }\n\nfunc (s *Store) Add(item string) { s.items = append(s.items, item) }\n\nfunc main() {\n\ts := &Store{}\n\ts.Add(\"x\")\n}\n",
    ),
    (
        "java/Shop.java",
        "package shop;\n\npublic class Shop extends Base implements Runnable {\n    public void run() { open(); }\n    private void open() throws IllegalStateException {}\n    void close(Base base) { base.close(1); }\n}\n\nclass Base {}\n",
    ),
    (
        "README.md",
        "# Fixture\n\nSee `Square` and `Service` for details.\n",
    ),
];

fn commit_fixture(root: &Path) {
    let repo = git2::Repository::init(root).expect("init");
    for (rel, contents) in FIXTURE {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, contents).expect("write");
    }
    let mut index = repo.index().expect("index");
    index
        .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
        .expect("add");
    index.write().expect("write index");
    let tree = repo
        .find_tree(index.write_tree().expect("tree"))
        .expect("tree");
    let sig = git2::Signature::new("Test", "t@t", &git2::Time::new(0, 0)).expect("sig");
    repo.commit(Some("HEAD"), &sig, &sig, "fixture", &tree, &[])
        .expect("commit");
}

/// Order-independent JSON of a full index: every list is sorted, and the
/// blob hashes of the inputs are dropped.
fn canonical_output(root: &Path) -> String {
    let (diff, _) = IncrementalIndexer::new(root)
        .expect("indexer")
        .run(None)
        .expect("index");
    let mut value = serde_json::to_value(&diff).expect("serialize");
    let object = value.as_object_mut().expect("object");
    object.remove("source_hashes");
    for field in object.values_mut() {
        if let Value::Array(items) = field {
            items.sort_by_cached_key(|item| item.to_string());
        }
    }
    value.to_string()
}

#[test]
fn extractor_output_matches_golden_for_derivation_version() {
    let first = tempfile::tempdir().expect("tempdir");
    let second = tempfile::tempdir().expect("tempdir");
    commit_fixture(first.path());
    commit_fixture(second.path());
    let output = canonical_output(first.path());
    assert_eq!(
        output,
        canonical_output(second.path()),
        "canonical extractor output must not depend on the checkout path"
    );
    for name in ["Square", "Service", "Greeter", "Store", "Shop", "Fixture"] {
        assert!(
            output.contains(&format!("\"{name}\"")),
            "{name} was not indexed"
        );
    }
    let hash = blake3::hash(output.as_bytes()).to_hex().to_string();
    let expected = if INDEX_DERIVATION_VERSION == GOLDEN.0 {
        INDEX_DERIVATION_VERSION + 1
    } else {
        INDEX_DERIVATION_VERSION
    };
    assert_eq!(
        (INDEX_DERIVATION_VERSION, hash.as_str()),
        GOLDEN,
        "extractor output changed: bump INDEX_DERIVATION_VERSION and update the golden hash \
         (INDEX_DERIVATION_VERSION = {expected}; GOLDEN = ({expected}, \"{hash}\"))"
    );
}
