pub mod differ;
pub mod indexer;
pub mod parser;

pub use indexer::IncrementalIndexer;

mod go_modules;
mod tree_source;
