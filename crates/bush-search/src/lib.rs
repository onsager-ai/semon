//! Derived, scope-isolated full-text search for native session transcripts.

pub mod indexer;
pub mod query;
pub mod schema;
pub mod text;
pub mod transcripts;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
