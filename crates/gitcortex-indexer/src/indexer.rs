use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
};

use gitcortex_core::{
    error::{GitCortexError, Result},
    graph::{Edge, GraphDiff, Node, NodeId, NodeMetadata, Span, UnindexedFile},
    resolution::{
        candidate_count_is_resolvable, go_package_target, may_extend_receiver_type,
        qualified_call_target_matches, qualifier_match_is_proven, rust_receiver_target,
        split_call_target, split_rust_receiver_target, target_kind_is_valid,
    },
    schema::{EdgeConfidence, EdgeKind, NodeKind, Visibility},
};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use rayon::prelude::*;

use crate::{
    differ::{Differ, FileChange},
    go_modules::{is_go_module_file, GoModules},
    parser::{parser_for_path, ParseResult},
    rust_crates::RustCrates,
    tree_source::{DiskSource, Source, SourceProvider, TreeSource},
};

type FileIndexResult = Result<(
    GraphDiff,
    Vec<(NodeId, String, u32)>, // deferred_calls
    Vec<(NodeId, String)>,      // deferred_uses
    Vec<(NodeId, String)>,      // deferred_implements
    Vec<(NodeId, String)>,      // deferred_imports
    Vec<(NodeId, String)>,      // deferred_inherits
    Vec<(NodeId, String)>,      // deferred_throws
    Vec<(NodeId, String)>,      // deferred_annotated
    Vec<(NodeId, String)>,      // deferred_doc_refs
)>;

pub(crate) const MAX_SOURCE_BYTES: usize = MAX_PARSE_BYTES;

pub(crate) const SUPPORTED_EXTENSIONS: &[&str] = &[
    "rs", "py", "ts", "tsx", "js", "jsx", "mjs", "cjs", "go", "java", "md", "markdown",
];

pub fn is_markdown(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("md" | "markdown")
    )
}

// ── IncrementalIndexer ────────────────────────────────────────────────────────

/// Orchestrates the differ and parser to produce a `GraphDiff` from
/// `last_sha..HEAD`. Stateless — callers own the repo root and last SHA.
pub struct IncrementalIndexer {
    pub(crate) repo_root: PathBuf,
    ignorer: Gitignore,
    retries: Vec<PathBuf>,
}

/// More unindexed files than this are left to the next full index, so that a
/// large partial clone does not look for every missing object on each commit.
const MAX_RETRIES: usize = 1_000;

impl IncrementalIndexer {
    /// Build an indexer rooted at `repo_root`.
    ///
    /// Reads `.gitcortex/ignore` (if present) for exclusion patterns.
    pub fn new(repo_root: &Path) -> Result<Self> {
        let ignorer = build_ignorer(repo_root);
        Ok(Self {
            repo_root: repo_root.to_owned(),
            ignorer,
            retries: Vec::new(),
        })
    }

    /// Also index `paths`, which an earlier run could not read, when a run
    /// starts from a commit. A full run covers them anyway.
    pub fn with_retries(self, paths: Vec<PathBuf>) -> Self {
        let retries = if paths.len() > MAX_RETRIES {
            Vec::new()
        } else {
            paths
        };
        Self { retries, ..self }
    }

    fn retries_missing_from(&self, changes: &[FileChange]) -> Vec<FileChange> {
        let reported: HashSet<&Path> = changes.iter().map(FileChange::path).collect();
        self.retries
            .iter()
            .filter(|path| !reported.contains(path.as_path()) && has_parser(path))
            .cloned()
            .map(FileChange::Modified)
            .collect()
    }

    /// Go module files to try again after `from`. Every Go file depends on them.
    fn retried_modules(&self, from: Option<&str>) -> Vec<PathBuf> {
        self.retries
            .iter()
            .filter(|path| from.is_some() && is_go_module_file(path))
            .cloned()
            .collect()
    }

    /// Run an incremental index from `from_sha` (exclusive) to HEAD.
    ///
    /// Returns:
    /// - `GraphDiff` — changes to apply to the store
    /// - `String`    — the HEAD SHA to persist as `last_indexed_sha`
    ///
    /// When `from_sha` is `None` the entire HEAD tree is indexed (first run).
    pub fn run(&self, from_sha: Option<&str>) -> Result<(GraphDiff, String)> {
        let differ = Differ::open(&self.repo_root)?;
        let head_sha = differ.head_sha()?;

        if from_sha == Some(head_sha.as_str()) && self.retries.is_empty() {
            return Ok((GraphDiff::default(), head_sha));
        }

        let extensions = self.supported_extensions();
        let mut changes = differ.changed_files(from_sha, &extensions)?;
        // Exclusions can change without any source blob changing, so a rule
        // change re-evaluates every path, as `TreeSource::changes` does.
        if differ.ignore_rules_changed(from_sha)? {
            let reported: HashSet<PathBuf> = changes.iter().map(|c| c.path().to_owned()).collect();
            let all = differ.changed_files(None, &extensions)?;
            changes.extend(all.into_iter().filter(|c| !reported.contains(c.path())));
        }
        let modules = self.retried_modules(from_sha);
        if !modules.is_empty() || differ.go_modules_changed(from_sha)? {
            let reported: HashSet<PathBuf> = changes.iter().map(|c| c.path().to_owned()).collect();
            let all = differ.changed_files(None, &["go"])?;
            changes.extend(all.into_iter().filter(|c| !reported.contains(c.path())));
        }
        if differ.rust_crates_changed(from_sha)? {
            let reported: HashSet<PathBuf> = changes.iter().map(|c| c.path().to_owned()).collect();
            let all = differ.changed_files(None, &["rs"])?;
            changes.extend(all.into_iter().filter(|c| !reported.contains(c.path())));
        }
        if from_sha.is_some() {
            changes.extend(self.retries_missing_from(&changes));
        }
        // Excluded files are never read; their nodes are only removed.
        let (excluded, changes): (Vec<_>, Vec<_>) = changes
            .into_iter()
            .partition(|change| self.should_ignore(change.path()));
        if changes.is_empty() && excluded.is_empty() && modules.is_empty() {
            return Ok((GraphDiff::default(), head_sha));
        }
        let (mut diff, head_sha) =
            self.run_source(changes, head_sha, from_sha, &DiskSource::new(self))?;
        diff.removed_files
            .extend(excluded.into_iter().map(|change| change.path().to_owned()));
        diff.removed_files.extend(modules);
        Ok((diff, head_sha))
    }

    /// Index HEAD's committed blobs using the checkout's GitCortex ignore rules.
    pub fn run_committed(&self, from_sha: Option<&str>) -> Result<(GraphDiff, String)> {
        let source = TreeSource::with_checkout_rules(&self.repo_root, &self.ignorer)?;
        if from_sha == Some(source.sha.as_str()) && self.retries.is_empty() {
            return Ok((GraphDiff::default(), source.sha));
        }
        self.run_tree_source(&source, from_sha)
    }

    /// Index a commit's blobs without reading the checkout or HEAD.
    pub fn run_tree(&self, rev: &str, from_sha: Option<&str>) -> Result<(GraphDiff, String)> {
        let settings = crate::parse_cache::settings_from_env();
        self.run_tree_with_cache(rev, from_sha, settings.as_ref())
    }

    #[cfg(test)]
    pub(crate) fn run_tree_cached(
        &self,
        rev: &str,
        from_sha: Option<&str>,
        cache_root: Option<&Path>,
    ) -> Result<(GraphDiff, String)> {
        let settings =
            cache_root.map(|root| crate::parse_cache::CacheSettings::new(root.to_owned()));
        self.run_tree_with_cache(rev, from_sha, settings.as_ref())
    }

    pub(crate) fn run_tree_with_cache(
        &self,
        rev: &str,
        from_sha: Option<&str>,
        cache: Option<&crate::parse_cache::CacheSettings>,
    ) -> Result<(GraphDiff, String)> {
        let source = TreeSource::new(&self.repo_root, rev, cache)?;
        self.run_tree_source(&source, from_sha)
    }

