//! Compare tree extraction runs without a graph database or editor client.
use gitcortex_core::graph::GraphDiff;
use gitcortex_indexer::IncrementalIndexer;
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

fn hash_sorted_debug<T: std::fmt::Debug>(hasher: &mut blake3::Hasher, tag: &str, items: &[T]) {
    let mut rendered: Vec<String> = items.iter().map(|item| format!("{item:?}")).collect();
    rendered.sort();
    hasher.update(tag.as_bytes());
    hasher.update(&(rendered.len() as u64).to_le_bytes());
    for entry in rendered {
        hasher.update(&(entry.len() as u64).to_le_bytes());
        hasher.update(entry.as_bytes());
    }
}

fn canonical_diff_digest(diff: &GraphDiff) -> String {
    let mut hasher = blake3::Hasher::new();
    hash_sorted_debug(&mut hasher, "source_hashes", &diff.source_hashes);
    hash_sorted_debug(&mut hasher, "added_nodes", &diff.added_nodes);
    hash_sorted_debug(&mut hasher, "modified_nodes", &diff.modified_nodes);
    hash_sorted_debug(&mut hasher, "removed_node_ids", &diff.removed_node_ids);
    hash_sorted_debug(&mut hasher, "removed_files", &diff.removed_files);
    hash_sorted_debug(&mut hasher, "added_edges", &diff.added_edges);
    hash_sorted_debug(&mut hasher, "removed_edges", &diff.removed_edges);
    hash_sorted_debug(&mut hasher, "deferred_calls", &diff.deferred_calls);
    hash_sorted_debug(&mut hasher, "deferred_uses", &diff.deferred_uses);
    hash_sorted_debug(&mut hasher, "deferred_imports", &diff.deferred_imports);
    hash_sorted_debug(
        &mut hasher,
        "deferred_implements",
        &diff.deferred_implements,
    );
    hash_sorted_debug(&mut hasher, "deferred_inherits", &diff.deferred_inherits);
    hash_sorted_debug(&mut hasher, "deferred_throws", &diff.deferred_throws);
    hash_sorted_debug(&mut hasher, "deferred_annotated", &diff.deferred_annotated);
    hash_sorted_debug(&mut hasher, "deferred_doc_refs", &diff.deferred_doc_refs);
    hasher.finalize().to_hex().to_string()
}

fn dir_disk_usage(dir: &Path) -> (u64, u64, u64) {
    let mut files = 0u64;
    let mut apparent = 0u64;
    let mut allocated = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&current) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                files += 1;
                apparent = apparent.saturating_add(meta.len());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    allocated = allocated.saturating_add(meta.blocks().saturating_mul(512));
                }
                #[cfg(not(unix))]
                {
                    allocated = allocated.saturating_add(meta.len());
                }
            }
        }
    }
    (files, apparent, allocated)
}

fn main() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("expected repository path")?,
    );
    let indexer = IncrementalIndexer::new(&root)?;
    let start = Instant::now();
    let (diff, head) = indexer.run_tree("HEAD", None)?;
    let wall_ms = start.elapsed().as_millis();
    let diff_digest = canonical_diff_digest(&diff);
    let cache_dir = std::env::var_os("GCX_PARSE_CACHE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let (cache_files, cache_apparent_bytes, cache_allocated_bytes) = cache_dir
        .as_deref()
        .map(dir_disk_usage)
        .unwrap_or((0, 0, 0));
    println!(
        "{}",
        serde_json::json!({
            "head": head,
            "files": diff.source_hashes.len(),
            "nodes": diff.added_nodes.len(),
            "edges": diff.added_edges.len(),
            "wall_ms": wall_ms,
            "diff_digest": diff_digest,
            "cache_enabled": cache_dir.is_some(),
            "cache_files": cache_files,
            "cache_apparent_bytes": cache_apparent_bytes,
            "cache_allocated_bytes": cache_allocated_bytes,
            "workers": rayon::current_num_threads(),
            "profile": if cfg!(debug_assertions) { "debug" } else { "release" }
        })
    );
    Ok(())
}
