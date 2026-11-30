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
    /// `STEAM_API_KEY`, or no IsThereAnyDeal key for price history). The
    /// text says what is missing and, where there is one, the setting
    /// that provides it.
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

/// What is missing on a server without a Steam Web API key, and how to
/// fix it. The text is read by the user, so it names the setting and
/// where a key comes from.
pub const NO_STEAM_API_KEY: &str = "no Steam Web API key is set, so the library, play history and wishlist cannot be read; set STEAM_API_KEY to a key from https://steamcommunity.com/dev/apikey and restart the server";

impl Error {
    /// What every lookup of account data fails with on a server without
    /// a Steam Web API key (see [`NO_STEAM_API_KEY`]).
    pub fn no_steam_api_key() -> Error {
        Error::NotConfigured(NO_STEAM_API_KEY.to_owned())
    }

    /// True for [`Error::no_steam_api_key`].
    pub fn is_missing_steam_api_key(&self) -> bool {
        matches!(self, Error::NotConfigured(what) if what == NO_STEAM_API_KEY)
    }

    /// True when retrying the same call later may succeed.
    pub fn is_transient(&self) -> bool {
        matches!(self, Error::RateLimited { .. } | Error::Upstream { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_steam_key_names_the_setting_and_where_to_get_a_key() {
        let error = Error::no_steam_api_key();
        assert!(error.is_missing_steam_api_key());
        let text = error.to_string();
        assert!(text.contains("STEAM_API_KEY"), "{text}");
        assert!(
            text.contains("https://steamcommunity.com/dev/apikey"),
            "{text}"
        );
        assert!(!Error::NotConfigured("ITAD_API_KEY".into()).is_missing_steam_api_key());
        assert!(!error.is_transient());
    }
}
