//! Error types for `supercode-core`.

use std::path::PathBuf;

/// Result alias for `supercode-core`.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors returned during session discovery, parsing, serialization, or saving.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse {harness} transcript: {message}")]
    Parse {
        harness: &'static str,
        message: String,
    },

    #[error("failed to serialize {harness} transcript: {message}")]
    Serialize {
        harness: &'static str,
        message: String,
    },

    #[error("SQLite error in {harness} store: {source}")]
    Sqlite {
        harness: &'static str,
        #[source]
        source: rusqlite::Error,
    },

    #[error("{harness} external command failed: {message}")]
    ExternalCommand {
        harness: &'static str,
        message: String,
    },

    #[error("session not found: {0}")]
    NotFound(String),

    #[error("ambiguous session prefix '{prefix}': matched {count} sessions")]
    AmbiguousPrefix { prefix: String, count: usize },

    #[error("unknown harness: {0}")]
    UnknownHarness(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),
}
