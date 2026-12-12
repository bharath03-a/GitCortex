//! Opt-in, bounded reuse of committed-blob parse results across checkouts that
//! share one git common directory. Any doubt is a miss: the cache never fails
//! indexing and never shares graphs, only per-file parser output.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use git2::Repository;
use gitcortex_core::graph::{Edge, Node, NodeId};

use crate::parser::ParseResult;

pub(crate) const ENV_VAR: &str = "GCX_PARSE_CACHE_DIR";
/// Bump whenever any parser or `stabilize_parse_result` output changes.
const EXTRACTOR_VERSION: &str = "parse-cache-v1";
const MAGIC: &[u8; 8] = b"GCXPC01\n";
const HEADER: usize = MAGIC.len() + 32 + 32 + 8;
/// Global slots across all repositories in this cache root. A collision is a miss.
const SLOTS: u64 = 4096;
const MAX_ENTRY_BYTES: u64 = 64 * 1024;

type Payload = (
    Vec<Node>,
    Vec<Edge>,
    Vec<(NodeId, String, u32)>,
    Vec<(NodeId, String)>,
    Vec<(NodeId, String)>,
    Vec<(NodeId, String)>,
    Vec<(NodeId, String)>,
    Vec<(NodeId, String)>,
    Vec<(NodeId, String)>,
    Vec<(NodeId, String)>,
);

pub(crate) struct ParseCache {
    scope_dir: PathBuf,
    identity: Vec<u8>,
    version: &'static str,
    slots: u64,
    max_entry: u64,
}

impl ParseCache {
    /// `None` unless `root` is absolute and the repository's common git
    /// directory is unambiguous.
    pub(crate) fn open(root: &Path, repo: &Repository) -> Option<Self> {
        if !root.is_absolute() {
            return None;
        }
        let identity = path_bytes(&common_identity(repo)?)?;
        let scope_dir = root.join("gcx-facts-v1");
        if !trusted_dir(root, false) || !trusted_dir(&scope_dir, true) {
            return None;
        }
        Some(Self {
            scope_dir,
            identity,
            version: EXTRACTOR_VERSION,
            slots: SLOTS,
            max_entry: MAX_ENTRY_BYTES,
        })
    }

    pub(crate) fn get(&self, path: &Path, bytes: &[u8]) -> Option<ParseResult> {
        let key = self.key(path, bytes)?;
        let file = self.slot_path(&key);
        if !trusted_dir(&self.scope_dir, true) {
            return None;
        }
        let meta = fs::symlink_metadata(&file).ok()?;
        if !meta.is_file() || meta.len() > HEADER as u64 + self.max_entry {
            return None;
        }
        let data = fs::read(&file).ok()?;
        if data.len() < HEADER {
            return None;
        }
        let (head, payload) = data.split_at(HEADER);
        let (magic, rest) = head.split_at(MAGIC.len());
        let (stored_key, rest) = rest.split_at(32);
        let (digest, len) = rest.split_at(32);
        let len = u64::from_le_bytes(len.try_into().ok()?);
        if magic != MAGIC
            || stored_key != key.as_slice()
            || len != payload.len() as u64
            || blake3::hash(payload).as_bytes() != digest
        {
            return None;
        }
        let (nodes, edges, calls, uses, implements, inherits, throws, annotated, imports, docs): Payload =
            serde_json::from_slice(payload).ok()?;
        Some(ParseResult {
            nodes,
            edges,
            deferred_calls: calls,
            deferred_uses: uses,
            deferred_implements: implements,
            deferred_inherits: inherits,
            deferred_throws: throws,
            deferred_annotated: annotated,
            deferred_imports: imports,
            deferred_doc_refs: docs,
        })
    }