    fn run_tree_source(
        &self,
        source: &TreeSource,
        from: Option<&str>,
    ) -> Result<(GraphDiff, String)> {
        let changes = self.tree_changes(source, from)?;
        let (mut diff, sha) = self.run_source(changes, source.sha.clone(), from, source)?;
        diff.removed_files.extend(self.retried_modules(from));
        Ok((diff, sha))
    }

    fn tree_changes(&self, source: &TreeSource, from: Option<&str>) -> Result<Vec<FileChange>> {
        let mut changes = source.changes(from, &self.supported_extensions())?;
        if !self.retried_modules(from).is_empty() {
            let reported: HashSet<PathBuf> = changes.iter().map(|c| c.path().to_owned()).collect();
            let all = source.changes(None, &["go"])?;
            changes.extend(all.into_iter().filter(|c| !reported.contains(c.path())));
        }
        if from.is_some() {
            let retries = self.retries_missing_from(&changes);
            changes.extend(retries.into_iter().map(|change| match change {
                FileChange::Modified(path) if source.excluded(&path) => FileChange::Deleted(path),
                change => change,
            }));
        }
        Ok(changes)
    }

    /// Full [`Self::run_tree`] without the reserved directories that
    /// [`Self::includes_path`] excludes, matching what a disk reconcile keeps.
    pub fn run_tree_unreserved(&self, rev: &str) -> Result<(GraphDiff, String)> {
        let source = TreeSource::new(&self.repo_root, rev, None)?;
        let changes = source
            .changes(None, &self.supported_extensions())?
            .into_iter()
            .filter(|change| !in_reserved_dir(change.path()))
            .collect();
        self.run_source(changes, source.sha.clone(), None, &source)
    }

    fn run_source(
        &self,
        changes: Vec<FileChange>,
        head_sha: String,
        from_sha: Option<&str>,
        source: &dyn SourceProvider,
    ) -> Result<(GraphDiff, String)> {
        let timing = std::env::var_os("GCX_TIMING").is_some();
        let t0 = std::time::Instant::now();
        macro_rules! mark {
            ($label:expr) => {
                if timing {
                    eprintln!("[gcx-timing] {:>8.2?}  {}", t0.elapsed(), $label);
                }
            };
        }
        let (to_parse, to_delete): (Vec<_>, Vec<_>) = changes
            .into_iter()
            .partition(|c| !matches!(c, FileChange::Deleted(_)));
        mark!(format!("diff: {} files to parse", to_parse.len()));

        let go_modules = if to_parse.iter().any(|change| is_go(change.path())) {
            source.go_modules()?
        } else {
            GoModules::default()
        };
        let rust_crates = rust_crates_for(to_parse.iter().map(FileChange::path), source)?;

        // Parse added/modified files in parallel.
        let per_file: Vec<FileIndexResult> = to_parse
            .par_iter()
            .map(|change| self.index_source(change.path(), source, &go_modules, &rust_crates))
            .collect();
        if timing {
            if let Some(cache) = source.parse_cache() {
                let s = cache.stats();
                mark!(format!(
                    "parse (parallel) done (cache: hits={} misses={} puts={} corrupt={} evictions={} skipped={})",
                    s.hits, s.misses, s.puts, s.corrupt_discarded, s.evictions, s.skipped_oversized
                ));
            } else {
                mark!("parse (parallel) done");
            }
        }

        // Merge diffs and collect all deferred (cross-file) references.
        let mut merged = GraphDiff {
            unindexed_files: go_modules.unreadable.clone(),
            ..GraphDiff::default()
        };
        let mut all_calls: Vec<(NodeId, String, u32)> = Vec::new();
        let mut all_uses: Vec<(NodeId, String)> = Vec::new();
        let mut all_implements: Vec<(NodeId, String)> = Vec::new();
        let mut all_imports: Vec<(NodeId, String)> = Vec::new();
        let mut all_inherits: Vec<(NodeId, String)> = Vec::new();
        let mut all_throws: Vec<(NodeId, String)> = Vec::new();
        let mut all_annotated: Vec<(NodeId, String)> = Vec::new();
        let mut all_doc_refs: Vec<(NodeId, String)> = Vec::new();
        for result in per_file {
            let (diff, calls, uses, implements, imports, inherits, throws, annotated, doc_refs) =
                result?;
            merged.merge(diff);
            all_calls.extend(calls);
            all_uses.extend(uses);
            all_implements.extend(implements);
            all_imports.extend(imports);
            all_inherits.extend(inherits);
            all_throws.extend(throws);
            all_annotated.extend(annotated);
            all_doc_refs.extend(doc_refs);
        }
        mark!(format!(
            "merge done: {} nodes, {} direct edges, {} deferred calls",
            merged.added_nodes.len(),
            merged.added_edges.len(),
            all_calls.len()
        ));

        // Build name → NodeId index from all nodes added in this diff.
        // Used to resolve all four deferred edge types.
        let name_to_ids: HashMap<&str, Vec<&NodeId>> = {
            let mut map: HashMap<&str, Vec<&NodeId>> = HashMap::new();
            for node in &merged.added_nodes {
                map.entry(node.name.as_str()).or_default().push(&node.id);
            }
            map
        };

        // Parallel id → file map. Used to constrain deferred resolution to the
        // caller's language family — without this, a Java caller's deferred
        // `greet` would be resolved to all `greet` symbols across every
        // language in the diff, producing spurious cross-language edges.
        let id_to_file: HashMap<&NodeId, &Path> = merged
            .added_nodes
            .iter()
            .map(|n| (&n.id, n.file.as_path()))
            .collect();
        let id_to_kind: HashMap<&NodeId, &NodeKind> = merged
            .added_nodes
            .iter()
            .map(|n| (&n.id, &n.kind))
            .collect();
        let id_to_qname: HashMap<&NodeId, &str> = merged
            .added_nodes
            .iter()
            .map(|n| (&n.id, n.qualified_name.as_str()))
            .collect();

        // File-level imported-names index: file_path → set of leaf names that
        // are explicitly imported in that file. Used by `resolve_calls` and
        // `resolve_deferred` to upgrade confidence from `Inferred` to `Resolved`
        // when the callee/target was explicitly imported at the call site.
        let imported_by_file: HashMap<&Path, HashSet<&str>> = {
            let mut map: HashMap<&Path, HashSet<&str>> = HashMap::new();
            for (mod_id, leaf_name) in &all_imports {
                if let Some(&file) = id_to_file.get(mod_id) {
                    map.entry(file).or_default().insert(leaf_name.as_str());
                }
            }
            map
        };

        // Edge dedup set, seeded from the direct edges the parsers already
        // emitted. `resolve_deferred` consults this instead of scanning the
        // `added_edges` Vec — the old `Vec::contains` made resolution O(E²)
        // and dominated full-index time on large repos.
        let mut seen_edges: HashSet<(String, String, String)> = merged
            .added_edges
            .iter()
            .map(|e| (e.src.as_str(), e.dst.as_str(), e.kind.to_string()))
            .collect();

        if from_sha.is_none() {
            merged.deferred_calls = resolve_calls(
                &name_to_ids,
                &CallNodeIndex {
                    file: &id_to_file,
                    kind: &id_to_kind,
                    qname: &id_to_qname,
                },
                &imported_by_file,
                &all_calls,
                &mut merged.added_edges,
                &mut seen_edges,
            );
            merged.deferred_uses = resolve_deferred(
                &name_to_ids,
                (&id_to_file, &id_to_kind),
                &imported_by_file,
                &all_uses,
                EdgeKind::Uses,
                &mut merged.added_edges,
                &mut seen_edges,
            );
            merged.deferred_implements = resolve_deferred(
                &name_to_ids,
                (&id_to_file, &id_to_kind),
                &imported_by_file,
                &all_implements,
                EdgeKind::Implements,
                &mut merged.added_edges,
                &mut seen_edges,
            );
            merged.deferred_inherits = resolve_deferred(
                &name_to_ids,
                (&id_to_file, &id_to_kind),
                &imported_by_file,
                &all_inherits,
                EdgeKind::Inherits,
                &mut merged.added_edges,
                &mut seen_edges,
            );
            merged.deferred_throws = resolve_deferred(
                &name_to_ids,
                (&id_to_file, &id_to_kind),
                &imported_by_file,
                &all_throws,
                EdgeKind::Throws,
                &mut merged.added_edges,
                &mut seen_edges,
            );
            merged.deferred_annotated = resolve_deferred(
                &name_to_ids,
                (&id_to_file, &id_to_kind),
                &imported_by_file,
                &all_annotated,
                EdgeKind::Annotated,
                &mut merged.added_edges,
                &mut seen_edges,
            );
            merged.deferred_doc_refs = resolve_deferred(
                &name_to_ids,
                (&id_to_file, &id_to_kind),
                &imported_by_file,
                &all_doc_refs,
                EdgeKind::References,
                &mut merged.added_edges,
                &mut seen_edges,
            );
        } else {
            // A changed-file diff does not contain the repository-wide candidate
            // universe. Defer name-based resolution until after the store has
            // inserted changed nodes and can count all candidates consistently.
            merged.deferred_calls = all_calls.clone();
            merged.deferred_uses = all_uses.clone();
            merged.deferred_implements = all_implements.clone();
            merged.deferred_inherits = all_inherits.clone();
            merged.deferred_throws = all_throws.clone();
            merged.deferred_annotated = all_annotated.clone();
            merged.deferred_doc_refs = all_doc_refs.clone();
        }
        // Imports use placeholder src IDs so we can't resolve them against the store;
        // resolve what we can locally and silently drop the rest.
        let _ = resolve_deferred(
            &name_to_ids,
            (&id_to_file, &id_to_kind),
            &imported_by_file,
            &all_imports,
            EdgeKind::Imports,
            &mut merged.added_edges,
            &mut seen_edges,
        );
        // Retain every raw name reference, including locally resolved and
        // ambiguous ones, so later candidate changes can re-evaluate unchanged
        // source files without scanning the repository again.
        merged.deferred_calls = all_calls;
        merged.deferred_uses = all_uses;
        merged.deferred_imports = all_imports;
        merged.deferred_implements = all_implements;
        merged.deferred_inherits = all_inherits;
        merged.deferred_throws = all_throws;
        merged.deferred_annotated = all_annotated.clone();
        merged.deferred_doc_refs = all_doc_refs;
        mark!(format!(
            "resolve_deferred done: {} total edges",
            merged.added_edges.len()
        ));

        // Mirror annotation NAMES onto each decorated node's metadata. The
        // `Annotated` edge above only survives when the decorator is defined
        // in-repo; most framework decorators (`@app.route`, `@Test`) are
        // external and dropped. Storing the names as metadata keeps them
        // queryable regardless.
        {
            let mut ann_by_id: HashMap<String, Vec<String>> = HashMap::new();
            for (node_id, name) in &all_annotated {
                ann_by_id
                    .entry(node_id.as_str())
                    .or_default()
                    .push(name.clone());
            }
            for node in &mut merged.added_nodes {
                if let Some(names) = ann_by_id.get(&node.id.as_str()) {
                    let mut seen: HashSet<String> = HashSet::new();
                    node.metadata.annotations = names
                        .iter()
                        .filter(|n| seen.insert((*n).clone()))
                        .cloned()
                        .collect();
                }
            }
        }

        for deleted in to_delete {
            merged.removed_files.push(deleted.path().to_owned());
            merged.source_hashes.push((deleted.path().to_owned(), None));
        }

        // Synthesise Folder and File structural nodes from the file paths of
        // all nodes in this diff, then append them to the merged result.
        let (struct_nodes, struct_edges) = build_structural_nodes(&merged);
        merged.added_nodes.extend(struct_nodes);
        merged.added_edges.extend(struct_edges);
        mark!("structural nodes done");

        Ok((merged, head_sha))
    }

