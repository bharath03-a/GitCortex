use std::{path::Path, time::Instant};

use gitcortex_store::kuzu::{KuzuGraphStore, ReclaimOutcome};

use super::storage::format_bytes;

/// Compact the graph store if it has grown a lot. The caller must have closed the
/// store and recorded its index work, which a failure here does not affect.
pub fn run(repo_root: &Path) {
    let start = Instant::now();
    match KuzuGraphStore::reclaim_if_grown(repo_root, || {
        eprintln!("gcx  compacting graph store…");
    }) {
        Ok(ReclaimOutcome::Reclaimed(report)) => eprintln!(
            "gcx  compacted graph store: {} -> {}  ({}ms)",
            format_bytes(report.before),
            format_bytes(report.after),
            start.elapsed().as_millis()
        ),
        Ok(ReclaimOutcome::Skipped(reason)) => {
            tracing::debug!(?reason, "graph store not compacted");
        }
        Err(err) => eprintln!("gcx  graph store not compacted: {err}"),
    }
}