    /// Best effort; failures leave at most one temp file per slot.
    pub(crate) fn put(&self, path: &Path, bytes: &[u8], parsed: &ParseResult) {
        let Some(key) = self.key(path, bytes) else {
            return;
        };
        let Ok(payload) = serde_json::to_vec(&(
            &parsed.nodes,
            &parsed.edges,
            &parsed.deferred_calls,
            &parsed.deferred_uses,
            &parsed.deferred_implements,
            &parsed.deferred_inherits,
            &parsed.deferred_throws,
            &parsed.deferred_annotated,
            &parsed.deferred_imports,
            &parsed.deferred_doc_refs,
        )) else {
            return;
        };
        if payload.len() as u64 > self.max_entry || create_private_dir(&self.scope_dir).is_err() {
            return;
        }
        let mut entry = Vec::with_capacity(HEADER + payload.len());
        entry.extend_from_slice(MAGIC);
        entry.extend_from_slice(&key);
        entry.extend_from_slice(blake3::hash(&payload).as_bytes());
        entry.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        entry.extend_from_slice(&payload);
        let target = self.slot_path(&key);
        // An interrupted or competing writer costs one slot. Never overwrite
        // another writer's temporary file, including a pre-existing symlink.
        let temp = target.with_extension("tmp");
        let Ok(mut file) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        else {
            return;
        };
        let written = file.write_all(&entry);
        drop(file);
        if written.is_err() || fs::rename(&temp, &target).is_err() {
            let _ = fs::remove_file(&temp);
        }
    }

    fn key(&self, path: &Path, bytes: &[u8]) -> Option<[u8; 32]> {
        let path = path_bytes(path)?;
        let digest = blake3::hash(bytes);
        let mut hasher = blake3::Hasher::new();
        for part in [
            b"gitcortex-parse-cache".as_slice(),
            self.version.as_bytes(),
            env!("CARGO_PKG_VERSION").as_bytes(),
            self.identity.as_slice(),
            path.as_slice(),
            digest.as_bytes().as_slice(),
        ] {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        Some(*hasher.finalize().as_bytes())
    }

    fn slot_path(&self, key: &[u8; 32]) -> PathBuf {
        let mut head = [0u8; 8];
        head.copy_from_slice(&key[..8]);
        let slot = u64::from_le_bytes(head) % self.slots;
        self.scope_dir.join(format!("{slot:04x}.entry"))
    }
}

/// Canonical common git directory, accepted only for a main repository or a
/// linked worktree registered beneath it.
fn common_identity(repo: &Repository) -> Option<PathBuf> {
    let common = fs::canonicalize(repo.commondir()).ok()?;
    let git_dir = fs::canonicalize(repo.path()).ok()?;
    if !common.join("objects").is_dir() {
        return None;
    }
    let linked = git_dir
        .parent()
        .filter(|parent| parent.file_name().is_some_and(|name| name == "worktrees"))
        .and_then(Path::parent)
        == Some(common.as_path());
    (git_dir == common || linked).then_some(common)
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    Some(path.as_os_str().as_bytes().to_vec())
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Option<Vec<u8>> {
    path.to_str().map(|text| text.as_bytes().to_vec())
}

fn trusted_dir(dir: &Path, private: bool) -> bool {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => m,
        Ok(_) => return false,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mask = if private { 0o077 } else { 0o022 };
        meta.mode() & mask == 0
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, private);
        false
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    if !trusted_dir(dir, true) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IncrementalIndexer;

    const SRC: &[u8] = b"pub fn alpha() {}\n";

    fn commit_repo(root: &Path, files: &[(&str, &[u8])]) -> (Repository, String) {
        let repo = Repository::init(root).unwrap();
        for (name, bytes) in files {
            fs::write(root.join(name), bytes).unwrap();
        }
        let sha = {
            let mut index = repo.index().unwrap();
            index
                .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
                .unwrap();
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            let signature = git2::Signature::now("Test", "test@example.test").unwrap();
            repo.commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[])
                .unwrap()
                .to_string()
        };
        (repo, sha)
    }