    /// Re-index specific files that changed on disk without requiring a git commit.
    /// Used by the file-watcher in `gcx serve` to keep the graph current for
    /// uncommitted edits.
    pub fn index_files_from_disk(&self, abs_paths: &[PathBuf]) -> Result<GraphDiff> {
        if abs_paths.is_empty() {
            return Ok(GraphDiff::default());
        }

        let rel_paths: Vec<PathBuf> = abs_paths
            .iter()
            .filter_map(|p| p.strip_prefix(&self.repo_root).ok().map(|r| r.to_owned()))
            .collect();

        let go_modules = if rel_paths.iter().any(|path| is_go(path)) {
            GoModules::from_head(&self.repo_root)?
        } else {
            GoModules::default()
        };
        let source = DiskSource::new(self);
        let rust_crates = rust_crates_for(rel_paths.iter().map(PathBuf::as_path), &source)?;
        let per_file: Vec<FileIndexResult> = rel_paths
            .par_iter()
            .map(|path| self.index_source(path, &source, &go_modules, &rust_crates))
            .collect();

        let mut merged = GraphDiff {
            unindexed_files: go_modules.unreadable.clone(),
            ..GraphDiff::default()
        };
        let mut all_calls: Vec<(NodeId, String, u32)> = Vec::new();
        let mut all_uses: Vec<(NodeId, String)> = Vec::new();
        let mut all_implements: Vec<(NodeId, String)> = Vec::new();
        let mut all_imports: Vec<(NodeId, String)> = Vec::new();
        let mut all_inherits: Vec<(NodeId, String)> = Vec::new();
        let mut all_throws: Vec<(NodeId, String)> = Vec::new();
        let mut all_annotated: Vec<(NodeId, String)> = Vec::new();
        let mut all_doc_refs: Vec<(NodeId, String)> = Vec::new();
        for result in per_file {
            let (diff, calls, uses, implements, imports, inherits, throws, annotated, doc_refs) =
                result?;
            merged.merge(diff);
            all_calls.extend(calls);
            all_uses.extend(uses);
            all_implements.extend(implements);
            all_imports.extend(imports);
            all_inherits.extend(inherits);
            all_throws.extend(throws);
            all_annotated.extend(annotated);
            all_doc_refs.extend(doc_refs);
        }

        let name_to_ids: HashMap<&str, Vec<&NodeId>> = {
            let mut map: HashMap<&str, Vec<&NodeId>> = HashMap::new();
            for node in &merged.added_nodes {
                map.entry(node.name.as_str()).or_default().push(&node.id);
            }
            map
        };
        let id_to_file: HashMap<&NodeId, &Path> = merged
            .added_nodes
            .iter()
            .map(|n| (&n.id, n.file.as_path()))
            .collect();
        let id_to_kind: HashMap<&NodeId, &NodeKind> = merged
            .added_nodes
            .iter()
            .map(|n| (&n.id, &n.kind))
            .collect();
        let imported_by_file: HashMap<&Path, HashSet<&str>> = {
            let mut map: HashMap<&Path, HashSet<&str>> = HashMap::new();
            for (mod_id, leaf_name) in &all_imports {
                if let Some(&file) = id_to_file.get(mod_id) {
                    map.entry(file).or_default().insert(leaf_name.as_str());
                }
            }
            map
        };
        let mut seen_edges: HashSet<(String, String, String)> = merged
            .added_edges
            .iter()
            .map(|e| (e.src.as_str(), e.dst.as_str(), e.kind.to_string()))
            .collect();

        // A working-tree update is always partial. Resolve name-based edges in
        // the store after changed nodes are inserted so ambiguity is measured
        // against the full current graph rather than this file subset.
        merged.deferred_calls = all_calls;
        merged.deferred_uses = all_uses;
        merged.deferred_imports = all_imports.clone();
        merged.deferred_implements = all_implements;
        merged.deferred_inherits = all_inherits;
        merged.deferred_throws = all_throws;
        merged.deferred_annotated = all_annotated.clone();
        merged.deferred_doc_refs = all_doc_refs;
        let _ = resolve_deferred(
            &name_to_ids,
            (&id_to_file, &id_to_kind),
            &imported_by_file,
            &all_imports,
            EdgeKind::Imports,
            &mut merged.added_edges,
            &mut seen_edges,
        );

        let mut ann_by_id: HashMap<String, Vec<String>> = HashMap::new();
        for (node_id, name) in &all_annotated {
            ann_by_id
                .entry(node_id.as_str())
                .or_default()
                .push(name.clone());
        }
        for node in &mut merged.added_nodes {
            if let Some(names) = ann_by_id.get(&node.id.as_str()) {
                let mut seen: HashSet<String> = HashSet::new();
                node.metadata.annotations = names
                    .iter()
                    .filter(|n| seen.insert((*n).clone()))
                    .cloned()
                    .collect();
            }
        }

        // Remove stale nodes for these files before the store applies additions.
        for p in abs_paths {
            if let Ok(rel) = p.strip_prefix(&self.repo_root) {
                // Its content comes from HEAD, and other Go files depend on it.
                if !is_go_module_file(rel) {
                    merged.removed_files.push(rel.to_owned());
                }
            }
        }

        let (struct_nodes, struct_edges) = build_structural_nodes(&merged);
        merged.added_nodes.extend(struct_nodes);
        merged.added_edges.extend(struct_edges);

        Ok(merged)
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    /// Whether a repository-relative source path belongs to this index's
    /// supported, non-generated scope. Also used for freshness checks.
    pub fn includes_path(&self, path: &Path) -> bool {
        !in_reserved_dir(path) && self.includes_committed_path(path)
    }

    /// Scope of [`Self::run`] and [`Self::run_tree`], which also index tracked
    /// sources in directories [`Self::includes_path`] reserves.
    pub fn includes_committed_path(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|value| value.to_str())
            .is_some_and(|extension| self.supported_extensions().contains(&extension))
            && !self.should_ignore(path)
    }

