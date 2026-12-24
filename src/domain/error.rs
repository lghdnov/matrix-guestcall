//! Domain errors shared by domain types.

use thiserror::Error;

/// Errors produced when constructing domain values.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DomainError {
    /// A domain identifier does not satisfy its shape invariant.
    #[error("invalid {kind}")]
    InvalidId { kind: &'static str },
    /// A guest localpart does not match `guest_<16 lowercase hex chars>`.
    #[error("invalid guest localpart")]
    InvalidLocalpart,
    /// A token does not satisfy its shape invariant.
    #[error("invalid token")]
    InvalidToken,
}
