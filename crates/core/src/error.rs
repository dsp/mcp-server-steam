//! Error type shared by every port.

use std::time::Duration;

/// Result alias used across the workspace.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors a port or the advisor can return.
///
/// Variants are chosen by what the caller can do about them, because the MCP
/// layer turns each into an actionable tool error for the model.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The Steam profile, or its "game details" section, is not public, so
    /// the Web API returned nothing for it.
    #[error("the Steam profile or its game details are private")]
    PrivateProfile,

    /// The thing asked for does not exist (unknown app id, vanity name, memory id).
    #[error("not found: {0}")]
    NotFound(String),

    /// The caller passed something that can never work.
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// A capability needs configuration that is absent (for example no
    /// `STEAM_API_KEY`, or no IsThereAnyDeal key for price history).
    #[error("not configured: {0}")]
    NotConfigured(String),

    /// The upstream rejected our credentials (bad or revoked API key).
    #[error("upstream rejected the configured credentials: {0}")]
    Unauthorized(String),

    /// The upstream asked us to slow down.
    #[error("rate limited by {service}")]
    RateLimited {
        service: &'static str,
        retry_after: Option<Duration>,
    },

    /// The upstream failed or answered with something we could not use.
    #[error("{service} request failed: {message}")]
    Upstream {
        service: &'static str,
        status: Option<u16>,
        message: String,
    },

    /// Local persistence failed.
    #[error("storage error: {0}")]
    Storage(String),

    /// The operation was cancelled by the client.
    #[error("cancelled")]
    Cancelled,
}

impl Error {
    /// True when retrying the same call later may succeed.
    pub fn is_transient(&self) -> bool {
        matches!(self, Error::RateLimited { .. } | Error::Upstream { .. })
    }
}
