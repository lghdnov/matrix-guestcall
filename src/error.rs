//! Application-level error type shared by the HTTP layer.

use thiserror::Error;

/// Top-level error returned from HTTP handlers.
#[derive(Debug, Error)]
pub enum AppError {
    /// The requested resource does not exist.
    #[error("not found")]
    NotFound,
    /// An unexpected internal failure occurred.
    #[error("internal server error")]
    Internal,
}
