//! Opt-in, bounded reuse of committed-blob parse results across checkouts that
//! share one git common directory. Any doubt is a miss: the cache never fails
//! indexing and never shares graphs, only per-file parser output.

use std::{
    ffi::OsString,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, SystemTime},
};

use git2::Repository;
use gitcortex_core::graph::{Edge, Node, NodeId};

#[cfg(test)]
use crate::indexer::{MAX_SOURCE_BYTES, SUPPORTED_EXTENSIONS};
use crate::parser::ParseResult;

pub(crate) const ENV_VAR: &str = "GCX_PARSE_CACHE_DIR";
pub(crate) const MAX_BYTES_ENV_VAR: &str = "GCX_PARSE_CACHE_MAX_BYTES";
pub(crate) const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const SCOPE_DIR_NAME: &str = "gcx-facts-v2";

mod build_info {
    include!(concat!(env!("OUT_DIR"), "/parse_cache_build_info.rs"));
}

/// Build-derived fingerprint of `src/parser/**` and `src/indexer.rs` (including
/// `stabilize_parse_result`), computed automatically by `build.rs`.
const EXTRACTOR_VERSION: &str = build_info::EXTRACTOR_VERSION;
/// Build-derived `pulldown-cmark` version from `Cargo.lock`, computed by `build.rs`.
const MARKDOWN_PARSER_VERSION: &str = build_info::MARKDOWN_PARSER_VERSION;
const MAGIC: &[u8; 8] = b"GCXPC02\n";
/// Header layout: MAGIC (8) + KEY (32) + PAYLOAD_LEN (8) + CHECKSUM (32).
const HEADER_LEN: usize = MAGIC.len() + 32 + 8 + 32;
/// Upper bound on any single cached payload (also bounded by `max_bytes`).
const DEFAULT_MAX_ENTRY_BYTES: u64 = 2 * 1024 * 1024;
/// Stale temporary files older than this are swept during eviction.
const STALE_TMP_AGE: Duration = Duration::from_secs(60);
/// Minimum interval before refreshing an entry's mtime on a cache hit.
const LRU_TOUCH_INTERVAL: Duration = Duration::from_secs(10);

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CacheSettings {
    pub root: PathBuf,
    pub max_bytes: u64,
}

#[cfg(test)]
impl CacheSettings {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }

    pub(crate) fn with_max_bytes(root: PathBuf, max_bytes: u64) -> Self {
        Self { root, max_bytes }
    }
}

/// Opt-in configuration from environment variables.
///
/// Off by default: returns `None` unless `GCX_PARSE_CACHE_DIR` is set to a
/// non-empty absolute path (and `GCX_PARSE_CACHE_MAX_BYTES` is not `0`).
/// Always `None` when `build.rs` did not recognize the workspace layout.
pub(crate) fn settings_from_env() -> Option<CacheSettings> {
    if !build_info::PARSE_CACHE_SUPPORTED {
        return None;
    }
    settings_from_lookup(|name| std::env::var_os(name))
}

fn settings_from_lookup<F>(lookup: F) -> Option<CacheSettings>
where
    F: Fn(&str) -> Option<OsString>,
{
    let raw_root = lookup(ENV_VAR)?;
    if raw_root.is_empty() {
        return None;
    }
    let root = PathBuf::from(raw_root);
    if !root.is_absolute() {
        tracing::debug!(
            env = ENV_VAR,
            path = %root.display(),
            "ignoring non-absolute parse cache directory"
        );
        return None;
    }
    let max_bytes = match lookup(MAX_BYTES_ENV_VAR) {
        Some(raw) if !raw.is_empty() => {
            match raw.to_str().and_then(|s| s.trim().parse::<u64>().ok()) {
                Some(0) => return None,
                Some(cap) => cap,
                None => {
                    tracing::warn!(
                        env = MAX_BYTES_ENV_VAR,
                        "invalid parse cache byte cap; falling back to default"
                    );
                    DEFAULT_MAX_BYTES
                }
            }
        }
        _ => DEFAULT_MAX_BYTES,
    };
    Some(CacheSettings { root, max_bytes })
}

/// Language and extraction options that affect which files are parsed and how
/// syntax facts are extracted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LanguageOptions {
    pub supported_extensions: Vec<String>,
    pub max_source_bytes: usize,
    pub markdown_options_bits: u32,
    pub repo_config: Option<Vec<u8>>,
}

impl LanguageOptions {
    pub(crate) fn for_indexer(
        extensions: &[&str],
        max_source_bytes: usize,
        repo_config: Option<Vec<u8>>,
    ) -> Self {
        let mut supported_extensions: Vec<String> =
            extensions.iter().map(|ext| (*ext).to_owned()).collect();
        supported_extensions.sort();
        supported_extensions.dedup();
        Self {
            supported_extensions,
            max_source_bytes,
            markdown_options_bits: pulldown_cmark::Options::empty().bits(),
            repo_config,
        }
    }

    #[cfg(test)]
    pub(crate) fn default_indexer() -> Self {
        Self::for_indexer(SUPPORTED_EXTENSIONS, MAX_SOURCE_BYTES, None)
    }
}

/// Effective indexing configuration hashed into every cache key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CacheConfig {
    /// Raw bytes of `.gitcortex/ignore` in the indexed tree (`None` when absent).
    pub ignore_rules: Option<Vec<u8>>,
    /// Active language and parser options for the indexed tree.
    pub language_options: LanguageOptions,
}

#[cfg(test)]
impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            ignore_rules: None,
            language_options: LanguageOptions::default_indexer(),
        }
    }
}

impl CacheConfig {
    fn digest(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hash_part(&mut hasher, b"gitcortex-parse-cache-config-v2");
        match &self.ignore_rules {
            Some(bytes) => {
                hash_part(&mut hasher, b"ignore-present");
                hash_part(&mut hasher, bytes);
            }
            None => {
                hash_part(&mut hasher, b"ignore-absent");
            }
        }
        let opts = &self.language_options;
        let mut exts = opts.supported_extensions.clone();
        exts.sort();
        exts.dedup();
        hash_u64(&mut hasher, exts.len() as u64);
        for ext in &exts {
            hash_part(&mut hasher, ext.as_bytes());
        }
        hash_u64(&mut hasher, opts.max_source_bytes as u64);
        hash_u64(&mut hasher, u64::from(opts.markdown_options_bits));
        match &opts.repo_config {
            Some(bytes) => {
                hash_part(&mut hasher, b"repo-config-present");
                hash_part(&mut hasher, bytes);
            }
            None => {
                hash_part(&mut hasher, b"repo-config-absent");
            }
        }
        *hasher.finalize().as_bytes()
    }
}

#[derive(Debug, Default)]
struct AtomicCacheStats {
    hits: AtomicU64,
    misses: AtomicU64,
    puts: AtomicU64,
    corrupt_discarded: AtomicU64,
    evictions: AtomicU64,
    skipped_oversized: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub puts: u64,
    pub corrupt_discarded: u64,
    pub evictions: u64,
    pub skipped_oversized: u64,
}

struct EvictionState {
    estimated_bytes: Option<u64>,
}

fn default_grammar_runtime_version() -> String {
    format!(
        "ts-abi-{}-min-{}:tree-sitter={}:tree-sitter-rust={}:tree-sitter-python={}:tree-sitter-typescript={}:tree-sitter-javascript={}:tree-sitter-go={}:tree-sitter-java={}:pulldown-cmark={}",
        tree_sitter::LANGUAGE_VERSION,
        tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION,
        build_info::TREE_SITTER_VERSION,
        build_info::TREE_SITTER_RUST_VERSION,
        build_info::TREE_SITTER_PYTHON_VERSION,
        build_info::TREE_SITTER_TYPESCRIPT_VERSION,
        build_info::TREE_SITTER_JAVASCRIPT_VERSION,
        build_info::TREE_SITTER_GO_VERSION,
        build_info::TREE_SITTER_JAVA_VERSION,
        build_info::PULLDOWN_CMARK_VERSION,
    )
}

fn ts_grammar_fingerprint(
    tag: &str,
    crate_version: &str,
    language: tree_sitter::Language,
    node_types: &str,
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hash_part(&mut hasher, b"tree-sitter-grammar-v2");
    hash_part(&mut hasher, tag.as_bytes());
    hash_part(&mut hasher, build_info::TREE_SITTER_VERSION.as_bytes());
    hash_part(&mut hasher, crate_version.as_bytes());
    hash_u64(&mut hasher, tree_sitter::LANGUAGE_VERSION as u64);
    hash_u64(
        &mut hasher,
        tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION as u64,
    );
    hash_part(&mut hasher, tree_sitter::PARSER_HEADER.as_bytes());
    hash_part(&mut hasher, language.name().unwrap_or("").as_bytes());
    hash_u64(&mut hasher, language.abi_version() as u64);
    if let Some(meta) = language.metadata() {
        hash_part(&mut hasher, b"meta-present");
        hash_u64(&mut hasher, u64::from(meta.major_version));
        hash_u64(&mut hasher, u64::from(meta.minor_version));
        hash_u64(&mut hasher, u64::from(meta.patch_version));
    } else {
        hash_part(&mut hasher, b"meta-absent");
    }
    hash_u64(&mut hasher, language.node_kind_count() as u64);
    hash_u64(&mut hasher, language.field_count() as u64);
    hash_u64(&mut hasher, language.parse_state_count() as u64);
    hash_part(&mut hasher, node_types.as_bytes());
    *hasher.finalize().as_bytes()
}