    fn supported_extensions(&self) -> Vec<&'static str> {
        SUPPORTED_EXTENSIONS.to_vec()
    }

    fn index_source(
        &self,
        repo_relative_path: &Path,
        provider: &dyn SourceProvider,
        go_modules: &GoModules,
        rust_crates: &RustCrates,
    ) -> FileIndexResult {
        let empty = || {
            (
                GraphDiff::default(),
                Vec::<(NodeId, String, u32)>::new(),
                Vec::<(NodeId, String)>::new(),
                Vec::<(NodeId, String)>::new(),
                Vec::<(NodeId, String)>::new(),
                Vec::<(NodeId, String)>::new(),
                Vec::<(NodeId, String)>::new(),
                Vec::<(NodeId, String)>::new(),
                Vec::<(NodeId, String)>::new(),
            )
        };

        let left_out = |source_hash: Option<Option<String>>, unindexed: Option<(String, bool)>| {
            let path = || repo_relative_path.to_owned();
            let mut result = empty();
            result.0.removed_files.push(path());
            result.0.source_hashes = source_hash.map(|hash| (path(), hash)).into_iter().collect();
            result.0.unindexed_files = unindexed
                .map(|(reason, retry)| UnindexedFile {
                    path: path(),
                    reason,
                    retry,
                })
                .into_iter()
                .collect();
            result
        };

        let bytes = match provider.read(repo_relative_path)? {
            Source::Bytes(bytes) => bytes,
            Source::Skipped => return Ok(empty()),
            Source::Gone => return Ok(left_out(Some(None), None)),
            // Without a hash: the file is neither indexed nor deleted.
            Source::Unreadable(reason) => return Ok(left_out(None, Some((reason, true)))),
        };
        let source_hash = git2::Oid::hash_object(git2::ObjectType::Blob, &bytes)
            .map_err(|error| GitCortexError::Git(error.to_string()))?;
        let text = std::str::from_utf8(&bytes)
            .ok()
            .filter(|text| text.len() <= MAX_PARSE_BYTES && !text.contains('\0'));
        let Some(source) = text else {
            // Oversized or binary source is excluded from AST extraction, but
            // it still existed: never certify it as a deleted file.
            return Ok(left_out(Some(Some(source_hash.to_string())), None));
        };

        let parser = match parser_for_path(repo_relative_path) {
            Some(p) => p,
            None => return Ok(empty()),
        };

        // The cache holds the file's own parse; Go import targets depend on the
        // commit's modules, so they are resolved after lookup.
        let cache = provider.parse_cache();
        let mut parsed = match cache.and_then(|c| c.get(repo_relative_path, &bytes)) {
            Some(hit) => hit,
            None => {
                let mut parsed = match parser.parse(repo_relative_path, source) {
                    Ok(parsed) => parsed,
                    Err(GitCortexError::Parse { message, .. }) => {
                        return Ok(left_out(
                            Some(Some(source_hash.to_string())),
                            Some((message, false)),
                        ))
                    }
                    Err(error) => return Err(error),
                };
                stabilize_parse_result(&mut parsed);
                if let Some(cache) = cache {
                    cache.put(repo_relative_path, &bytes, &parsed);
                }
                parsed
            }
        };
        if is_go(repo_relative_path) {
            for (_, target, _) in &mut parsed.deferred_calls {
                *target = resolve_go_import(go_modules, repo_relative_path, target);
            }
        }
        if is_rust(repo_relative_path) {
            for (_, target, _) in &mut parsed.deferred_calls {
                if let Some(resolved) = resolve_receiver(rust_crates, repo_relative_path, target) {
                    *target = resolved;
                }
            }
        }
        let ParseResult {
            nodes,
            edges,
            deferred_calls,
            deferred_uses,
            deferred_implements,
            deferred_imports,
            deferred_inherits,
            deferred_throws,
            deferred_annotated,
            deferred_doc_refs,
        } = parsed;

        let mut diff = GraphDiff::default();
        diff.source_hashes
            .push((repo_relative_path.to_owned(), Some(source_hash.to_string())));
        // Folder nodes persist across updates, so only this file is replaced.
        diff.removed_files.push(repo_relative_path.to_owned());
        diff.added_nodes = nodes;
        diff.added_edges = edges;

        Ok((
            diff,
            deferred_calls,
            deferred_uses,
            deferred_implements,
            deferred_imports,
            deferred_inherits,
            deferred_throws,
            deferred_annotated,
            deferred_doc_refs,
        ))
    }

    pub(crate) fn should_ignore(&self, path: &Path) -> bool {
        self.ignorer
            .matched_path_or_any_parents(path, false)
            .is_ignore()
    }

    /// Absolute path of a repository-relative source, or `None` when any
    /// component is a symlink: links are never followed, so nothing outside
    /// the repository is read. Read-only (`lstat` per component). Errors on
    /// non-normal components (`..`, absolute, prefix) and on missing paths.
    /// Callers opening tracked files outside the indexer must resolve through
    /// this first.
    pub fn source_path(&self, repo_relative_path: &Path) -> Result<Option<PathBuf>> {
        let mut current = self.repo_root.clone();
        for component in repo_relative_path.components() {
            let Component::Normal(segment) = component else {
                return Err(GitCortexError::Parse {
                    file: repo_relative_path.to_owned(),
                    message: "source path must be repository-relative without traversal".to_owned(),
                });
            };
            current.push(segment);
            let metadata =
                fs::symlink_metadata(&current).map_err(|error| GitCortexError::Parse {
                    file: current.clone(),
                    message: error.to_string(),
                })?;
            if metadata.file_type().is_symlink() {
                return Ok(None);
            }
        }
        Ok(Some(current))
    }
}

/// Largest UTF-8 source parsed for symbols; larger sources yield no nodes.
pub const MAX_PARSE_BYTES: usize = 512 * 1024;

// ── Helpers ───────────────────────────────────────────────────────────────────

fn has_parser(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| SUPPORTED_EXTENSIONS.contains(&extension))
}

fn is_go(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "go")
}

fn is_rust(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "rs")
}

