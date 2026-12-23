use super::{db_schema, KuzuGraphStore};
use gitcortex_core::store::GraphStore;

struct StoreRoot {
    _dir: tempfile::TempDir,
    prev: Option<std::ffi::OsString>,
}

impl StoreRoot {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("store root");
        let prev = std::env::var_os("GCX_STORE_PATH");
        std::env::set_var("GCX_STORE_PATH", dir.path());
        Self { _dir: dir, prev }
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