/// Deterministic fingerprint of the live compiled grammar/parser for `path`.
///
/// Computed once per language per process and cached in a `OnceLock`.
pub(crate) fn grammar_version_for_path(path: &Path) -> Option<[u8; 32]> {
    let ext = path.extension()?.to_str()?;
    match ext {
        "rs" => {
            static FP: OnceLock<[u8; 32]> = OnceLock::new();
            Some(*FP.get_or_init(|| {
                ts_grammar_fingerprint(
                    "rust",
                    build_info::TREE_SITTER_RUST_VERSION,
                    tree_sitter_rust::LANGUAGE.into(),
                    tree_sitter_rust::NODE_TYPES,
                )
            }))
        }
        "py" => {
            static FP: OnceLock<[u8; 32]> = OnceLock::new();
            Some(*FP.get_or_init(|| {
                ts_grammar_fingerprint(
                    "python",
                    build_info::TREE_SITTER_PYTHON_VERSION,
                    tree_sitter_python::LANGUAGE.into(),
                    tree_sitter_python::NODE_TYPES,
                )
            }))
        }
        "ts" => {
            static FP: OnceLock<[u8; 32]> = OnceLock::new();
            Some(*FP.get_or_init(|| {
                ts_grammar_fingerprint(
                    "typescript",
                    build_info::TREE_SITTER_TYPESCRIPT_VERSION,
                    tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                    tree_sitter_typescript::TYPESCRIPT_NODE_TYPES,
                )
            }))
        }
        "tsx" => {
            static FP: OnceLock<[u8; 32]> = OnceLock::new();
            Some(*FP.get_or_init(|| {
                ts_grammar_fingerprint(
                    "tsx",
                    build_info::TREE_SITTER_TYPESCRIPT_VERSION,
                    tree_sitter_typescript::LANGUAGE_TSX.into(),
                    tree_sitter_typescript::TSX_NODE_TYPES,
                )
            }))
        }
        "js" | "jsx" | "mjs" | "cjs" => {
            static FP: OnceLock<[u8; 32]> = OnceLock::new();
            Some(*FP.get_or_init(|| {
                ts_grammar_fingerprint(
                    "javascript",
                    build_info::TREE_SITTER_JAVASCRIPT_VERSION,
                    tree_sitter_javascript::LANGUAGE.into(),
                    tree_sitter_javascript::NODE_TYPES,
                )
            }))
        }
        "go" => {
            static FP: OnceLock<[u8; 32]> = OnceLock::new();
            Some(*FP.get_or_init(|| {
                ts_grammar_fingerprint(
                    "go",
                    build_info::TREE_SITTER_GO_VERSION,
                    tree_sitter_go::LANGUAGE.into(),
                    tree_sitter_go::NODE_TYPES,
                )
            }))
        }
        "java" => {
            static FP: OnceLock<[u8; 32]> = OnceLock::new();
            Some(*FP.get_or_init(|| {
                ts_grammar_fingerprint(
                    "java",
                    build_info::TREE_SITTER_JAVA_VERSION,
                    tree_sitter_java::LANGUAGE.into(),
                    tree_sitter_java::NODE_TYPES,
                )
            }))
        }
        "md" | "markdown" => {
            static FP: OnceLock<[u8; 32]> = OnceLock::new();
            Some(*FP.get_or_init(|| {
                let mut hasher = blake3::Hasher::new();
                hash_part(&mut hasher, b"pulldown-cmark-parser-v1");
                hash_part(&mut hasher, MARKDOWN_PARSER_VERSION.as_bytes());
                hash_u64(
                    &mut hasher,
                    u64::from(pulldown_cmark::Options::empty().bits()),
                );
                *hasher.finalize().as_bytes()
            }))
        }
        _ => None,
    }
}

pub(crate) struct ParseCache {
    root: PathBuf,
    scope_dir: PathBuf,
    identity: Vec<u8>,
    version: String,
    grammar_version: String,
    config_digest: [u8; 32],
    max_entry: u64,
    max_bytes: u64,
    eviction: Mutex<EvictionState>,
    stats: AtomicCacheStats,
}

impl ParseCache {
    /// `None` unless `settings.root` is absolute, `settings.max_bytes > 0`, the
    /// directory permissions are trusted, and the repository's common git
    /// directory is unambiguous.
    pub(crate) fn open(
        settings: &CacheSettings,
        repo: &Repository,
        config: CacheConfig,
    ) -> Option<Self> {
        if !build_info::PARSE_CACHE_SUPPORTED {
            return None;
        }
        let root = &settings.root;
        if !root.is_absolute() || settings.max_bytes == 0 {
            return None;
        }
        let identity = path_bytes(&common_identity(repo)?)?;
        let scope_dir = root.join(SCOPE_DIR_NAME);
        if !trusted_dir(root, false) || !trusted_dir(&scope_dir, true) {
            return None;
        }
        Some(Self {
            root: root.to_path_buf(),
            scope_dir,
            identity,
            version: EXTRACTOR_VERSION.to_owned(),
            grammar_version: default_grammar_runtime_version(),
            config_digest: config.digest(),
            max_entry: DEFAULT_MAX_ENTRY_BYTES,
            max_bytes: settings.max_bytes,
            eviction: Mutex::new(EvictionState {
                estimated_bytes: None,
            }),
            stats: AtomicCacheStats::default(),
        })
    }