fn rust_crates_for<'a>(
    mut paths: impl Iterator<Item = &'a Path>,
    source: &dyn SourceProvider,
) -> Result<RustCrates> {
    if paths.any(is_rust) {
        source.rust_crates()
    } else {
        Ok(RustCrates::default())
    }
}

/// New target for a method call whose receiver has a type of another crate:
/// the path of its definition here, else the name alone. Also the name alone
/// for a type of this crate's root when there are two roots.
fn resolve_receiver(crates: &RustCrates, caller: &Path, target: &str) -> Option<String> {
    let (path, method) = split_rust_receiver_target(target)?;
    let caller = caller.to_string_lossy();
    if path.starts_with("crate::") {
        let unclear = crates.is_root_unclear(&caller, path);
        return unclear.then(|| method.to_owned());
    }
    let definition = crates.definition_path(&caller, path);
    Some(definition.map_or_else(
        || method.to_owned(),
        |path| rust_receiver_target(&path, method),
    ))
}

/// Replace the import path of a Go call target with the directory it maps to,
/// or drop it when no `go.mod` settles it, leaving a name-only match.
fn resolve_go_import(modules: &GoModules, caller: &Path, target: &str) -> String {
    let Some((import, name)) = target.rsplit_once('.') else {
        return target.to_owned();
    };
    match modules.package_dir(&caller.to_string_lossy(), import) {
        Some(dir) => go_package_target(&dir, name),
        None => name.to_owned(),
    }
}

// When a name resolves to too many same-language definitions, it is ambiguous
// and produces no edges. Hot names like `get`, `save`, `__init__`, and `filter`
// can have hundreds of definitions; linking to all of them creates noise and
// made full indexing O(call_sites × defs).

fn stabilize_parse_result(parsed: &mut ParseResult) {
    let base_key = |node: &Node| {
        format!(
            "{}\0{}\0{}",
            node.file.to_string_lossy(),
            node.kind,
            node.qualified_name
        )
    };
    let mut counts: HashMap<String, usize> = HashMap::new();
    for node in &parsed.nodes {
        *counts.entry(base_key(node)).or_default() += 1;
    }
    let mut occurrences: HashMap<(String, String), usize> = HashMap::new();
    let mut remap: HashMap<NodeId, NodeId> = HashMap::new();
    for node in &mut parsed.nodes {
        let base = base_key(node);
        let key = if counts.get(&base).copied().unwrap_or_default() > 1 {
            let signature = node.metadata.definition.signature.clone();
            let occurrence = occurrences
                .entry((base.clone(), signature.clone()))
                .or_default();
            let key = format!("{base}\0{signature}\0{occurrence}");
            *occurrence += 1;
            key
        } else {
            base
        };
        let stable = NodeId::stable(&format!("gitcortex:symbol:v1\0{key}"));
        remap.insert(node.id.clone(), stable.clone());
        node.id = stable;
    }
    let remap_id = |id: &mut NodeId| {
        if let Some(stable) = remap.get(id) {
            *id = stable.clone();
        }
    };
    for edge in &mut parsed.edges {
        remap_id(&mut edge.src);
        remap_id(&mut edge.dst);
    }
    for (src, _, _) in &mut parsed.deferred_calls {
        remap_id(src);
    }
    for pairs in [
        &mut parsed.deferred_uses,
        &mut parsed.deferred_implements,
        &mut parsed.deferred_imports,
        &mut parsed.deferred_inherits,
        &mut parsed.deferred_throws,
        &mut parsed.deferred_annotated,
        &mut parsed.deferred_doc_refs,
    ] {
        for (src, _) in pairs {
            remap_id(src);
        }
    }
}

/// Resolve deferred `(src_id, target_name)` pairs against a diff-local
/// name→NodeId map. Returns the subset that couldn't be resolved (because the
/// target lives in an unchanged file not present in this diff). The caller
/// stores the unresolved entries in `GraphDiff.deferred_*` so the store can
/// resolve them against its full existing database.
///
/// Candidate destinations are filtered to the same language family as the
/// source (by file extension) — otherwise a Java caller's deferred `greet`
/// would resolve to every `greet` symbol across all languages in the diff.
///
/// `seen` dedups edges in O(1); the previous `Vec::contains` made this O(E²)
/// and dominated full-index time on large repos.
fn resolve_deferred(
    name_to_ids: &HashMap<&str, Vec<&NodeId>>,
    node_index: (&HashMap<&NodeId, &Path>, &HashMap<&NodeId, &NodeKind>),
    imported_by_file: &HashMap<&Path, HashSet<&str>>,
    deferred: &[(NodeId, String)],
    kind: EdgeKind,
    edges: &mut Vec<Edge>,
    seen: &mut HashSet<(String, String, String)>,
) -> Vec<(NodeId, String)> {
    let (id_to_file, id_to_kind) = node_index;
    let mut unresolved = Vec::new();
    for (src_id, target_name) in deferred {
        let src_file = id_to_file.get(src_id).copied();
        let src_exts = src_file.and_then(language_extensions_for_path);

        let Some(dst_ids) = name_to_ids.get(target_name.as_str()) else {
            unresolved.push((src_id.clone(), target_name.clone()));
            continue;
        };

        // Same-language candidates valid for this relationship kind only.
        let candidates: Vec<&NodeId> = dst_ids
            .iter()
            .copied()
            .filter(|dst_id| {
                let language_matches = match (src_exts, id_to_file.get(*dst_id)) {
                    (Some(exts), Some(dst_path)) => language_extensions_for_path(dst_path)
                        .map(|dst_exts| dst_exts.first() == exts.first())
                        .unwrap_or(true),
                    _ => true,
                };
                let kind_matches = id_to_kind
                    .get(*dst_id)
                    .map(|target| target_kind_is_valid(&kind, target))
                    .unwrap_or(true);
                language_matches && kind_matches
            })
            .collect();

        // Over-ambiguous name: don't fan out. Treat as resolved (not pushed to
        // `unresolved`) so the store doesn't retry the same explosive match.
        if !candidate_count_is_resolvable(candidates.len()) {
            continue;
        }

        // Promote to Resolved only when unambiguous and explicitly imported in this file.
        let confidence = if candidates.len() == 1
            && src_file
                .and_then(|f| imported_by_file.get(f))
                .is_some_and(|imports| imports.contains(target_name.as_str()))
        {
            EdgeConfidence::Resolved
        } else {
            EdgeConfidence::Inferred
        };

        let mut matched_any = false;
        for dst_id in candidates {
            matched_any = true;
            let key = (src_id.as_str(), dst_id.as_str(), kind.to_string());
            if seen.insert(key) {
                edges.push(
                    Edge::new(src_id.clone(), dst_id.clone(), kind.clone())
                        .with_confidence(confidence),
                );
            }
        }
        if !matched_any {
            unresolved.push((src_id.clone(), target_name.clone()));
        }
    }
    unresolved
}

struct CallNodeIndex<'a> {
    file: &'a HashMap<&'a NodeId, &'a Path>,
    kind: &'a HashMap<&'a NodeId, &'a NodeKind>,
    qname: &'a HashMap<&'a NodeId, &'a str>,
}