    fn parse(path: &str, bytes: &[u8]) -> ParseResult {
        let path = Path::new(path);
        let parser = crate::parser::parser_for_path(path).unwrap();
        parser
            .parse(path, std::str::from_utf8(bytes).unwrap())
            .unwrap()
    }

    fn json(parsed: &ParseResult) -> String {
        serde_json::to_string(&(
            &parsed.nodes,
            &parsed.edges,
            &parsed.deferred_calls,
            &parsed.deferred_uses,
            &parsed.deferred_imports,
        ))
        .unwrap()
    }

    fn entries(cache: &ParseCache) -> Vec<PathBuf> {
        fs::read_dir(&cache.scope_dir)
            .map(|dir| dir.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn concurrent_writes_publish_only_complete_entries() {
        let root = tempfile::tempdir().unwrap();
        let repo_root = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_root.path(), &[("a.rs", SRC)]);
        let mut cache = ParseCache::open(root.path(), &repo).unwrap();
        cache.slots = 1;
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| cache.put(Path::new("a.rs"), SRC, &parse("a.rs", SRC)));
            }
        });
        assert!(cache.get(Path::new("a.rs"), SRC).is_some());
        let temp = cache.scope_dir.join("0000.tmp");
        fs::write(&temp, b"interrupted").unwrap();
        cache.put(Path::new("b.rs"), SRC, &parse("b.rs", SRC));
        assert_eq!(fs::read(&temp).unwrap(), b"interrupted");
        assert!(cache.get(Path::new("b.rs"), SRC).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_scope() {
        let root = tempfile::tempdir().unwrap();
        let repo_root = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_root.path(), &[("a.rs", SRC)]);
        std::os::unix::fs::symlink(repo_root.path(), root.path().join("gcx-facts-v1")).unwrap();
        assert!(ParseCache::open(root.path(), &repo).is_none());
    }

    #[test]
    fn independent_clones_do_not_share_entries() {
        let cache_root = tempfile::tempdir().unwrap();
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (repo_a, _) = commit_repo(a.path(), &[("a.rs", SRC)]);
        let (repo_b, _) = commit_repo(b.path(), &[("a.rs", SRC)]);
        let cache_a = ParseCache::open(cache_root.path(), &repo_a).unwrap();
        let cache_b = ParseCache::open(cache_root.path(), &repo_b).unwrap();
        assert_ne!(cache_a.identity, cache_b.identity);
        cache_a.put(Path::new("a.rs"), SRC, &parse("a.rs", SRC));
        assert!(cache_a.get(Path::new("a.rs"), SRC).is_some());
        assert!(cache_b.get(Path::new("a.rs"), SRC).is_none());
    }

    #[test]
    fn linked_worktree_reuses_main_entries() {
        let cache_root = tempfile::tempdir().unwrap();
        let main = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(main.path(), &[("a.rs", SRC)]);
        let worktree_path = holder.path().join("wt");
        repo.worktree("wt", &worktree_path, None).unwrap();
        let linked = Repository::open(&worktree_path).unwrap();
        let main_cache = ParseCache::open(cache_root.path(), &repo).unwrap();
        let linked_cache = ParseCache::open(cache_root.path(), &linked).unwrap();
        assert_eq!(main_cache.scope_dir, linked_cache.scope_dir);
        let parsed = parse("a.rs", SRC);
        main_cache.put(Path::new("a.rs"), SRC, &parsed);
        let reused = linked_cache.get(Path::new("a.rs"), SRC).unwrap();
        assert_eq!(json(&reused), json(&parsed));
    }

    #[test]
    fn relative_path_is_part_of_the_key() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let cache = ParseCache::open(cache_root.path(), &repo).unwrap();
        cache.put(Path::new("a.rs"), SRC, &parse("a.rs", SRC));
        assert!(cache.get(Path::new("b.rs"), SRC).is_none());
        assert!(cache.get(Path::new("sub/a.rs"), SRC).is_none());
    }

    #[test]
    fn relative_cache_root_is_disabled() {
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        assert!(ParseCache::open(Path::new("relative/cache"), &repo).is_none());
    }

    #[test]
    fn corrupt_or_truncated_entries_are_misses() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let cache = ParseCache::open(cache_root.path(), &repo).unwrap();
        let path = Path::new("a.rs");
        cache.put(path, SRC, &parse("a.rs", SRC));
        let file = cache.slot_path(&cache.key(path, SRC).unwrap());
        let original = fs::read(&file).unwrap();

        let mut flipped = original.clone();
        let last = flipped.len() - 2;
        flipped[last] ^= 0x01;
        fs::write(&file, &flipped).unwrap();
        assert!(cache.get(path, SRC).is_none());

        fs::write(&file, &original[..HEADER - 3]).unwrap();
        assert!(cache.get(path, SRC).is_none());

        fs::write(&file, &original).unwrap();
        assert!(cache.get(path, SRC).is_some());
    }

    #[test]
    fn oversized_payloads_and_slot_count_stay_bounded() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let mut cache = ParseCache::open(cache_root.path(), &repo).unwrap();
        cache.max_entry = 16;
        cache.put(Path::new("a.rs"), SRC, &parse("a.rs", SRC));
        assert!(cache.get(Path::new("a.rs"), SRC).is_none());
        assert!(entries(&cache).is_empty());

        cache.max_entry = MAX_ENTRY_BYTES;
        cache.slots = 4;
        for index in 0..64 {
            let source = format!("pub fn f{index}() {{}}\n");
            let name = format!("f{index}.rs");
            cache.put(
                Path::new(&name),
                source.as_bytes(),
                &parse(&name, source.as_bytes()),
            );
        }
        let files = entries(&cache);
        assert!(files.len() <= 4, "{files:?}");
        assert!(files
            .iter()
            .all(|f| f.extension().is_some_and(|e| e == "entry")));
    }

    #[test]
    fn changed_bytes_or_extractor_version_invalidate() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let mut cache = ParseCache::open(cache_root.path(), &repo).unwrap();
        let path = Path::new("a.rs");
        cache.put(path, SRC, &parse("a.rs", SRC));
        assert!(cache.get(path, b"pub fn beta() {}\n").is_none());
        cache.version = "parse-cache-test-next";
        assert!(cache.get(path, SRC).is_none());
    }

    #[test]
    fn cached_tree_index_matches_uncached_exactly() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (_, sha) = commit_repo(
            repo_dir.path(),
            &[
                ("a.rs", b"pub fn alpha() { beta(); }\n"),
                ("b.rs", b"pub fn beta() {}\npub fn beta() {}\n"),
                ("c.py", b"@dec\ndef gamma():\n    alpha()\n"),
            ],
        );
        let indexer = IncrementalIndexer::new(repo_dir.path()).unwrap();
        let root = Some(cache_root.path());
        let (plain, _) = indexer.run_tree_cached(&sha, None, None).unwrap();
        let (cold, _) = indexer.run_tree_cached(&sha, None, root).unwrap();
        assert_eq!(fs::read_dir(cache_root.path()).unwrap().count(), 1);
        let (warm, _) = indexer.run_tree_cached(&sha, None, root).unwrap();
        let canonical = |diff: &gitcortex_core::graph::GraphDiff| {
            let mut nodes: Vec<_> = diff.added_nodes.iter().map(|n| format!("{n:?}")).collect();
            let mut edges: Vec<_> = diff.added_edges.iter().map(|e| format!("{e:?}")).collect();
            let mut rest = vec![
                format!("{:?}", diff.deferred_calls),
                format!("{:?}", diff.deferred_imports),
                format!("{:?}", diff.deferred_annotated),
                format!("{:?}", diff.removed_files),
                format!("{:?}", diff.source_hashes),
            ];
            nodes.sort();
            edges.sort();
            rest.sort();
            (nodes, edges, rest)
        };
        assert_eq!(canonical(&plain), canonical(&cold));
        assert_eq!(canonical(&plain), canonical(&warm));
    }
}