    pub(crate) fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.stats.hits.load(Ordering::Relaxed),
            misses: self.stats.misses.load(Ordering::Relaxed),
            puts: self.stats.puts.load(Ordering::Relaxed),
            corrupt_discarded: self.stats.corrupt_discarded.load(Ordering::Relaxed),
            evictions: self.stats.evictions.load(Ordering::Relaxed),
            skipped_oversized: self.stats.skipped_oversized.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn get(&self, path: &Path, bytes: &[u8]) -> Option<ParseResult> {
        let key = self.key(path, bytes)?;
        if !trusted_dir(&self.root, false) || !trusted_dir(&self.scope_dir, true) {
            self.stats.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let file_path = self.entry_path(&key);
        let lstat = match fs::symlink_metadata(&file_path) {
            Ok(meta) => meta,
            Err(_) => {
                self.stats.misses.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        if !lstat.is_file() {
            // Never follow symlinks or read non-regular files.
            self.stats.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let max_file_len = (HEADER_LEN as u64)
            .saturating_add(self.max_entry)
            .min(self.max_bytes);
        if lstat.len() < HEADER_LEN as u64 || lstat.len() > max_file_len {
            self.discard_corrupt(&file_path, "entry length out of bounds");
            return None;
        }
        let Ok(file) = fs::File::open(&file_path) else {
            self.stats.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let Ok(fstat) = file.metadata() else {
            self.stats.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        if !same_regular_file(&lstat, &fstat) {
            self.stats.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let mut data = Vec::with_capacity(fstat.len().min(max_file_len) as usize);
        let mut reader = (&file).take(max_file_len.saturating_add(1));
        if reader.read_to_end(&mut data).is_err() {
            self.stats.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if data.len() as u64 > max_file_len {
            self.discard_corrupt(&file_path, "entry grew beyond size bound");
            return None;
        }
        let Some(parsed) = decode_and_verify(&data, &key) else {
            self.discard_corrupt(&file_path, "checksum, framing, or payload invalid");
            return None;
        };
        touch_for_lru(&file, &fstat);
        self.stats.hits.fetch_add(1, Ordering::Relaxed);
        Some(parsed)
    }

    /// Best effort atomic write with bounded byte-cap eviction. Never fails indexing.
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
        let entry_len = (HEADER_LEN as u64).saturating_add(payload.len() as u64);
        if payload.len() as u64 > self.max_entry || entry_len > self.max_bytes {
            self.stats.skipped_oversized.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if !trusted_dir(&self.root, false) {
            return;
        }
        let scope_existed = self.scope_dir.is_dir();
        if create_private_dir(&self.scope_dir).is_err() {
            return;
        }
        if !scope_existed {
            if !trusted_dir(&self.root, false) {
                return;
            }
            if let Ok(mut state) = self.eviction.lock() {
                state.estimated_bytes = None;
            }
        }
        let entry = encode_entry(&key, &payload);
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = self
            .scope_dir
            .join(format!(".tmp-{}-{seq}", std::process::id()));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let Ok(mut file) = opts.open(&temp) else {
            return;
        };
        let written = file.write_all(&entry);
        drop(file);
        let target = self.entry_path(&key);
        if written.is_err() || fs::rename(&temp, &target).is_err() {
            let _ = fs::remove_file(&temp);
            return;
        }
        self.stats.puts.fetch_add(1, Ordering::Relaxed);
        self.enforce_budget(&target, entry_len);
    }

    pub(crate) fn key(&self, path: &Path, bytes: &[u8]) -> Option<[u8; 32]> {
        let path_raw = path_bytes(path)?;
        let grammar_fp = grammar_version_for_path(path)?;
        let content_digest = blake3::hash(bytes);
        let mut hasher = blake3::Hasher::new();
        hash_part(&mut hasher, b"gitcortex-parse-cache-key-v2");
        hash_part(&mut hasher, self.version.as_bytes());
        hash_part(&mut hasher, env!("CARGO_PKG_VERSION").as_bytes());
        hash_part(&mut hasher, self.grammar_version.as_bytes());
        hash_part(&mut hasher, &grammar_fp);
        hash_part(&mut hasher, &self.config_digest);
        hash_part(&mut hasher, &self.identity);
        hash_part(&mut hasher, &path_raw);
        hash_part(&mut hasher, content_digest.as_bytes());
        Some(*hasher.finalize().as_bytes())
    }

    fn entry_path(&self, key: &[u8; 32]) -> PathBuf {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut name = String::with_capacity(64 + 6);
        for &byte in key {
            name.push(HEX[(byte >> 4) as usize] as char);
            name.push(HEX[(byte & 0x0f) as usize] as char);
        }
        name.push_str(".entry");
        self.scope_dir.join(name)
    }

    fn discard_corrupt(&self, file: &Path, reason: &str) {
        tracing::debug!(
            path = %file.display(),
            reason,
            "discarding corrupt parse cache entry"
        );
        let _ = fs::remove_file(file);
        self.stats.corrupt_discarded.fetch_add(1, Ordering::Relaxed);
        self.stats.misses.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut state) = self.eviction.lock() {
            state.estimated_bytes = None;
        }
    }

    fn enforce_budget(&self, keep: &Path, added_bytes: u64) {
        let Ok(mut state) = self.eviction.lock() else {
            return;
        };
        if let Some(current) = state.estimated_bytes {
            let next = current.saturating_add(added_bytes);
            if next <= self.max_bytes {
                state.estimated_bytes = Some(next);
                return;
            }
        }
        let now = SystemTime::now();
        let Ok(read_dir) = fs::read_dir(&self.scope_dir) else {
            state.estimated_bytes = None;
            return;
        };
        let mut total_bytes: u64 = 0;
        let mut candidates: Vec<(SystemTime, PathBuf, u64)> = Vec::new();
        for item in read_dir.flatten() {
            let path = item.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let name = item.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(".tmp-") || name_str.ends_with(".tmp") {
                let is_stale = meta
                    .modified()
                    .ok()
                    .and_then(|mtime| now.duration_since(mtime).ok())
                    .is_some_and(|age| age >= STALE_TMP_AGE);
                if is_stale {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if !name_str.ends_with(".entry") {
                continue;
            }
            let len = meta.len();
            total_bytes = total_bytes.saturating_add(len);
            if path != keep {
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                candidates.push((mtime, path, len));
            }
        }

        if total_bytes > self.max_bytes {
            candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let target_bytes = if self.max_bytes >= added_bytes.saturating_mul(16) {
                self.max_bytes
                    .saturating_sub(self.max_bytes / 10)
                    .max(added_bytes)
                    .min(self.max_bytes)
            } else {
                self.max_bytes
            };
            let mut evicted = 0u64;
            for (_, path, len) in candidates {
                if total_bytes <= target_bytes {
                    break;
                }
                if fs::remove_file(&path).is_ok() {
                    total_bytes = total_bytes.saturating_sub(len);
                    evicted += 1;
                }
            }
            if evicted > 0 {
                self.stats.evictions.fetch_add(evicted, Ordering::Relaxed);
            }
        }
        state.estimated_bytes = Some(total_bytes);
    }
}

fn hash_part(hasher: &mut blake3::Hasher, part: &[u8]) {
    hasher.update(&(part.len() as u64).to_le_bytes());
    hasher.update(part);
}

fn hash_u64(hasher: &mut blake3::Hasher, value: u64) {
    hasher.update(&value.to_le_bytes());
}

fn entry_checksum(key: &[u8; 32], payload_len: u64, payload: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(MAGIC);
    hasher.update(key);
    hasher.update(&payload_len.to_le_bytes());
    hasher.update(payload);
    *hasher.finalize().as_bytes()
}

fn encode_entry(key: &[u8; 32], payload: &[u8]) -> Vec<u8> {
    let payload_len = payload.len() as u64;
    let checksum = entry_checksum(key, payload_len, payload);
    let mut entry = Vec::with_capacity(HEADER_LEN + payload.len());
    entry.extend_from_slice(MAGIC);
    entry.extend_from_slice(key);
    entry.extend_from_slice(&payload_len.to_le_bytes());
    entry.extend_from_slice(&checksum);
    entry.extend_from_slice(payload);
    entry
}

fn decode_and_verify(data: &[u8], expected_key: &[u8; 32]) -> Option<ParseResult> {
    if data.len() < HEADER_LEN {
        return None;
    }
    let (head, payload) = data.split_at(HEADER_LEN);
    let (magic, rest) = head.split_at(MAGIC.len());
    let (stored_key, rest) = rest.split_at(32);
    let (len_bytes, stored_checksum) = rest.split_at(8);
    let payload_len = u64::from_le_bytes(len_bytes.try_into().ok()?);
    if magic != MAGIC
        || stored_key != expected_key.as_slice()
        || payload_len != payload.len() as u64
    {
        return None;
    }
    let expected_checksum = entry_checksum(expected_key, payload_len, payload);
    if stored_checksum != expected_checksum.as_slice() {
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

fn same_regular_file(lstat: &fs::Metadata, fstat: &fs::Metadata) -> bool {
    if !fstat.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        lstat.dev() == fstat.dev() && lstat.ino() == fstat.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = lstat;
        true
    }
}

fn touch_for_lru(file: &fs::File, meta: &fs::Metadata) {
    let stale = meta
        .modified()
        .ok()
        .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
        .is_some_and(|age| age >= LRU_TOUCH_INTERVAL);
    if stale {
        let _ = file.set_modified(SystemTime::now());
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

#[cfg(unix)]
fn current_euid() -> Option<u32> {
    static EUID: OnceLock<u32> = OnceLock::new();
    if let Some(&uid) = EUID.get() {
        return Some(uid);
    }
    let uid = probe_process_euid()?;
    let _ = EUID.set(uid);
    Some(uid)
}

#[cfg(unix)]
fn probe_process_euid() -> Option<u32> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let pid = std::process::id();
    let candidate_dirs = [std::env::temp_dir(), PathBuf::from("/tmp")];
    for base in candidate_dirs {
        for _ in 0..16 {
            let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let probe = base.join(format!(".gcx-euid-probe-{pid}-{seq}"));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&probe)
            {
                Ok(file) => {
                    let uid = file.metadata().ok().map(|meta| meta.uid());
                    drop(file);
                    let _ = fs::remove_file(&probe);
                    if uid.is_some() {
                        return uid;
                    }
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => break,
            }
        }
    }
    None
}

fn trusted_dir(dir: &Path, private: bool) -> bool {
    #[cfg(unix)]
    {
        let Some(expected_uid) = current_euid() else {
            return false;
        };
        trusted_dir_for_uid(dir, expected_uid, private)
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, private);
        false
    }
}

#[cfg(unix)]
fn trusted_dir_for_uid(dir: &Path, expected_uid: u32, private: bool) -> bool {
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    if !dir.is_absolute()
        || dir
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }

    let (target_dir, target_meta, target_private) = match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => (dir, meta, private),
        Ok(_) => return false,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let Some((ancestor, meta)) = nearest_existing_ancestor(dir) else {
                return false;
            };
            if !meta.is_dir() {
                return false;
            }
            (ancestor, meta, false)
        }
        Err(_) => return false,
    };

    let mask = if target_private { 0o077 } else { 0o022 };
    if target_meta.uid() != expected_uid || target_meta.mode() & mask != 0 {
        return false;
    }

    if !trusted_ancestors(target_dir, expected_uid, true) {
        return false;
    }

    let Ok(canonical) = fs::canonicalize(target_dir) else {
        return false;
    };
    let Ok(canon_meta) = fs::symlink_metadata(&canonical) else {
        return false;
    };
    if !canon_meta.is_dir()
        || canon_meta.dev() != target_meta.dev()
        || canon_meta.ino() != target_meta.ino()
    {
        return false;
    }
    trusted_ancestors(&canonical, expected_uid, false)
}

#[cfg(unix)]
fn nearest_existing_ancestor(dir: &Path) -> Option<(&Path, fs::Metadata)> {
    let mut current = dir.parent()?;
    loop {
        match fs::symlink_metadata(current) {
            Ok(meta) => return Some((current, meta)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                current = current.parent()?;
            }
            Err(_) => return None,
        }
    }
}

#[cfg(unix)]
fn trusted_ancestors(dir: &Path, expected_uid: u32, allow_owned_symlinks: bool) -> bool {
    use std::os::unix::fs::MetadataExt;

    let mut current = dir.parent();
    while let Some(ancestor) = current {
        let Ok(meta) = fs::symlink_metadata(ancestor) else {
            return false;
        };
        if meta.file_type().is_symlink() {
            if !allow_owned_symlinks || !trusted_ancestor_owner(meta.uid(), expected_uid) {
                return false;
            }
        } else if !meta.is_dir() || !trusted_ancestor_meta(&meta, expected_uid) {
            return false;
        }
        current = ancestor.parent();
    }
    true
}

#[cfg(unix)]
fn trusted_ancestor_owner(uid: u32, expected_uid: u32) -> bool {
    uid == expected_uid || uid == 0
}

#[cfg(unix)]
fn trusted_ancestor_meta(meta: &fs::Metadata, expected_uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;

    let uid = meta.uid();
    if !trusted_ancestor_owner(uid, expected_uid) {
        return false;
    }
    let mode = meta.mode();
    // Ancestors must not be group- or world-writable, except root-owned sticky
    // system directories (e.g. `/tmp` at 01777) where non-owners cannot rename
    // or unlink entries owned by `expected_uid`.
    mode & 0o022 == 0 || (uid == 0 && mode & 0o1000 != 0)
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
    use crate::{
        tree_source::{SourceProvider, TreeSource},
        IncrementalIndexer,
    };

    const SRC: &[u8] = b"pub fn alpha() {}\n";

    fn commit_repo(root: &Path, files: &[(&str, &[u8])]) -> (Repository, String) {
        let repo = Repository::init(root).unwrap();
        let sha = add_commit(&repo, root, files, None);
        (repo, sha)
    }

    fn add_commit(
        repo: &Repository,
        root: &Path,
        files: &[(&str, &[u8])],
        parent: Option<&str>,
    ) -> String {
        for (name, bytes) in files {
            let full = root.join(name);
            if let Some(dir) = full.parent() {
                fs::create_dir_all(dir).unwrap();
            }
            fs::write(full, bytes).unwrap();
        }
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = git2::Signature::now("Test", "test@example.test").unwrap();
        let parents: Vec<git2::Commit<'_>> = parent
            .map(|sha| repo.revparse_single(sha).unwrap().peel_to_commit().unwrap())
            .into_iter()
            .collect();
        let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "fixture",
            &tree,
            &parent_refs,
        )
        .unwrap()
        .to_string()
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
            &parsed.deferred_implements,
            &parsed.deferred_inherits,
            &parsed.deferred_throws,
            &parsed.deferred_annotated,
            &parsed.deferred_imports,
            &parsed.deferred_doc_refs,
        ))
        .unwrap()
    }

    fn entries(cache: &ParseCache) -> Vec<PathBuf> {
        fs::read_dir(&cache.scope_dir)
            .map(|dir| dir.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default()
    }

    fn dir_bytes(dir: &Path) -> u64 {
        fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|entry| entry.ok())
                    .filter_map(|entry| fs::symlink_metadata(entry.path()).ok())
                    .filter(|meta| meta.is_file())
                    .map(|meta| meta.len())
                    .sum()
            })
            .unwrap_or(0)
    }

    fn canonical_diff(diff: &gitcortex_core::graph::GraphDiff) -> Vec<Vec<String>> {
        fn sorted_debug<T: std::fmt::Debug>(items: &[T]) -> Vec<String> {
            let mut out: Vec<String> = items.iter().map(|item| format!("{item:?}")).collect();
            out.sort();
            out
        }
        vec![
            sorted_debug(&diff.source_hashes),
            sorted_debug(&diff.added_nodes),
            sorted_debug(&diff.modified_nodes),
            sorted_debug(&diff.removed_node_ids),
            sorted_debug(&diff.removed_files),
            sorted_debug(&diff.added_edges),
            sorted_debug(&diff.removed_edges),
            sorted_debug(&diff.deferred_calls),
            sorted_debug(&diff.deferred_uses),
            sorted_debug(&diff.deferred_imports),
            sorted_debug(&diff.deferred_implements),
            sorted_debug(&diff.deferred_inherits),
            sorted_debug(&diff.deferred_throws),
            sorted_debug(&diff.deferred_annotated),
            sorted_debug(&diff.deferred_doc_refs),
        ]
    }

    // ── Key invalidation tests for every required component ───────────────────

    #[test]
    fn relative_path_is_part_of_the_key() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let cache = ParseCache::open(
            &CacheSettings::new(cache_root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        cache.put(Path::new("a.rs"), SRC, &parse("a.rs", SRC));
        assert!(cache.get(Path::new("a.rs"), SRC).is_some());
        assert!(cache.get(Path::new("b.rs"), SRC).is_none());
        assert!(cache.get(Path::new("sub/a.rs"), SRC).is_none());
    }

    #[test]
    fn changed_content_invalidates_key() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let cache = ParseCache::open(
            &CacheSettings::new(cache_root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        let path = Path::new("a.rs");
        cache.put(path, SRC, &parse("a.rs", SRC));
        assert_ne!(cache.key(path, SRC), cache.key(path, b"pub fn beta() {}\n"));
        assert!(cache.get(path, b"pub fn beta() {}\n").is_none());
    }

    #[test]
    fn changed_grammar_version_invalidates_key() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let mut cache = ParseCache::open(
            &CacheSettings::new(cache_root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        let path = Path::new("a.rs");
        let k1 = cache.key(path, SRC).unwrap();
        cache.put(path, SRC, &parse("a.rs", SRC));
        assert!(cache.get(path, SRC).is_some());

        cache.grammar_version = "grammar-v999".to_owned();
        let k2 = cache.key(path, SRC).unwrap();
        assert_ne!(
            k1, k2,
            "grammar/parser version change must change cache key"
        );
        assert!(
            cache.get(path, SRC).is_none(),
            "grammar/parser version change must invalidate cached entry"
        );
    }

    #[test]
    fn grammar_fingerprints_differ_across_languages() {
        let exts = [
            "a.rs", "a.py", "a.ts", "a.tsx", "a.js", "a.go", "a.java", "a.md",
        ];
        let mut seen = std::collections::HashSet::new();
        for name in exts {
            let fp = grammar_version_for_path(Path::new(name))
                .expect("supported language must have a grammar fingerprint");
            assert!(
                seen.insert(fp),
                "grammar fingerprint for {name} collided with another language"
            );
        }
        assert_eq!(
            grammar_version_for_path(Path::new("a.js")),
            grammar_version_for_path(Path::new("a.jsx"))
        );
        assert_eq!(
            grammar_version_for_path(Path::new("a.md")),
            grammar_version_for_path(Path::new("a.markdown"))
        );
        assert!(grammar_version_for_path(Path::new("a.unknown")).is_none());
    }

    #[test]
    fn changed_extractor_version_invalidates_key() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let mut cache = ParseCache::open(
            &CacheSettings::new(cache_root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        let path = Path::new("a.rs");
        let k1 = cache.key(path, SRC).unwrap();
        cache.put(path, SRC, &parse("a.rs", SRC));
        assert!(cache.get(path, SRC).is_some());

        cache.version = "parse-cache-next".to_owned();
        let k2 = cache.key(path, SRC).unwrap();
        assert_ne!(k1, k2, "extractor version change must change cache key");
        assert!(cache.get(path, SRC).is_none());
    }

    #[test]
    fn changed_ignore_rules_invalidate_key() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let settings = CacheSettings::new(cache_root.path().to_owned());
        let path = Path::new("a.rs");

        let cfg_none = CacheConfig {
            ignore_rules: None,
            ..CacheConfig::default()
        };
        let cfg_empty = CacheConfig {
            ignore_rules: Some(Vec::new()),
            ..CacheConfig::default()
        };
        let cfg_a = CacheConfig {
            ignore_rules: Some(b"ignored.rs\n".to_vec()),
            ..CacheConfig::default()
        };
        let cfg_b = CacheConfig {
            ignore_rules: Some(b"other.rs\n".to_vec()),
            ..CacheConfig::default()
        };

        let c_none = ParseCache::open(&settings, &repo, cfg_none).unwrap();
        let c_empty = ParseCache::open(&settings, &repo, cfg_empty).unwrap();
        let c_a = ParseCache::open(&settings, &repo, cfg_a).unwrap();
        let c_b = ParseCache::open(&settings, &repo, cfg_b).unwrap();

        let keys = [
            c_none.key(path, SRC).unwrap(),
            c_empty.key(path, SRC).unwrap(),
            c_a.key(path, SRC).unwrap(),
            c_b.key(path, SRC).unwrap(),
        ];
        let unique: std::collections::HashSet<_> = keys.into_iter().collect();
        assert_eq!(
            unique.len(),
            4,
            "absent, empty, and distinct ignore rules must all produce distinct keys"
        );

        c_a.put(path, SRC, &parse("a.rs", SRC));
        assert!(c_a.get(path, SRC).is_some());
        assert!(
            c_b.get(path, SRC).is_none(),
            "ignore rule change must invalidate cached entry"
        );
        assert!(c_none.get(path, SRC).is_none());
    }

    #[test]
    fn changed_language_options_invalidate_key() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let settings = CacheSettings::new(cache_root.path().to_owned());
        let path = Path::new("a.rs");

        let base_cfg = CacheConfig::default();
        let mut ext_cfg = base_cfg.clone();
        ext_cfg.language_options.supported_extensions = vec!["rs".to_owned()];
        let mut size_cfg = base_cfg.clone();
        size_cfg.language_options.max_source_bytes = 256 * 1024;
        let mut md_cfg = base_cfg.clone();
        md_cfg.language_options.markdown_options_bits = 1;
        let mut toml_cfg = base_cfg.clone();
        toml_cfg.language_options.repo_config = Some(b"[index]\nlanguages = [\"rust\"]\n".to_vec());

        let base = ParseCache::open(&settings, &repo, base_cfg).unwrap();
        base.put(path, SRC, &parse("a.rs", SRC));
        assert!(base.get(path, SRC).is_some());

        for (label, cfg) in [
            ("supported_extensions", ext_cfg),
            ("max_source_bytes", size_cfg),
            ("markdown_options_bits", md_cfg),
            ("repo_config", toml_cfg),
        ] {
            let other = ParseCache::open(&settings, &repo, cfg).unwrap();
            assert_ne!(
                base.key(path, SRC),
                other.key(path, SRC),
                "language option `{label}` change must change cache key"
            );
            assert!(
                other.get(path, SRC).is_none(),
                "language option `{label}` change must invalidate cached entry"
            );
        }
    }

    #[test]
    fn tree_source_ignore_rules_change_invalidates_cache_key() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, sha1) = commit_repo(
            repo_dir.path(),
            &[("a.rs", SRC), (".gitcortex/ignore", b"x.rs\n")],
        );
        let sha2 = add_commit(
            &repo,
            repo_dir.path(),
            &[(".gitcortex/ignore", b"y.rs\n")],
            Some(&sha1),
        );
        let settings = CacheSettings::new(cache_root.path().to_owned());
        let src1 = TreeSource::new(repo_dir.path(), &sha1, Some(&settings)).unwrap();
        let src2 = TreeSource::new(repo_dir.path(), &sha2, Some(&settings)).unwrap();
        let k1 = src1
            .parse_cache()
            .unwrap()
            .key(Path::new("a.rs"), SRC)
            .unwrap();
        let k2 = src2
            .parse_cache()
            .unwrap()
            .key(Path::new("a.rs"), SRC)
            .unwrap();
        assert_ne!(
            k1, k2,
            "TreeSource must include commit ignore rules in cache key"
        );
    }

    #[test]
    fn tree_source_repo_config_change_invalidates_cache_key() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, sha1) = commit_repo(
            repo_dir.path(),
            &[
                ("a.rs", SRC),
                (
                    ".gitcortex/config.toml",
                    b"[index]\nmax_file_size_kb = 500\n",
                ),
            ],
        );
        let sha2 = add_commit(
            &repo,
            repo_dir.path(),
            &[(
                ".gitcortex/config.toml",
                b"[index]\nmax_file_size_kb = 250\n",
            )],
            Some(&sha1),
        );
        let settings = CacheSettings::new(cache_root.path().to_owned());
        let src1 = TreeSource::new(repo_dir.path(), &sha1, Some(&settings)).unwrap();
        let src2 = TreeSource::new(repo_dir.path(), &sha2, Some(&settings)).unwrap();
        let k1 = src1
            .parse_cache()
            .unwrap()
            .key(Path::new("a.rs"), SRC)
            .unwrap();
        let k2 = src2
            .parse_cache()
            .unwrap()
            .key(Path::new("a.rs"), SRC)
            .unwrap();
        assert_ne!(
            k1, k2,
            "TreeSource must include commit language config in cache key"
        );
    }