/// Like [`resolve_deferred`] but for `Calls` edges, carrying each call's source
/// line onto the resulting edge. Unresolved calls are returned as
/// `(caller_id, callee_name, line)` so the store can resolve them later and
/// still record the line.
fn resolve_calls(
    name_to_ids: &HashMap<&str, Vec<&NodeId>>,
    node_index: &CallNodeIndex<'_>,
    imported_by_file: &HashMap<&Path, HashSet<&str>>,
    deferred: &[(NodeId, String, u32)],
    edges: &mut Vec<Edge>,
    seen: &mut HashSet<(String, String, String)>,
) -> Vec<(NodeId, String, u32)> {
    let (id_to_file, id_to_kind, id_to_qname) =
        (node_index.file, node_index.kind, node_index.qname);
    let mut unresolved = Vec::new();
    for (src_id, target_name, line) in deferred {
        let src_file = id_to_file.get(src_id).copied();
        let src_file_str = src_file.map(Path::to_string_lossy).unwrap_or_default();
        let src_exts = src_file.and_then(language_extensions_for_path);
        let (qualifier, callee) = split_call_target(&src_file_str, target_name);

        let Some(dst_ids) = name_to_ids.get(callee) else {
            unresolved.push((src_id.clone(), target_name.clone(), *line));
            continue;
        };

        let candidates: Vec<&NodeId> = dst_ids
            .iter()
            .copied()
            .filter(|dst_id| {
                let dst_path = id_to_file.get(*dst_id);
                let language_matches = match (src_exts, dst_path) {
                    (Some(exts), Some(dst_path)) => language_extensions_for_path(dst_path)
                        .map(|dst_exts| dst_exts.first() == exts.first())
                        .unwrap_or(true),
                    _ => true,
                };
                let kind_matches = id_to_kind
                    .get(*dst_id)
                    .map(|target| target_kind_is_valid(&EdgeKind::Calls, target))
                    .unwrap_or(true);
                let qualifier_matches = qualifier.is_none_or(|q| {
                    dst_path
                        .zip(id_to_kind.get(*dst_id))
                        .is_some_and(|(p, kind)| {
                            let dst_qname = id_to_qname.get(*dst_id).copied().unwrap_or_default();
                            qualified_call_target_matches(
                                &src_file_str,
                                &p.to_string_lossy(),
                                dst_qname,
                                callee,
                                kind,
                                q,
                            )
                        })
                });
                language_matches && kind_matches && qualifier_matches
            })
            .collect();

        // Left for the store, which keeps the fact and re-resolves it when a
        // definition the qualifier really names appears.
        let unproven = qualifier.is_some_and(|q| {
            candidates.iter().any(|dst_id| {
                let dst_file = id_to_file.get(dst_id).map(|p| p.to_string_lossy());
                !qualifier_match_is_proven(
                    &src_file_str,
                    &dst_file.unwrap_or_default(),
                    id_to_qname.get(dst_id).copied().unwrap_or_default(),
                    callee,
                    q,
                )
            })
        });
        let open = split_rust_receiver_target(target_name).is_some()
            && dst_ids
                .iter()
                .filter(|id| {
                    let kind = id_to_kind.get(**id);
                    kind.is_some_and(|kind| target_kind_is_valid(&EdgeKind::Calls, kind))
                        && id_to_file.get(**id).is_some_and(|file| is_rust(file))
                })
                .filter_map(|id| id_to_qname.get(*id))
                .filter(|qname| may_extend_receiver_type(target_name, qname))
                .nth(1)
                .is_some();
        if unproven || open {
            unresolved.push((src_id.clone(), target_name.clone(), *line));
            continue;
        }

        if !candidate_count_is_resolvable(candidates.len()) {
            continue;
        }

        // Go retains import-verified confidence for explicitly imported names.
        // Other languages require an unambiguous qualifier or import match.
        let imported = src_file
            .and_then(|f| imported_by_file.get(f))
            .is_some_and(|imports| imports.contains(callee));
        let confidence = if (candidates.len() == 1 && (qualifier.is_some() || imported))
            || (src_file_str.ends_with(".go") && imported)
        {
            EdgeConfidence::Resolved
        } else {
            EdgeConfidence::Inferred
        };

        let mut matched_any = false;
        for dst_id in candidates {
            matched_any = true;
            let key = (
                src_id.as_str(),
                dst_id.as_str(),
                EdgeKind::Calls.to_string(),
            );
            if seen.insert(key) {
                edges.push(
                    Edge::call(src_id.clone(), dst_id.clone(), *line).with_confidence(confidence),
                );
            }
        }
        if !matched_any {
            unresolved.push((src_id.clone(), target_name.clone(), *line));
        }
    }
    unresolved
}

fn in_reserved_dir(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(
            component.as_os_str().to_str(),
            Some(".git" | ".gitcortex" | "target" | "node_modules")
        )
    })
}

/// File extension family for `path`. Mirrors the store-side helper — kept
/// duplicated to avoid pulling kuzu into the indexer.
fn language_extensions_for_path(path: &Path) -> Option<&'static [&'static str]> {
    let ext = path.extension()?.to_str()?;
    match ext {
        "rs" => Some(&[".rs"]),
        "py" => Some(&[".py"]),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
            Some(&[".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs"])
        }
        "go" => Some(&[".go"]),
        "java" => Some(&[".java"]),
        _ => None,
    }
}

/// Derives `Folder` and `File` structural nodes from the code nodes already in
/// `diff`. For each unique file path seen in `diff.added_nodes`:
///   - Creates one `File` node (kind = File, file = the_file_path).
///   - Creates `Folder` nodes for every ancestor directory component.
///   - Adds Contains edges: folder→subfolder, folder→file, file→top-level nodes.
///
/// Top-level nodes are code nodes that are NOT already the `dst` of a Contains
/// edge within the same file (i.e. not already contained by a module/struct).
fn build_structural_nodes(diff: &GraphDiff) -> (Vec<Node>, Vec<Edge>) {
    use std::collections::HashSet;

    // Which code node IDs already have an incoming Contains edge?
    let contained: HashSet<&NodeId> = diff
        .added_edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Contains)
        .map(|e| &e.dst)
        .collect();

    // Group code nodes by file path.
    let mut by_file: HashMap<&Path, Vec<&Node>> = HashMap::new();
    for node in &diff.added_nodes {
        by_file.entry(node.file.as_path()).or_default().push(node);
    }

    let mut new_nodes: Vec<Node> = Vec::new();
    let mut new_edges: Vec<Edge> = Vec::new();
    // folder path → NodeId (so we can build hierarchy edges)
    let mut folder_ids: HashMap<PathBuf, NodeId> = HashMap::new();

    // ── File nodes ────────────────────────────────────────────────────────────
    let mut file_ids: HashMap<&Path, NodeId> = HashMap::new();
    for (file_path, code_nodes) in &by_file {
        let file_id = NodeId::stable(&format!(
            "gitcortex:file:v1\0{}",
            file_path.to_string_lossy()
        ));
        let name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_owned();
        new_nodes.push(Node {
            id: file_id.clone(),
            name,
            kind: NodeKind::File,
            qualified_name: file_path.to_string_lossy().into_owned(),
            file: file_path.to_path_buf(),
            span: Span {
                start_line: 1,
                end_line: 1,
            },
            metadata: NodeMetadata {
                visibility: Visibility::Pub,
                ..Default::default()
            },
        });
        file_ids.insert(file_path, file_id.clone());

        // File → top-level code node Contains edges.
        for node in code_nodes {
            if !contained.contains(&node.id) {
                new_edges.push(Edge {
                    src: file_id.clone(),
                    dst: node.id.clone(),
                    kind: EdgeKind::Contains,
                    line: None,
                    confidence: EdgeConfidence::Extracted,
                });
            }
        }
    }

    // ── Folder nodes (collect unique ancestor directories) ────────────────────
    let unique_dirs: HashSet<PathBuf> = by_file
        .keys()
        .flat_map(|p| p.ancestors().skip(1))
        .filter(|p| *p != Path::new("") && *p != Path::new("."))
        .map(|p| p.to_path_buf())
        .collect();

    for dir in &unique_dirs {
        let dir_id = folder_ids
            .entry(dir.clone())
            .or_insert_with(|| {
                NodeId::stable(&format!("gitcortex:folder:v1\0{}", dir.to_string_lossy()))
            })
            .clone();
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(dir.to_str().unwrap_or(""))
            .to_owned();
        new_nodes.push(Node {
            id: dir_id,
            name,
            kind: NodeKind::Folder,
            qualified_name: dir.to_string_lossy().into_owned(),
            file: dir.clone(),
            span: Span {
                start_line: 1,
                end_line: 1,
            },
            metadata: NodeMetadata {
                visibility: Visibility::Pub,
                ..Default::default()
            },
        });
    }

    // ── Folder→File and Folder→Folder Contains edges ──────────────────────────
    for (file_path, file_id) in &file_ids {
        if let Some(parent) = file_path.parent().filter(|p| *p != Path::new("")) {
            if let Some(dir_id) = folder_ids.get(parent) {
                new_edges.push(Edge {
                    src: dir_id.clone(),
                    dst: file_id.clone(),
                    kind: EdgeKind::Contains,
                    line: None,
                    confidence: EdgeConfidence::Extracted,
                });
            }
        }
    }
    for dir in &unique_dirs {
        let child_id = folder_ids[dir].clone();
        if let Some(parent) = dir
            .parent()
            .filter(|p| *p != Path::new("") && *p != Path::new("."))
        {
            if let Some(parent_id) = folder_ids.get(parent) {
                new_edges.push(Edge {
                    src: parent_id.clone(),
                    dst: child_id,
                    kind: EdgeKind::Contains,
                    line: None,
                    confidence: EdgeConfidence::Extracted,
                });
            }
        }
    }

    (new_nodes, new_edges)
}

