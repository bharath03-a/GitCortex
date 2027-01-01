pub mod differ;
pub mod indexer;
pub mod parser;

pub use go_modules::is_go_module_file;
pub use indexer::IncrementalIndexer;

/// Bump by hand whenever unchanged source would extract to different nodes or edges.
pub const INDEX_DERIVATION_VERSION: u32 = 5;

/// Whether a graph recorded under `recorded` needs no rebuild; unrecorded
/// graphs come from gcx 0.8.1 or earlier.
pub fn is_derivation_current(recorded: Option<u32>) -> bool {
    recorded.is_some_and(|version| version >= INDEX_DERIVATION_VERSION)
}

mod go_modules;
mod parse_cache;
mod rust_crates;
mod tree_source;