    // ── Corrupt-entry rejection & discard tests ───────────────────────────────

    #[test]
    fn corrupt_payload_is_discarded_and_never_trusted() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let cache = ParseCache::open(
            &CacheSettings::new(cache_root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        let path = Path::new("a.rs");
        cache.put(path, SRC, &parse("a.rs", SRC));
        let file = entries(&cache)
            .into_iter()
            .find(|p| p.extension().is_some_and(|e| e == "entry"))
            .expect("entry written");
        let mut flipped = fs::read(&file).unwrap();
        let last = flipped.len() - 2;
        flipped[last] ^= 0x01;
        fs::write(&file, &flipped).unwrap();

        assert!(cache.get(path, SRC).is_none());
        assert!(
            !file.exists(),
            "corrupt payload entry must be discarded from disk on rejection"
        );
        assert_eq!(cache.stats().corrupt_discarded, 1);
    }

    #[test]
    fn corrupt_header_and_truncated_entries_are_discarded() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let cache = ParseCache::open(
            &CacheSettings::new(cache_root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        let path = Path::new("a.rs");
        cache.put(path, SRC, &parse("a.rs", SRC));
        let file = entries(&cache)
            .into_iter()
            .find(|p| p.extension().is_some_and(|e| e == "entry"))
            .expect("entry written");
        let original = fs::read(&file).unwrap();

        // 1. Corrupt magic byte
        let mut bad_magic = original.clone();
        bad_magic[0] ^= 0xff;
        fs::write(&file, &bad_magic).unwrap();
        assert!(cache.get(path, SRC).is_none());
        assert!(!file.exists(), "bad-magic entry must be discarded");

        // 2. Corrupt key byte
        let mut bad_key = original.clone();
        bad_key[MAGIC.len()] ^= 0x01;
        fs::write(&file, &bad_key).unwrap();
        assert!(cache.get(path, SRC).is_none());
        assert!(!file.exists(), "bad-key entry must be discarded");

        // 3. Corrupt payload_len byte
        let mut bad_len = original.clone();
        bad_len[MAGIC.len() + 32] ^= 0x01;
        fs::write(&file, &bad_len).unwrap();
        assert!(cache.get(path, SRC).is_none());
        assert!(!file.exists(), "bad-length entry must be discarded");

        // 4. Corrupt checksum byte
        let mut bad_checksum = original.clone();
        bad_checksum[MAGIC.len() + 32 + 8] ^= 0x01;
        fs::write(&file, &bad_checksum).unwrap();
        assert!(cache.get(path, SRC).is_none());
        assert!(!file.exists(), "bad-checksum entry must be discarded");

        // 5. Truncated file
        fs::write(&file, &original[..12]).unwrap();
        assert!(cache.get(path, SRC).is_none());
        assert!(!file.exists(), "truncated entry must be discarded");

        // 6. Trailing garbage
        let mut trailing = original.clone();
        trailing.extend_from_slice(b"junk");
        fs::write(&file, &trailing).unwrap();
        assert!(cache.get(path, SRC).is_none());
        assert!(!file.exists(), "trailing-garbage entry must be discarded");

        // Valid entry still succeeds after restoring.
        fs::write(&file, &original).unwrap();
        assert!(cache.get(path, SRC).is_some());
    }

    #[test]
    fn corrupt_json_with_valid_checksum_is_discarded() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let cache = ParseCache::open(
            &CacheSettings::new(cache_root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        let path = Path::new("a.rs");
        cache.put(path, SRC, &parse("a.rs", SRC));
        let file = entries(&cache)
            .into_iter()
            .find(|p| p.extension().is_some_and(|e| e == "entry"))
            .expect("entry written");
        let key = cache.key(path, SRC).unwrap();
        // Valid header + valid whole-entry checksum over malformed JSON payload.
        let raw = encode_entry(&key, b"{not-valid-json");
        fs::write(&file, &raw).unwrap();

        assert!(cache.get(path, SRC).is_none());
        assert!(
            !file.exists(),
            "entry with unparsable payload must be discarded"
        );
        assert_eq!(cache.stats().corrupt_discarded, 1);
    }

    #[test]
    fn corrupt_entry_is_discarded_and_reparsed_end_to_end() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (_, sha) = commit_repo(
            repo_dir.path(),
            &[
                ("a.rs", b"pub fn alpha() { beta(); }\n"),
                ("b.rs", b"pub fn beta() {}\n"),
            ],
        );
        let indexer = IncrementalIndexer::new(repo_dir.path()).unwrap();
        let (plain, _) = indexer.run_tree_cached(&sha, None, None).unwrap();
        let (cold, _) = indexer
            .run_tree_cached(&sha, None, Some(cache_root.path()))
            .unwrap();
        assert_eq!(canonical_diff(&plain), canonical_diff(&cold));

        // Corrupt EVERY entry file on disk.
        let scope_dir = cache_root.path().join(SCOPE_DIR_NAME);
        let entry_files: Vec<PathBuf> = fs::read_dir(&scope_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "entry"))
            .collect();
        assert_eq!(entry_files.len(), 2);
        for file in &entry_files {
            fs::write(file, b"CORRUPT_DATA").unwrap();
        }

        // Re-indexing must discard corrupt entries, re-parse accurately, and heal the cache.
        let (recovered, _) = indexer
            .run_tree_cached(&sha, None, Some(cache_root.path()))
            .unwrap();
        assert_eq!(canonical_diff(&plain), canonical_diff(&recovered));

        // Verify healed entries are now valid cache hits.
        let settings = CacheSettings::new(cache_root.path().to_owned());
        let src = TreeSource::new(repo_dir.path(), &sha, Some(&settings)).unwrap();
        let cache = src.parse_cache().unwrap();
        assert!(cache
            .get(Path::new("a.rs"), b"pub fn alpha() { beta(); }\n")
            .is_some());
        assert!(cache
            .get(Path::new("b.rs"), b"pub fn beta() {}\n")
            .is_some());
        assert_eq!(cache.stats().hits, 2);
    }

    // ── Disabled-by-default & parity tests ────────────────────────────────────

    #[test]
    fn disabled_by_default_and_opt_in_env_parsing() {
        // Unset => off
        assert!(settings_from_lookup(|_| None).is_none());
        // Empty => off
        assert!(settings_from_lookup(|k| (k == ENV_VAR).then(|| OsString::from(""))).is_none());
        // Relative path => off
        assert!(
            settings_from_lookup(|k| (k == ENV_VAR).then(|| OsString::from("relative/cache")))
                .is_none()
        );
        // Explicit max bytes = 0 => off
        assert!(settings_from_lookup(|k| match k {
            ENV_VAR => Some(OsString::from("/tmp/gcx-cache-test")),
            MAX_BYTES_ENV_VAR => Some(OsString::from("0")),
            _ => None,
        })
        .is_none());
        // Explicit absolute path => enabled with default cap
        let default =
            settings_from_lookup(|k| (k == ENV_VAR).then(|| OsString::from("/tmp/gcx-cache-test")))
                .expect("opt-in path must enable cache");
        assert_eq!(default.root, PathBuf::from("/tmp/gcx-cache-test"));
        assert_eq!(default.max_bytes, DEFAULT_MAX_BYTES);
        // Explicit custom size cap
        let custom = settings_from_lookup(|k| match k {
            ENV_VAR => Some(OsString::from("/tmp/gcx-cache-test")),
            MAX_BYTES_ENV_VAR => Some(OsString::from("1048576")),
            _ => None,
        })
        .expect("custom cap must parse");
        assert_eq!(custom.max_bytes, 1_048_576);
        // Invalid cap falls back safely to bounded default
        let fallback = settings_from_lookup(|k| match k {
            ENV_VAR => Some(OsString::from("/tmp/gcx-cache-test")),
            MAX_BYTES_ENV_VAR => Some(OsString::from("not-a-number")),
            _ => None,
        })
        .expect("invalid cap must fall back to default");
        assert_eq!(fallback.max_bytes, DEFAULT_MAX_BYTES);
    }

    #[test]
    fn disabled_by_default_parity_matches_cached_cold_and_warm() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (_, sha) = commit_repo(
            repo_dir.path(),
            &[
                (".gitcortex/ignore", b"ignored.rs\n"),
                ("ignored.rs", b"pub fn hidden() {}\n"),
                (
                    "src/lib.rs",
                    b"use crate::other::Helper;\npub trait Runner { fn run(&self); }\npub struct App;\nimpl Runner for App { fn run(&self) { helper(); } }\npub fn helper() {}\npub fn helper() {}\n",
                ),
                (
                    "src/mod.py",
                    b"from pkg import Base\n@dec\nclass Child(Base):\n    def work(self, x: Helper) -> None:\n        helper()\n",
                ),
                (
                    "src/app.ts",
                    b"import { Foo } from './foo';\nexport class Service extends Base implements Api { handle(v: Foo): void { run(); } }\n",
                ),
                (
                    "src/view.tsx",
                    b"export function View() { return <div />; }\n",
                ),
                ("src/util.js", b"export function util() { return 1; }\n"),
                (
                    "src/main.go",
                    b"package main\nimport \"fmt\"\ntype Worker interface { Do() }\nfunc Run(w Worker) { fmt.Println() }\n",
                ),
                (
                    "src/Main.java",
                    b"import java.io.IOException;\n@Deprecated\npublic class Main extends Base implements Runnable { public void run() throws IOException { helper(); } }\n",
                ),
                (
                    "README.md",
                    b"# Overview\n\nSee `App` and `Service` for details.\n",
                ),
            ],
        );

        let indexer = IncrementalIndexer::new(repo_dir.path()).unwrap();
        let (default_run, default_sha) = indexer.run_tree(&sha, None).unwrap();
        let (off, off_sha) = indexer.run_tree_cached(&sha, None, None).unwrap();
        assert_eq!(default_sha, off_sha);
        assert_eq!(canonical_diff(&default_run), canonical_diff(&off));
        assert_eq!(
            fs::read_dir(cache_root.path()).unwrap().count(),
            0,
            "cache directory must remain untouched when disabled"
        );

        let (cold, cold_sha) = indexer
            .run_tree_cached(&sha, None, Some(cache_root.path()))
            .unwrap();
        assert_eq!(off_sha, cold_sha);
        assert_eq!(canonical_diff(&off), canonical_diff(&cold));
        assert_eq!(fs::read_dir(cache_root.path()).unwrap().count(), 1);

        let (warm, warm_sha) = indexer
            .run_tree_cached(&sha, None, Some(cache_root.path()))
            .unwrap();
        assert_eq!(off_sha, warm_sha);
        assert_eq!(canonical_diff(&off), canonical_diff(&warm));
    }

