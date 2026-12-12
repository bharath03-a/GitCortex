pub mod differ;
pub mod indexer;
pub mod parser;

pub use indexer::IncrementalIndexer;

mod parse_cache;
mod tree_source;
