//! Error types for Pith.

use std::path::PathBuf;

use crate::codemap::CodemapError;
use crate::filter::FilterError;
use crate::output::OutputError;
use crate::walker::WalkError;

/// Top-level error type for Pith operations.
#[derive(Debug, thiserror::Error)]
pub enum PithError {
    #[error("path not found: {0}")]
    PathNotFound(PathBuf),

    #[error("permission denied: {0}")]
    PermissionDenied(PathBuf),

    #[error("no supported files found in {0}")]
    NoFilesFound(PathBuf),

    #[error("invalid select pattern '{pattern}': {message}")]
    InvalidPattern { pattern: String, message: String },

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("walk error: {0}")]
    Walk(#[source] WalkError),

    #[error("filter error: {0}")]
    Filter(#[from] FilterError),

    #[error("codemap error: {0}")]
    Codemap(#[from] CodemapError),

    #[error("output error: {0}")]
    Output(#[from] OutputError),
}

impl From<WalkError> for PithError {
    fn from(error: WalkError) -> Self {
        match error {
            WalkError::NotFound { path } => PithError::PathNotFound(path),
            WalkError::PermissionDenied { path } => PithError::PermissionDenied(path),
            other => PithError::Walk(other),
        }
    }
}

/// Map an error to its exit code.
///
/// 2 is for invalid arguments, as in clap.
pub fn exit_code(error: &PithError) -> i32 {
    match error {
        PithError::PathNotFound(_) => 3,
        PithError::PermissionDenied(_) => 4,
        PithError::NoFilesFound(_) => 5,
        PithError::InvalidPattern { .. } => 2,
        PithError::Io(_) => 1,
        PithError::Walk(_) => 1,
        PithError::Filter(_) => 1,
        PithError::Codemap(_) => 1,
        PithError::Output(_) => 1,
    }
}
