use super::{db_schema, KuzuGraphStore};
use gitcortex_core::store::GraphStore;

// GCX_STORE_PATH is process-global, so tests that redirect it run one at a time.
static STORE_ROOT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) struct StoreRoot {
    _dir: tempfile::TempDir,
    prev: Option<std::ffi::OsString>,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl StoreRoot {
    pub(super) fn new() -> Self {
        let serial = STORE_ROOT_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().expect("store root");
        let prev = std::env::var_os("GCX_STORE_PATH");
        std::env::set_var("GCX_STORE_PATH", dir.path());
        Self {
            _dir: dir,
            prev,
            _serial: serial,
        }
    }
}

impl Drop for StoreRoot {
    fn drop(&mut self) {
        match &self.prev {
            Some(value) => std::env::set_var("GCX_STORE_PATH", value),
            None => std::env::remove_var("GCX_STORE_PATH"),
        }
    }
}

#[test]
fn ensure_branch_skips_ddl_once_ensured_and_recreates_after_gc_drop() {
    let _root = StoreRoot::new();
    let repo = tempfile::tempdir().expect("repo");
    let mut store = KuzuGraphStore::open(repo.path()).expect("open");

    assert!(store.list_all_nodes("feature").expect("read").is_empty());
    assert!(store.has_branch_tables("feature").expect("tables"));

    // Drop behind the cache: a second ensure must not issue DDL.
    db_schema::drop_branch(&mut store.conn().expect("conn"), "feature").expect("drop");
    store.ensure_branch("feature").expect("cached ensure");
    assert!(!store.has_branch_tables("feature").expect("tables"));

    // A real drop path invalidates the cache, so the branch is recreated.
    store.ensure_branch("feature").expect("register");
    store.prune_branches(&|_| false).expect("gc");
    assert!(store.list_all_nodes("feature").expect("read").is_empty());
    assert!(store.has_branch_tables("feature").expect("tables"));
}

fn function(name: &str, file: &str) -> gitcortex_core::graph::Node {
    gitcortex_core::graph::Node {
        id: gitcortex_core::graph::NodeId::new(),
        kind: gitcortex_core::schema::NodeKind::Function,
        name: name.to_owned(),
        qualified_name: name.to_owned(),
        file: file.into(),
        span: gitcortex_core::graph::Span {
            start_line: 1,
            end_line: 2,
        },
        metadata: Default::default(),
    }
}

fn add(store: &mut KuzuGraphStore, branch: &str, nodes: Vec<gitcortex_core::graph::Node>) {
    let diff = gitcortex_core::graph::GraphDiff {
        added_nodes: nodes,
        ..Default::default()
    };
    store.apply_diff(branch, &diff).expect("apply");
}

fn cached_statements(store: &KuzuGraphStore) -> usize {
    store
        .db
        .with_dependent(|_, writer| writer.cached_statements())
}

#[test]
fn branch_gc_clears_cached_statements_and_reensured_tables_accept_writes() {
    let _root = StoreRoot::new();
    let repo = tempfile::tempdir().expect("repo");
    let mut store = KuzuGraphStore::open(repo.path()).expect("open");

    add(&mut store, "feature", vec![function("seed", "a.rs")]);
    add(&mut store, "feature", vec![function("second", "b.rs")]);
    assert!(cached_statements(&store) > 0);

    store.prune_branches(&|_| false).expect("gc");
    assert_eq!(cached_statements(&store), 0);

    add(&mut store, "feature", vec![function("reborn", "a.rs")]);
    add(&mut store, "feature", vec![function("again", "b.rs")]);
    let names: Vec<String> = store
        .list_all_nodes("feature")
        .expect("read")
        .into_iter()
        .map(|node| node.name)
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.contains(&"reborn".to_owned()) && names.contains(&"again".to_owned()));
}

#[test]
fn writer_rolls_back_open_transaction_and_stays_usable() {
    let _root = StoreRoot::new();
    let repo = tempfile::tempdir().expect("repo");
    let mut store = KuzuGraphStore::open(repo.path()).expect("open");
    add(&mut store, "main", vec![function("seed", "a.rs")]);
    let nt = db_schema::node_table("main");

    // A Rust-side failure leaves Kuzu's transaction open; recovery must undo it.
    store.db.with_dependent(|_, writer| {
        writer.begin("begin").expect("begin");
        writer
            .execute(
                &format!("MATCH (n:{nt}) WHERE n.name = $name SET n.name = $renamed"),
                vec![
                    ("name", super::s("seed")),
                    ("renamed", super::s("uncommitted")),
                ],
                "rename",
            )
            .expect("write inside transaction");
        let cached = writer.cached_statements();
        writer.recover_after_error();
        assert!(!writer.is_broken());
        assert_eq!(
            writer.cached_statements(),
            cached,
            "recovery keeps prepared statements"
        );
    });

    assert_eq!(
        store
            .lookup_symbol("main", "seed", false)
            .expect("read")
            .len(),
        1
    );
    add(&mut store, "main", vec![function("next", "b.rs")]);
    assert_eq!(
        store
            .lookup_symbol("main", "next", false)
            .expect("read")
            .len(),
        1
    );
}