    // ── Bounded size & disposability tests ────────────────────────────────────

    #[test]
    fn bounded_size_cap_evicts_oldest_entries_and_stays_under_cap() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);

        // Measure one entry size first so we pick a tight cap (~4 entries).
        let probe_root = tempfile::tempdir().unwrap();
        let probe = ParseCache::open(
            &CacheSettings::new(probe_root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        let sample_src = b"pub fn sample_fn_000() -> usize { 42 }\n";
        probe.put(Path::new("s0.rs"), sample_src, &parse("s0.rs", sample_src));
        let one_entry_bytes = dir_bytes(&probe.scope_dir);
        assert!(one_entry_bytes > 0);
        let cap = one_entry_bytes * 4;

        let cache = ParseCache::open(
            &CacheSettings::with_max_bytes(cache_root.path().to_owned(), cap),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();

        let mut inserted = Vec::new();
        for i in 0..24u32 {
            let name = format!("f{i:02}.rs");
            let source = format!("pub fn sample_fn_{i:03}() -> usize {{ {i} }}\n");
            let bytes = source.into_bytes();
            cache.put(Path::new(&name), &bytes, &parse(&name, &bytes));
            let used = dir_bytes(&cache.scope_dir);
            assert!(
                used <= cap,
                "cache bytes ({used}) exceeded cap ({cap}) after insert {i}"
            );
            inserted.push((name, bytes));
        }

        let used = dir_bytes(&cache.scope_dir);
        assert!(
            used <= cap,
            "final cache bytes ({used}) exceeded cap ({cap})"
        );
        assert!(
            entries(&cache).len() < inserted.len(),
            "eviction must have removed older entries"
        );
        assert!(cache.stats().evictions > 0);
        let (last_name, last_bytes) = inserted.last().unwrap();
        assert!(
            cache.get(Path::new(last_name), last_bytes).is_some(),
            "most recently inserted entry must survive eviction"
        );
    }

    #[test]
    fn entry_exceeding_size_cap_is_skipped_without_evicting_existing() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);

        let small_src = b"pub fn s() {}\n";
        let big_src: Vec<u8> = (0..40)
            .map(|i| format!("pub fn big_function_number_{i}() -> usize {{ {i} }}\n"))
            .collect::<String>()
            .into_bytes();

        let probe_root = tempfile::tempdir().unwrap();
        let probe = ParseCache::open(
            &CacheSettings::new(probe_root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        probe.put(Path::new("s.rs"), small_src, &parse("s.rs", small_src));
        let small_bytes = dir_bytes(&probe.scope_dir);
        let cap = small_bytes + 512;

        let cache = ParseCache::open(
            &CacheSettings::with_max_bytes(cache_root.path().to_owned(), cap),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        cache.put(Path::new("s.rs"), small_src, &parse("s.rs", small_src));
        assert!(cache.get(Path::new("s.rs"), small_src).is_some());

        cache.put(Path::new("big.rs"), &big_src, &parse("big.rs", &big_src));
        assert!(
            cache.get(Path::new("big.rs"), &big_src).is_none(),
            "entry exceeding cap must not be cached"
        );
        assert!(
            cache.get(Path::new("s.rs"), small_src).is_some(),
            "existing valid entry must not be evicted for an oversized entry"
        );
        assert_eq!(cache.stats().skipped_oversized, 1);
        assert!(dir_bytes(&cache.scope_dir) <= cap);
    }

    #[test]
    fn lowering_size_cap_evicts_preexisting_entries() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);

        let large_cache = ParseCache::open(
            &CacheSettings::new(cache_root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        for i in 0..12u32 {
            let name = format!("f{i:02}.rs");
            let source = format!("pub fn fn_{i:02}() {{}}\n");
            large_cache.put(
                Path::new(&name),
                source.as_bytes(),
                &parse(&name, source.as_bytes()),
            );
        }
        let initial_bytes = dir_bytes(&large_cache.scope_dir);
        let smaller_cap = initial_bytes / 3;
        assert!(smaller_cap > 0);

        let small_cache = ParseCache::open(
            &CacheSettings::with_max_bytes(cache_root.path().to_owned(), smaller_cap),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        let trigger_src = b"pub fn trigger() {}\n";
        small_cache.put(
            Path::new("trigger.rs"),
            trigger_src,
            &parse("trigger.rs", trigger_src),
        );
        let after_bytes = dir_bytes(&small_cache.scope_dir);
        assert!(
            after_bytes <= smaller_cap,
            "lowering size cap must evict preexisting entries ({after_bytes} > {smaller_cap})"
        );
        assert!(small_cache
            .get(Path::new("trigger.rs"), trigger_src)
            .is_some());
    }

    #[test]
    fn deleting_cache_dir_is_always_safe() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (_, sha) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let indexer = IncrementalIndexer::new(repo_dir.path()).unwrap();

        let (plain, _) = indexer.run_tree_cached(&sha, None, None).unwrap();
        let (first, _) = indexer
            .run_tree_cached(&sha, None, Some(cache_root.path()))
            .unwrap();
        assert_eq!(canonical_diff(&plain), canonical_diff(&first));

        // Delete scope directory while cache is warm.
        let scope = cache_root.path().join(SCOPE_DIR_NAME);
        fs::remove_dir_all(&scope).unwrap();
        let (after_scope_delete, _) = indexer
            .run_tree_cached(&sha, None, Some(cache_root.path()))
            .unwrap();
        assert_eq!(canonical_diff(&plain), canonical_diff(&after_scope_delete));
        assert!(
            scope.is_dir(),
            "cache scope dir should be cleanly recreated"
        );

        // Delete entire cache root directory.
        let sub_root = cache_root.path().join("disposable");
        let (second, _) = indexer
            .run_tree_cached(&sha, None, Some(&sub_root))
            .unwrap();
        assert_eq!(canonical_diff(&plain), canonical_diff(&second));
        fs::remove_dir_all(&sub_root).unwrap();
        let (after_root_delete, _) = indexer
            .run_tree_cached(&sha, None, Some(&sub_root))
            .unwrap();
        assert_eq!(canonical_diff(&plain), canonical_diff(&after_root_delete));
    }

    #[test]
    fn stale_temp_file_does_not_block_writes_and_is_cleaned_up() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        let cache = ParseCache::open(
            &CacheSettings::new(cache_root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        create_private_dir(&cache.scope_dir).unwrap();
        let key = cache.key(Path::new("a.rs"), SRC).unwrap();
        // Plant an aged leftover temp file from a crashed writer.
        let stale_tmp = cache.entry_path(&key).with_extension("tmp");
        {
            let mut f = fs::File::create(&stale_tmp).unwrap();
            f.write_all(b"crashed-writer").unwrap();
            let old_time = SystemTime::now() - Duration::from_secs(3600);
            f.set_modified(old_time).unwrap();
        }

        cache.put(Path::new("a.rs"), SRC, &parse("a.rs", SRC));
        assert!(
            cache.get(Path::new("a.rs"), SRC).is_some(),
            "leftover temp file from crashed writer must not permanently block writes"
        );
        assert!(
            !stale_tmp.exists(),
            "stale temp file older than STALE_TMP_AGE must be swept"
        );
    }

    // ── Security, concurrency, and worktree isolation tests ───────────────────

    #[test]
    fn concurrent_writes_publish_only_complete_entries() {
        let root = tempfile::tempdir().unwrap();
        let repo_root = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_root.path(), &[("a.rs", SRC)]);
        let cache = ParseCache::open(
            &CacheSettings::new(root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| cache.put(Path::new("a.rs"), SRC, &parse("a.rs", SRC)));
            }
        });
        assert!(cache.get(Path::new("a.rs"), SRC).is_some());
        let files = entries(&cache);
        assert_eq!(files.len(), 1);
        assert!(files[0].extension().is_some_and(|e| e == "entry"));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_scope() {
        let root = tempfile::tempdir().unwrap();
        let repo_root = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_root.path(), &[("a.rs", SRC)]);
        std::os::unix::fs::symlink(repo_root.path(), root.path().join(SCOPE_DIR_NAME)).unwrap();
        assert!(ParseCache::open(
            &CacheSettings::new(root.path().to_owned()),
            &repo,
            CacheConfig::default()
        )
        .is_none());
    }

    #[test]
    fn independent_clones_do_not_share_entries() {
        let cache_root = tempfile::tempdir().unwrap();
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (repo_a, _) = commit_repo(a.path(), &[("a.rs", SRC)]);
        let (repo_b, _) = commit_repo(b.path(), &[("a.rs", SRC)]);
        let settings = CacheSettings::new(cache_root.path().to_owned());
        let cache_a = ParseCache::open(&settings, &repo_a, CacheConfig::default()).unwrap();
        let cache_b = ParseCache::open(&settings, &repo_b, CacheConfig::default()).unwrap();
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
        let settings = CacheSettings::new(cache_root.path().to_owned());
        let main_cache = ParseCache::open(&settings, &repo, CacheConfig::default()).unwrap();
        let linked_cache = ParseCache::open(&settings, &linked, CacheConfig::default()).unwrap();
        assert_eq!(main_cache.scope_dir, linked_cache.scope_dir);
        let parsed = parse("a.rs", SRC);
        main_cache.put(Path::new("a.rs"), SRC, &parsed);
        let reused = linked_cache.get(Path::new("a.rs"), SRC).unwrap();
        assert_eq!(json(&reused), json(&parsed));
    }

    #[test]
    fn lru_hit_refreshes_mtime_and_survives_eviction() {
        let cache_root = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);

        let src_a = b"pub fn entry_alpha() -> usize { 1 }\n";
        let src_b = b"pub fn entry_bravo() -> usize { 2 }\n";
        let src_c = b"pub fn entry_charl() -> usize { 3 }\n";

        let probe_root = tempfile::tempdir().unwrap();
        let probe = ParseCache::open(
            &CacheSettings::new(probe_root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        probe.put(Path::new("a.rs"), src_a, &parse("a.rs", src_a));
        let one_len = dir_bytes(&probe.scope_dir);
        // Cap fits 2 entries, not 3.
        let cap = one_len * 2 + 128;

        let cache = ParseCache::open(
            &CacheSettings::with_max_bytes(cache_root.path().to_owned(), cap),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        cache.put(Path::new("a.rs"), src_a, &parse("a.rs", src_a));
        cache.put(Path::new("b.rs"), src_b, &parse("b.rs", src_b));

        // Age A to 120s ago and B to 60s ago so A is older than B.
        let path_a = cache.entry_path(&cache.key(Path::new("a.rs"), src_a).unwrap());
        let path_b = cache.entry_path(&cache.key(Path::new("b.rs"), src_b).unwrap());
        let now = SystemTime::now();
        fs::OpenOptions::new()
            .write(true)
            .open(&path_a)
            .unwrap()
            .set_modified(now - Duration::from_secs(120))
            .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path_b)
            .unwrap()
            .set_modified(now - Duration::from_secs(60))
            .unwrap();

        // Reading A refreshes its mtime (LRU touch), making B the oldest entry.
        let mtime_a_before = fs::symlink_metadata(&path_a).unwrap().modified().unwrap();
        assert!(cache.get(Path::new("a.rs"), src_a).is_some());
        let mtime_a_after = fs::symlink_metadata(&path_a).unwrap().modified().unwrap();
        assert!(
            mtime_a_after > mtime_a_before,
            "cache hit on aged entry must refresh mtime for LRU"
        );

        // Inserting C triggers eviction: B should be evicted while A and C survive.
        cache.put(Path::new("c.rs"), src_c, &parse("c.rs", src_c));
        assert!(dir_bytes(&cache.scope_dir) <= cap);
        assert!(
            cache.get(Path::new("a.rs"), src_a).is_some(),
            "recently accessed entry must survive LRU eviction"
        );
        assert!(
            cache.get(Path::new("b.rs"), src_b).is_none(),
            "older untouched entry should be evicted first"
        );
        assert!(cache.get(Path::new("c.rs"), src_c).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_entry_and_world_writable_root() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let repo_root = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_root.path(), &[("a.rs", SRC)]);

        // Symlinked entry inside scope_dir must be ignored (never followed).
        let cache = ParseCache::open(
            &CacheSettings::new(root.path().to_owned()),
            &repo,
            CacheConfig::default(),
        )
        .unwrap();
        create_private_dir(&cache.scope_dir).unwrap();
        let target = cache.entry_path(&cache.key(Path::new("a.rs"), SRC).unwrap());
        let outside = repo_root.path().join("secret.txt");
        fs::write(&outside, b"do-not-read").unwrap();
        std::os::unix::fs::symlink(&outside, &target).unwrap();
        assert!(cache.get(Path::new("a.rs"), SRC).is_none());
        assert_eq!(fs::read(&outside).unwrap(), b"do-not-read");

        // World-writable root must disable caching.
        let unsafe_root = tempfile::tempdir().unwrap();
        fs::set_permissions(unsafe_root.path(), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(ParseCache::open(
            &CacheSettings::new(unsafe_root.path().to_owned()),
            &repo,
            CacheConfig::default()
        )
        .is_none());
    }

    #[test]
    fn relative_cache_root_is_disabled() {
        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);
        assert!(ParseCache::open(
            &CacheSettings::new(PathBuf::from("relative/cache")),
            &repo,
            CacheConfig::default()
        )
        .is_none());
    }

    // ── Build-derived versioning & directory ownership/ancestor checks ────────

    fn test_sha256(data: &[u8]) -> [u8; 32] {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        let bit_len = (data.len() as u64).wrapping_mul(8);
        let mut msg = data.to_vec();
        msg.push(0x80);
        while msg.len() % 64 != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in msg.chunks_exact(64) {
            let mut w = [0u32; 64];
            for i in 0..16 {
                w[i] = u32::from_be_bytes([
                    chunk[4 * i],
                    chunk[4 * i + 1],
                    chunk[4 * i + 2],
                    chunk[4 * i + 3],
                ]);
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16]
                    .wrapping_add(s0)
                    .wrapping_add(w[i - 7])
                    .wrapping_add(s1);
            }
            let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
            for i in 0..64 {
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let ch = (e & f) ^ ((!e) & g);
                let temp1 = hh
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(K[i])
                    .wrapping_add(w[i]);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let maj = (a & b) ^ (a & c) ^ (b & c);
                let temp2 = s0.wrapping_add(maj);
                hh = g;
                g = f;
                f = e;
                e = d.wrapping_add(temp1);
                d = c;
                c = b;
                b = a;
                a = temp1.wrapping_add(temp2);
            }
            for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
                *slot = slot.wrapping_add(delta);
            }
        }
        let mut out = [0u8; 32];
        for (i, word) in h.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn test_hex(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        out
    }

    fn collect_dir_files(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                collect_dir_files(base, &path, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((rel, path));
            }
        }
    }

    #[test]
    fn extractor_version_derives_from_parser_and_stabilize_sources() {
        assert_eq!(
            test_hex(&test_sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        collect_dir_files(crate_dir, &crate_dir.join("src/parser"), &mut files);
        for rel in [
            "src/indexer.rs",
            "src/parse_cache.rs",
            "src/tree_source.rs",
            "src/differ.rs",
            "src/lib.rs",
        ] {
            files.push((rel.to_owned(), crate_dir.join(rel)));
        }
        let workspace_crates = crate_dir.parent().unwrap();
        let mut core_files = Vec::new();
        collect_dir_files(
            workspace_crates,
            &workspace_crates.join("gitcortex-core/src"),
            &mut core_files,
        );
        files.extend(
            core_files
                .into_iter()
                .map(|(rel, path)| (format!("../{rel}"), path)),
        );
        files.sort_by(|a, b| a.0.cmp(&b.0));

        let mut payload = Vec::new();
        payload.extend_from_slice(b"gitcortex-indexer-extractor-v1\0");
        payload.extend_from_slice(&(files.len() as u64).to_le_bytes());
        for (rel, path) in &files {
            let content = fs::read(path).unwrap();
            payload.extend_from_slice(&(rel.len() as u64).to_le_bytes());
            payload.extend_from_slice(rel.as_bytes());
            payload.extend_from_slice(&(content.len() as u64).to_le_bytes());
            payload.extend_from_slice(&content);
        }
        let expected_digest = test_hex(&test_sha256(&payload));
        let expected_version = format!("parse-cache-v2-{expected_digest}");

        assert_ne!(
            EXTRACTOR_VERSION, "parse-cache-v2",
            "EXTRACTOR_VERSION must not be a hand-bumped constant"
        );
        assert_eq!(
            EXTRACTOR_VERSION, expected_version,
            "EXTRACTOR_VERSION must be derived from sorted src/parser/** and src/indexer.rs paths + contents"
        );
    }

    fn read_cargo_lock_versions() -> std::collections::BTreeMap<String, String> {
        let lock_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .map(|dir| dir.join("Cargo.lock"))
            .find(|candidate| candidate.is_file())
            .expect("Cargo.lock must exist");
        let lock_text = fs::read_to_string(&lock_path).unwrap();

        let mut locked = std::collections::BTreeMap::new();
        let mut current_name: Option<String> = None;
        for raw_line in lock_text.lines() {
            let line = raw_line.trim();
            if line == "[[package]]" {
                current_name = None;
            } else if let Some(rest) = line.strip_prefix("name = \"") {
                if let Some(name) = rest.strip_suffix('"') {
                    current_name = Some(name.to_owned());
                }
            } else if let Some(rest) = line.strip_prefix("version = \"") {
                if let (Some(name), Some(ver)) = (&current_name, rest.strip_suffix('"')) {
                    locked.entry(name.clone()).or_insert_with(|| ver.to_owned());
                }
            }
        }
        locked
    }

    #[test]
    fn markdown_parser_version_derives_from_cargo_lock() {
        let locked = read_cargo_lock_versions();
        let pulldown_ver = locked
            .get("pulldown-cmark")
            .expect("pulldown-cmark in Cargo.lock");
        assert_eq!(
            MARKDOWN_PARSER_VERSION,
            format!("pulldown-cmark-{pulldown_ver}"),
            "MARKDOWN_PARSER_VERSION must match exact Cargo.lock version"
        );
    }

    #[test]
    fn tree_sitter_grammar_versions_derive_from_cargo_lock() {
        let locked = read_cargo_lock_versions();
        let required = [
            "pulldown-cmark",
            "tree-sitter",
            "tree-sitter-rust",
            "tree-sitter-python",
            "tree-sitter-typescript",
            "tree-sitter-javascript",
            "tree-sitter-go",
            "tree-sitter-java",
        ];
        let runtime_version = default_grammar_runtime_version();
        for crate_name in required {
            let ver = locked
                .get(crate_name)
                .unwrap_or_else(|| panic!("{crate_name} missing from Cargo.lock"));
            let needle = format!("{crate_name}={ver}");
            assert!(
                runtime_version.contains(&needle),
                "default_grammar_runtime_version ({runtime_version}) must include `{needle}` from Cargo.lock"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn trusted_dir_enforces_owner_uid() {
        use std::os::unix::fs::MetadataExt;

        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);

        let probe_dir = tempfile::tempdir().unwrap();
        let probe_file = probe_dir.path().join("owner-probe");
        fs::write(&probe_file, b"ok").unwrap();
        let my_uid = fs::symlink_metadata(&probe_file).unwrap().uid();

        // Directory owned by a different user (even with safe 0755 mode bits).
        let foreign = Path::new("/usr");
        if let Ok(meta) = fs::symlink_metadata(foreign) {
            if meta.is_dir() && meta.uid() != my_uid {
                assert!(
                    !trusted_dir(foreign, false),
                    "directory owned by uid {} (not current uid {my_uid}) must be rejected",
                    meta.uid()
                );
                assert!(
                    ParseCache::open(
                        &CacheSettings::new(foreign.to_path_buf()),
                        &repo,
                        CacheConfig::default(),
                    )
                    .is_none(),
                    "ParseCache::open must reject cache root owned by another uid"
                );
                let foreign_child = foreign.join("gcx-nonexistent-parse-cache-test");
                assert!(
                    !trusted_dir(&foreign_child, false),
                    "nonexistent cache root under foreign-owned ancestor must be rejected"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn trusted_dir_rejects_world_writable_ancestors() {
        use std::os::unix::fs::PermissionsExt;

        let repo_dir = tempfile::tempdir().unwrap();
        let (repo, _) = commit_repo(repo_dir.path(), &[("a.rs", SRC)]);

        // Private (0700) cache root inside a world-writable (0777) ancestor.
        let outer = tempfile::tempdir().unwrap();
        let inner = outer.path().join("private-cache");
        fs::create_dir(&inner).unwrap();
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(outer.path(), fs::Permissions::from_mode(0o777)).unwrap();

        let inner_trusted = trusted_dir(&inner, false);
        let open_inner = ParseCache::open(
            &CacheSettings::new(inner.clone()),
            &repo,
            CacheConfig::default(),
        );
        let missing = outer.path().join("uncreated-cache");
        let missing_trusted = trusted_dir(&missing, false);
        let open_missing =
            ParseCache::open(&CacheSettings::new(missing), &repo, CacheConfig::default());

        // Restore permissions before assertions so tempdir cleanup always succeeds.
        fs::set_permissions(outer.path(), fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            !inner_trusted,
            "0700 cache root under world-writable ancestor must be rejected"
        );
        assert!(
            open_inner.is_none(),
            "ParseCache::open must reject 0700 cache root under world-writable ancestor"
        );
        assert!(
            !missing_trusted,
            "nonexistent cache root under world-writable ancestor must be rejected"
        );
        assert!(
            open_missing.is_none(),
            "ParseCache::open must reject nonexistent cache root under world-writable ancestor"
        );
    }

    #[allow(dead_code)]
    mod build_script {
        include!("../build.rs");
    }

    #[test]
    fn build_script_sha256_matches_standard_vectors_and_streaming() {
        let vectors = [
            (
                b"".as_slice(),
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                b"abc".as_slice(),
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq".as_slice(),
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
        ];
        for (input, expected) in vectors {
            let mut single = build_script::Sha256::new();
            single.update(input);
            assert_eq!(build_script::to_hex(&single.finalize()), expected);

            // Feed 1 byte at a time to exercise block-boundary buffering.
            let mut streamed = build_script::Sha256::new();
            for chunk in input.chunks(1) {
                streamed.update(chunk);
            }
            assert_eq!(build_script::to_hex(&streamed.finalize()), expected);
        }

        // Cross-check 55, 56, 63, 64, 65 byte padding boundaries against test_sha256.
        for len in [55usize, 56, 63, 64, 65, 128] {
            let data: Vec<u8> = (0..len).map(|i| (i * 31) as u8).collect();
            let mut streamed = build_script::Sha256::new();
            streamed.update(&data[..len / 3]);
            streamed.update(&data[len / 3..]);
            assert_eq!(streamed.finalize(), test_sha256(&data));
        }
    }

    #[test]
    fn build_script_extractor_digest_changes_on_parser_stabilize_or_path_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let parser_dir = tmp.path().join("src/parser");
        let queries_dir = parser_dir.join("queries");
        fs::create_dir_all(&queries_dir).unwrap();
        fs::write(parser_dir.join("rust.rs"), b"fn parse_rust() {}\n").unwrap();
        fs::write(queries_dir.join("rust.scm"), b"(function_item) @fn\n").unwrap();
        fs::write(
            tmp.path().join("src/indexer.rs"),
            b"fn stabilize_parse_result() {}\n",
        )
        .unwrap();

        let (base_digest, rerun_paths) = build_script::compute_extractor_digest(tmp.path());
        for expected in [
            "src/parser",
            "src/parser/queries",
            "src/indexer.rs",
            "src/parser/queries/rust.scm",
            "src/parser/rust.rs",
        ] {
            assert!(
                rerun_paths.iter().any(|p| p == expected),
                "rerun_paths {rerun_paths:?} must contain `{expected}`"
            );
        }

        // 1. Editing a parser source file changes the digest.
        fs::write(
            parser_dir.join("rust.rs"),
            b"fn parse_rust() { /* v2 */ }\n",
        )
        .unwrap();
        let (after_parser_edit, _) = build_script::compute_extractor_digest(tmp.path());
        assert_ne!(base_digest, after_parser_edit);
        fs::write(parser_dir.join("rust.rs"), b"fn parse_rust() {}\n").unwrap();

        // 2. Editing a tree-sitter query file changes the digest.
        fs::write(queries_dir.join("rust.scm"), b"(struct_item) @ty\n").unwrap();
        let (after_query_edit, _) = build_script::compute_extractor_digest(tmp.path());
        assert_ne!(base_digest, after_query_edit);
        fs::write(queries_dir.join("rust.scm"), b"(function_item) @fn\n").unwrap();

        // 3. Editing stabilize_parse_result in src/indexer.rs changes the digest.
        fs::write(
            tmp.path().join("src/indexer.rs"),
            b"fn stabilize_parse_result() { /* changed */ }\n",
        )
        .unwrap();
        let (after_stabilize_edit, _) = build_script::compute_extractor_digest(tmp.path());
        assert_ne!(base_digest, after_stabilize_edit);
        fs::write(
            tmp.path().join("src/indexer.rs"),
            b"fn stabilize_parse_result() {}\n",
        )
        .unwrap();

        // 4. Adding a new parser file changes the digest.
        fs::write(parser_dir.join("extra.rs"), b"fn parse_extra() {}\n").unwrap();
        let (after_add, _) = build_script::compute_extractor_digest(tmp.path());
        assert_ne!(base_digest, after_add);
        fs::remove_file(parser_dir.join("extra.rs")).unwrap();

        // 5. Renaming a parser file (identical contents) changes the digest.
        fs::rename(parser_dir.join("rust.rs"), parser_dir.join("rust_alt.rs")).unwrap();
        let (after_rename, _) = build_script::compute_extractor_digest(tmp.path());
        assert_ne!(base_digest, after_rename);
    }

    #[test]
    fn build_script_extractor_digest_covers_core_types_and_indexer_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let crate_dir = tmp.path().join("gitcortex-indexer");
        let core_src = tmp.path().join("gitcortex-core/src");
        fs::create_dir_all(crate_dir.join("src/parser")).unwrap();
        fs::create_dir_all(&core_src).unwrap();
        fs::write(crate_dir.join("src/parser/rust.rs"), b"fn parse() {}\n").unwrap();
        fs::write(crate_dir.join("src/indexer.rs"), b"fn stabilize() {}\n").unwrap();
        fs::write(crate_dir.join("src/tree_source.rs"), b"fn tree() {}\n").unwrap();
        fs::write(core_src.join("graph.rs"), b"fn stable_id() {}\n").unwrap();

        let (base, rerun_paths) = build_script::compute_extractor_digest(&crate_dir);
        for expected in ["../gitcortex-core/src/graph.rs", "src/tree_source.rs"] {
            assert!(
                rerun_paths.iter().any(|p| p == expected),
                "rerun_paths {rerun_paths:?} must contain `{expected}`"
            );
        }

        fs::write(core_src.join("graph.rs"), b"fn stable_id() { /* v2 */ }\n").unwrap();
        let (after_core_edit, _) = build_script::compute_extractor_digest(&crate_dir);
        assert_ne!(
            base, after_core_edit,
            "core id/schema edits must invalidate"
        );
        fs::write(core_src.join("graph.rs"), b"fn stable_id() {}\n").unwrap();

        fs::write(
            crate_dir.join("src/tree_source.rs"),
            b"fn tree() { /* v2 */ }\n",
        )
        .unwrap();
        let (after_tree_edit, _) = build_script::compute_extractor_digest(&crate_dir);
        assert_ne!(base, after_tree_edit);
    }

    #[test]
    fn build_script_rejects_registry_like_layouts() {
        let tmp = tempfile::tempdir().unwrap();
        let crates_dir = tmp.path().join("crates");
        let crate_dir = crates_dir.join("gitcortex-indexer");
        fs::create_dir_all(crate_dir.join("src/parser")).unwrap();
        fs::create_dir_all(crates_dir.join("gitcortex-core/src")).unwrap();
        fs::write(crate_dir.join("src/indexer.rs"), b"fn stabilize() {}\n").unwrap();
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock"),
            tmp.path().join("Cargo.lock"),
        )
        .unwrap();
        assert!(build_script::resolve_workspace_build_info(&crate_dir).is_some());

        let versioned = crates_dir.join("gitcortex-indexer-0.8.0");
        fs::rename(&crate_dir, &versioned).unwrap();
        assert!(
            build_script::resolve_workspace_build_info(&versioned).is_none(),
            "versioned registry directory must disable the cache"
        );
        fs::rename(&versioned, &crate_dir).unwrap();

        let vendor_dir = tmp.path().join("vendor");
        fs::rename(&crates_dir, &vendor_dir).unwrap();
        assert!(
            build_script::resolve_workspace_build_info(&vendor_dir.join("gitcortex-indexer"))
                .is_none(),
            "vendored directory must disable the cache"
        );
    }

    #[test]
    fn build_script_parses_cargo_lock_including_multi_version_disambiguation() {
        let synthetic_lock = r#"
version = 4

[[package]]
name = "pulldown-cmark"
version = "0.12.2"

[[package]]
name = "pulldown-cmark"
version = "0.13.9"

[[package]]
name = "tree-sitter"
version = "0.26.99"

[[package]]
name = "tree-sitter-rust"
version = "0.24.9"

[[package]]
name = "tree-sitter-python"
version = "0.25.1"

[[package]]
name = "tree-sitter-typescript"
version = "0.23.4"

[[package]]
name = "tree-sitter-javascript"
version = "0.25.2"

[[package]]
name = "tree-sitter-go"
version = "0.25.3"

[[package]]
name = "tree-sitter-java"
version = "0.23.6"

[[package]]
name = "gitcortex-indexer"
version = "0.8.0"
dependencies = [
 "pulldown-cmark 0.13.9",
 "tree-sitter",
 "tree-sitter-go",
 "tree-sitter-java",
 "tree-sitter-javascript",
 "tree-sitter-python",
 "tree-sitter-rust",
 "tree-sitter-typescript",
]
"#;
        let parsed = build_script::parse_cargo_lock_versions(synthetic_lock);
        assert_eq!(
            parsed.get("pulldown-cmark").map(String::as_str),
            Some("0.13.9")
        );
        assert_eq!(
            parsed.get("tree-sitter").map(String::as_str),
            Some("0.26.99")
        );
        assert_eq!(
            parsed.get("tree-sitter-rust").map(String::as_str),
            Some("0.24.9")
        );
        assert_eq!(
            parsed.get("tree-sitter-python").map(String::as_str),
            Some("0.25.1")
        );
        assert_eq!(
            parsed.get("tree-sitter-typescript").map(String::as_str),
            Some("0.23.4")
        );
        assert_eq!(
            parsed.get("tree-sitter-javascript").map(String::as_str),
            Some("0.25.2")
        );
        assert_eq!(
            parsed.get("tree-sitter-go").map(String::as_str),
            Some("0.25.3")
        );
        assert_eq!(
            parsed.get("tree-sitter-java").map(String::as_str),
            Some("0.23.6")
        );
    }

    #[test]
    fn ts_grammar_fingerprint_changes_when_locked_crate_version_changes() {
        let fp_a = ts_grammar_fingerprint(
            "rust",
            "0.24.2",
            tree_sitter_rust::LANGUAGE.into(),
            tree_sitter_rust::NODE_TYPES,
        );
        let fp_b = ts_grammar_fingerprint(
            "rust",
            "0.24.3",
            tree_sitter_rust::LANGUAGE.into(),
            tree_sitter_rust::NODE_TYPES,
        );
        assert_ne!(
            fp_a, fp_b,
            "tree-sitter grammar fingerprint must change when crate version changes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn trusted_dir_for_uid_rejects_mismatched_uid_group_writable_and_symlinked_unsafe_ancestors() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let my_uid = fs::symlink_metadata(dir.path()).unwrap().uid();

        // Current effective uid matches a file we just created.
        assert_eq!(current_euid(), Some(my_uid));

        // Same owner passes, mismatched expected uid fails deterministically (even as root).
        assert!(trusted_dir_for_uid(dir.path(), my_uid, false));
        assert!(trusted_dir_for_uid(dir.path(), my_uid, true));
        let other_uid = my_uid.wrapping_add(1);
        assert!(!trusted_dir_for_uid(dir.path(), other_uid, false));
        assert!(!trusted_dir_for_uid(dir.path(), other_uid, true));
        assert!(!trusted_dir_for_uid(
            &dir.path().join("not-created"),
            other_uid,
            false
        ));

        // Scope directory (private=true) rejects 0755 while root (private=false) allows 0755.
        let shared_read = dir.path().join("shared-read");
        fs::create_dir(&shared_read).unwrap();
        fs::set_permissions(&shared_read, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(trusted_dir_for_uid(&shared_read, my_uid, false));
        assert!(!trusted_dir_for_uid(&shared_read, my_uid, true));

        // Group-writable ancestor (0770) rejects private child.
        let gw_parent = tempfile::tempdir().unwrap();
        let gw_child = gw_parent.path().join("cache");
        fs::create_dir(&gw_child).unwrap();
        fs::set_permissions(&gw_child, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(gw_parent.path(), fs::Permissions::from_mode(0o770)).unwrap();
        let gw_result = trusted_dir_for_uid(&gw_child, my_uid, false);
        fs::set_permissions(gw_parent.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            !gw_result,
            "group-writable ancestor must be rejected by trusted_dir"
        );

        // Symlinked ancestor redirecting through a world-writable target is rejected.
        let safe_holder = tempfile::tempdir().unwrap();
        let unsafe_target = tempfile::tempdir().unwrap();
        let nested_cache = unsafe_target.path().join("cache");
        fs::create_dir(&nested_cache).unwrap();
        fs::set_permissions(&nested_cache, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(unsafe_target.path(), fs::Permissions::from_mode(0o777)).unwrap();
        let link = safe_holder.path().join("redirect");
        std::os::unix::fs::symlink(unsafe_target.path(), &link).unwrap();
        let redirect_result = trusted_dir_for_uid(&link.join("cache"), my_uid, false);
        fs::set_permissions(unsafe_target.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            !redirect_result,
            "symlinked ancestor redirecting through a world-writable directory must be rejected"
        );

        // Parent traversal and relative paths are rejected.
        assert!(!trusted_dir_for_uid(
            &dir.path().join("sub/.."),
            my_uid,
            false
        ));
        assert!(!trusted_dir_for_uid(
            Path::new("relative/path"),
            my_uid,
            false
        ));
    }
}
