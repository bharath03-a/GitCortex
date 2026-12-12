//! Compare tree extraction runs without a graph database or editor client.
use gitcortex_indexer::IncrementalIndexer;
use std::{error::Error, path::PathBuf, time::Instant};

fn main() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("expected repository path")?,
    );
    let indexer = IncrementalIndexer::new(&root)?;
    let start = Instant::now();
    let (diff, head) = indexer.run_tree("HEAD", None)?;
    println!(
        "{}",
        serde_json::json!({
            "head": head,
            "files": diff.source_hashes.len(),
            "nodes": diff.added_nodes.len(),
            "edges": diff.added_edges.len(),
            "wall_ms": start.elapsed().as_millis()
        })
    );
    Ok(())
}
