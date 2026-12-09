//! Derived, scope-isolated full-text search for native transcripts and fleet knowledge.

pub mod indexer;
pub mod kb;
pub mod memory;
pub mod owner_log;
pub mod query;
pub mod schema;
mod source;
pub mod text;
pub mod transcripts;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