fn build_ignorer(repo_root: &Path) -> Gitignore {
    let ignore_path = repo_root.join(".gitcortex/ignore");
    let mut builder = GitignoreBuilder::new(repo_root);
    if ignore_path.exists() {
        let _ = builder.add(ignore_path);
    }
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_batch_retains_valid_edits_when_another_file_was_deleted() {
        let repo = tempfile::tempdir().expect("repo");
        fs::write(repo.path().join("kept.rs"), "pub fn kept() {}\n").expect("source");
        let indexer = IncrementalIndexer::new(repo.path()).expect("indexer");
        let diff = indexer
            .index_files_from_disk(&[repo.path().join("deleted.rs"), repo.path().join("kept.rs")])
            .expect("deletion is an update, not a parse failure");
        assert!(diff.removed_files.contains(&PathBuf::from("deleted.rs")));
        assert!(diff.added_nodes.iter().any(|node| node.name == "kept"));
    }

    #[test]
    fn a_source_that_cannot_be_parsed_is_left_out_and_not_retried() {
        let repo = tempfile::tempdir().expect("repo");
        let deep = format!("{}{}", "mod m {".repeat(6_000), "}".repeat(6_000));
        fs::write(repo.path().join("deep.rs"), deep).expect("source");
        fs::write(repo.path().join("kept.rs"), "pub fn kept() {}\n").expect("source");
        let diff = IncrementalIndexer::new(repo.path())
            .expect("indexer")
            .index_files_from_disk(&[repo.path().join("deep.rs"), repo.path().join("kept.rs")])
            .expect("batch");
        assert!(diff.added_nodes.iter().any(|node| node.name == "kept"));
        assert_eq!(diff.unindexed_files.len(), 1);
        let left_out = &diff.unindexed_files[0];
        assert_eq!(left_out.path, Path::new("deep.rs"));
        assert!(!left_out.retry, "{}", left_out.reason);
        assert!(diff.removed_files.contains(&left_out.path));
        assert_eq!(diff.source_hashes.len(), 2, "its content is known");
    }

    #[test]
    fn oversized_disk_source_has_a_receipt_without_definitions() {
        let repo = tempfile::tempdir().expect("repo");
        let path = repo.path().join("large.rs");
        fs::write(
            &path,
            format!("pub fn omitted() {{}}\n{}", "// padding\n".repeat(50_000)),
        )
        .expect("source");
        let diff = IncrementalIndexer::new(repo.path())
            .expect("indexer")
            .index_files_from_disk(&[path])
            .expect("batch");
        assert!(!diff.added_nodes.iter().any(|node| node.name == "omitted"));
        assert_eq!(diff.source_hashes.len(), 1);
        assert_eq!(diff.source_hashes[0].0, Path::new("large.rs"));
        assert!(diff.removed_files.contains(&PathBuf::from("large.rs")));
    }

    #[test]
    fn source_path_rejects_parent_traversal() {
        let repo = tempfile::tempdir().expect("repo");
        let indexer = IncrementalIndexer::new(repo.path()).expect("indexer");
        let error = indexer
            .source_path(Path::new("../secret.rs"))
            .expect_err("parent traversal must fail");
        assert!(error.to_string().contains("repository-relative"));
    }

    #[cfg(unix)]
    #[test]
    fn source_path_skips_symlinked_parent() {
        use std::os::unix::fs::symlink;

        let repo = tempfile::tempdir().expect("repo");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(outside.path().join("secret.rs"), "pub fn secret() {}\n")
            .expect("write secret");
        symlink(outside.path(), repo.path().join("src")).expect("symlink parent");
        let indexer = IncrementalIndexer::new(repo.path()).expect("indexer");
        let resolved = indexer
            .source_path(Path::new("src/secret.rs"))
            .expect("a symlinked parent is skipped, not an error");
        assert_eq!(resolved, None);
    }

    fn go_package_fixture() -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("repo");
        let files = [
            ("go.mod", "module example.com/fixture\n"),
            ("auth/auth.go", "package auth\nfunc Validate(user string) bool { return user != \"\" }\n"),
            (
                "billing/billing.go",
                "package billing\nimport \"example.com/fixture/auth\"\nfunc Validate(amount int) bool { return amount > 0 }\nfunc Charge(amount int) bool { return Validate(amount) }\nfunc Audit(user string) bool { return Validate(1) && auth.Validate(user) }\n",
            ),
            (
                "app/login.go",
                "package app\nimport \"example.com/fixture/auth\"\nfunc Login(user string) bool { return auth.Validate(user) }\n",
            ),
            (
                "app/bill.go",
                "package app\nimport pay \"example.com/fixture/billing\"\nfunc Bill(amount int) bool { return pay.Validate(amount) }\n",
            ),
        ];
        for (rel, contents) in files {
            let path = repo.path().join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, contents).expect("source");
        }
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "-A"],
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "fixture",
            ],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?}");
        }
        repo
    }

    #[test]
    fn go_package_qualified_calls_resolve_only_into_the_imported_package() {
        let repo = go_package_fixture();
        let (diff, _) = IncrementalIndexer::new(repo.path())
            .expect("indexer")
            .run(None)
            .expect("index");
        let node = |name: &str, file: &str| {
            diff.added_nodes
                .iter()
                .find(|n| n.name == name && n.file == Path::new(file))
                .unwrap_or_else(|| panic!("{file}:{name}"))
                .id
                .clone()
        };
        let callees = |caller: &NodeId| -> Vec<(NodeId, EdgeConfidence)> {
            diff.added_edges
                .iter()
                .filter(|e| e.kind == EdgeKind::Calls && &e.src == caller)
                .map(|e| (e.dst.clone(), e.confidence))
                .collect()
        };
        let auth = node("Validate", "auth/auth.go");
        let billing = node("Validate", "billing/billing.go");
        assert_eq!(
            callees(&node("Login", "app/login.go")),
            [(auth.clone(), EdgeConfidence::Resolved)]
        );
        assert_eq!(
            callees(&node("Bill", "app/bill.go")),
            [(billing.clone(), EdgeConfidence::Resolved)]
        );
        assert_eq!(
            callees(&node("Charge", "billing/billing.go")),
            [(billing.clone(), EdgeConfidence::Extracted)]
        );
        let mut audit = callees(&node("Audit", "billing/billing.go"));
        audit.sort_by_key(|(id, _)| id.as_str());
        let mut want = vec![
            (billing, EdgeConfidence::Extracted),
            (auth, EdgeConfidence::Resolved),
        ];
        want.sort_by_key(|(id, _)| id.as_str());
        assert_eq!(audit, want);
    }

    fn init_fixture_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("repo");
        for (rel, contents) in files {
            let path = repo.path().join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, contents).expect("source");
        }
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "-A"],
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "fixture",
            ],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?}");
        }
        repo
    }

    #[test]
    fn python_import_qualified_calls_resolve_only_into_the_imported_module() {
        let repo = init_fixture_repo(&[
            ("app/__init__.py", ""),
            (
                "app/auth.py",
                "def validate(user):\n    return bool(user)\n",
            ),
            (
                "app/billing.py",
                "from app import auth\n\ndef validate(amount):\n    return amount > 0\n\ndef audit(user):\n    return validate(1) and auth.validate(user)\n",
            ),
            (
                "app/from_fn.py",
                "from app.auth import validate\n\ndef login_direct(user):\n    return validate(user)\n",
            ),
            (
                "app/alias_mod.py",
                "import app.auth as a\n\ndef login_alias(user):\n    return a.validate(user)\n",
            ),
            (
                "app/from_mod.py",
                "from app import auth\n\ndef login_mod(user):\n    return auth.validate(user)\n",
            ),
            (
                "app/bill_caller.py",
                "from app.billing import validate\n\ndef charge(amount):\n    return validate(amount)\n",
            ),
            (
                "app/ambiguous.py",
                "from app.auth import validate\n\ndef unknown_receiver(svc):\n    return svc.validate()\n",
            ),
            (
                "app/unresolvable.py",
                "from app.missing import validate\n\ndef missing_call(x):\n    return validate(x)\n",
            ),
            (
                "other/auth.py",
                "def validate(user):\n    return False\n",
            ),
            (
                "app/ambiguous_mod.py",
                "import auth\n\ndef call_short_auth(user):\n    return auth.validate(user)\n",
            ),
        ]);
        let (diff, _) = IncrementalIndexer::new(repo.path())
            .expect("indexer")
            .run(None)
            .expect("index");
        let node = |name: &str, file: &str| {
            diff.added_nodes
                .iter()
                .find(|n| n.name == name && n.file == Path::new(file))
                .unwrap_or_else(|| panic!("{file}:{name}"))
                .id
                .clone()
        };
        let callees = |caller: &NodeId| -> Vec<(NodeId, EdgeConfidence)> {
            let mut out: Vec<_> = diff
                .added_edges
                .iter()
                .filter(|e| e.kind == EdgeKind::Calls && &e.src == caller)
                .map(|e| (e.dst.clone(), e.confidence))
                .collect();
            out.sort_by_key(|(id, _)| id.as_str());
            out
        };
        let auth = node("validate", "app/auth.py");
        let billing = node("validate", "app/billing.py");

        assert_eq!(
            callees(&node("login_direct", "app/from_fn.py")),
            [(auth.clone(), EdgeConfidence::Resolved)]
        );
        assert_eq!(
            callees(&node("login_alias", "app/alias_mod.py")),
            [(auth.clone(), EdgeConfidence::Resolved)]
        );
        assert_eq!(
            callees(&node("login_mod", "app/from_mod.py")),
            [(auth.clone(), EdgeConfidence::Resolved)]
        );
        assert_eq!(
            callees(&node("charge", "app/bill_caller.py")),
            [(billing.clone(), EdgeConfidence::Resolved)]
        );
        assert!(
            callees(&node("missing_call", "app/unresolvable.py")).is_empty(),
            "unresolvable import must not link to unrelated validate"
        );
        let amb = callees(&node("unknown_receiver", "app/ambiguous.py"));
        assert!(!amb.is_empty());
        assert!(
            amb.iter().all(|(_, c)| *c == EdgeConfidence::Inferred),
            "ambiguous receiver call must stay Inferred, got {amb:?}"
        );
        let short = node("call_short_auth", "app/ambiguous_mod.py");
        assert!(
            callees(&short).is_empty()
                && diff
                    .deferred_calls
                    .iter()
                    .any(|(src, target, _)| src == &short && target == "auth.validate"),
            "an import not provably in this repository is left for the store to infer"
        );
        let mut want_audit = vec![
            (billing, EdgeConfidence::Extracted),
            (auth, EdgeConfidence::Resolved),
        ];
        want_audit.sort_by_key(|(id, _)| id.as_str());
        assert_eq!(callees(&node("audit", "app/billing.py")), want_audit);
    }

    #[test]
    fn rust_import_qualified_calls_resolve_only_into_the_imported_module() {
        let repo = init_fixture_repo(&[
            (
                "src/lib.rs",
                "pub mod auth;\npub mod billing;\npub mod from_fn;\npub mod from_mod;\npub mod ambiguous;\npub mod unresolvable;\n\npub fn lib_call(user: &str) -> bool { auth::validate(user) }\n",
            ),
            (
                "src/auth.rs",
                "pub fn validate(user: &str) -> bool { !user.is_empty() }\n",
            ),
            (
                "src/billing/mod.rs",
                "use crate::auth;\n\npub fn validate(amount: i32) -> bool { amount > 0 }\n\npub fn audit(user: &str) -> bool { validate(1) && auth::validate(user) }\n",
            ),
            (
                "src/from_fn.rs",
                "use crate::auth::validate;\n\npub fn login_direct(user: &str) -> bool { validate(user) }\n",
            ),
            (
                "src/from_mod.rs",
                "use crate::auth;\n\npub fn login_mod(user: &str) -> bool { auth::validate(user) }\n",
            ),
            (
                "src/ambiguous.rs",
                "use crate::auth::validate;\n\npub fn unknown_receiver(svc: &Svc) -> bool { svc.validate() }\n",
            ),
            (
                "src/unresolvable.rs",
                "use crate::missing::validate;\n\npub fn missing_call() -> bool { validate() }\n",
            ),
        ]);
        let (diff, _) = IncrementalIndexer::new(repo.path())
            .expect("indexer")
            .run(None)
            .expect("index");
        let node = |name: &str, file: &str| {
            diff.added_nodes
                .iter()
                .find(|n| n.name == name && n.file == Path::new(file))
                .unwrap_or_else(|| panic!("{file}:{name}"))
                .clone()
        };
        let callees = |caller: &NodeId| -> Vec<(NodeId, EdgeConfidence)> {
            let mut out: Vec<_> = diff
                .added_edges
                .iter()
                .filter(|e| e.kind == EdgeKind::Calls && &e.src == caller)
                .map(|e| (e.dst.clone(), e.confidence))
                .collect();
            out.sort_by_key(|(id, _)| id.as_str());
            out
        };
        let auth = node("validate", "src/auth.rs");
        let billing = node("validate", "src/billing/mod.rs");
        let lib_call = node("lib_call", "src/lib.rs");

        assert_eq!(auth.qualified_name, "crate::validate");
        assert_eq!(billing.qualified_name, "crate::validate");
        assert_eq!(lib_call.qualified_name, "crate::lib_call");

        assert_eq!(
            callees(&lib_call.id),
            [(auth.id.clone(), EdgeConfidence::Resolved)]
        );
        assert_eq!(
            callees(&node("login_direct", "src/from_fn.rs").id),
            [(auth.id.clone(), EdgeConfidence::Resolved)]
        );
        assert_eq!(
            callees(&node("login_mod", "src/from_mod.rs").id),
            [(auth.id.clone(), EdgeConfidence::Resolved)]
        );
        let missing = node("missing_call", "src/unresolvable.rs");
        assert!(
            callees(&missing.id).is_empty(),
            "unresolvable import must not resolve precisely to an unrelated validate"
        );
        assert!(
            diff.deferred_calls
                .iter()
                .any(|(src, target, _)| src == &missing.id && target == "crate::missing::validate"),
            "a qualifier matching nothing is left for the store's Inferred fallback"
        );
        let amb = callees(&node("unknown_receiver", "src/ambiguous.rs").id);
        assert!(!amb.is_empty());
        assert!(
            amb.iter().all(|(_, c)| *c == EdgeConfidence::Inferred),
            "ambiguous method call must stay Inferred, got {amb:?}"
        );
        let mut want_audit = vec![
            (billing.id, EdgeConfidence::Extracted),
            (auth.id, EdgeConfidence::Resolved),
        ];
        want_audit.sort_by_key(|(id, _)| id.as_str());
        assert_eq!(callees(&node("audit", "src/billing/mod.rs").id), want_audit);
    }
}
