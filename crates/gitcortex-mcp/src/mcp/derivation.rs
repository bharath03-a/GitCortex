//! Graphs built by an older extractor (`INDEX_DERIVATION_VERSION`).
use gitcortex_core::{error::Result, store::GraphStore};

use super::readiness::IndexReadiness;

/// `reason` of a `degraded` readiness for an outdated graph.
pub const OUTDATED: &str = "index_derivation_outdated";

pub(crate) const CHECKOUT_ACTION: &str = "The graph was built by an older gcx extractor and can hold wrong edges. Run gcx init on this checkout to rebuild it, then retry.";
pub(crate) const COMMIT_ACTION: &str = "The graph was built by an older gcx extractor and can hold wrong edges. Rebuild it with gcx index --branch or --commit (gcx init for the checkout), then retry.";
pub(crate) const WARNING: &str = "The graph was built by an older gcx extractor and can hold wrong edges. Results may be incomplete or wrong; run gcx init to rebuild.";

/// Whether `key` was indexed by an older extractor and needs a full rebuild.
pub(crate) fn outdated(store: &dyn GraphStore, key: &str) -> Result<bool> {
    store
        .index_derivation_version(key)
        .map(|recorded| !gitcortex_indexer::is_derivation_current(recorded))
}

/// Whether `readiness` reports an outdated graph.
pub fn is_outdated(readiness: &IndexReadiness) -> bool {
    readiness.reason == Some(OUTDATED)
}
