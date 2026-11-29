//! Who a request acts as.
//!
//! The protocol is stateless, so the acting Steam user is decided per
//! request and never remembered on a connection:
//!
//! - HTTP: the auth middleware (see [`crate::http::auth`]) validates the
//!   credentials and puts an [`AuthedUser`] into the request extensions.
//!   rmcp hands the request's `http::request::Parts` to the handler, where
//!   [`Identity::resolve`] finds it.
//! - stdio, and HTTP without authentication: there is nothing to
//!   authenticate, so the one configured user acts.
//!
//! Falling back to the configured user is a property of the auth mode, not
//! of the transport: with real authentication a request without an
//! [`AuthedUser`] is a bug in the middleware stack and must fail closed
//! rather than act as somebody.

use rmcp::model::Extensions;
use steam_mcp_core::SteamId;

/// The authenticated user of one HTTP request.
///
/// Inserted into the request extensions by the auth middleware. Only the
/// middleware may create it: tools trust it without further checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthedUser {
    pub steam_id: SteamId,
}

/// Resolves the acting user of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    fallback: Option<SteamId>,
}

/// No user could be determined for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("no Steam user is bound to this request")]
pub struct NoUser;

impl Identity {
    /// Every request without an [`AuthedUser`] acts as `user`. For stdio
    /// and for HTTP with authentication switched off.
    pub fn single_user(user: SteamId) -> Self {
        Identity {
            fallback: Some(user),
        }
    }

    /// Only requests carrying an [`AuthedUser`] have a user. For every
    /// auth mode that authenticates requests.
    pub fn authenticated_only() -> Self {
        Identity { fallback: None }
    }

    /// The user a request acts as, from the rmcp request context's
    /// extensions.
    pub fn resolve(&self, extensions: &Extensions) -> Result<SteamId, NoUser> {
        extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<AuthedUser>())
            .map(|user| user.steam_id)
            .or(self.fallback)
            .ok_or(NoUser)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(n: u64) -> SteamId {
        SteamId::new(76_561_197_960_265_728 + n).expect("valid id")
    }

    fn http_extensions(authed: Option<SteamId>) -> Extensions {
        let (mut parts, ()) = http::Request::new(()).into_parts();
        if let Some(steam_id) = authed {
            parts.extensions.insert(AuthedUser { steam_id });
        }
        let mut extensions = Extensions::new();
        extensions.insert(parts);
        extensions
    }

    #[test]
    fn single_user_acts_without_authentication() {
        let identity = Identity::single_user(user(1));
        assert_eq!(identity.resolve(&Extensions::new()), Ok(user(1)));
        assert_eq!(identity.resolve(&http_extensions(None)), Ok(user(1)));
    }

    #[test]
    fn authenticated_user_wins_over_the_fallback() {
        let identity = Identity::single_user(user(1));
        assert_eq!(
            identity.resolve(&http_extensions(Some(user(2)))),
            Ok(user(2))
        );
    }

    #[test]
    fn authenticated_only_fails_closed() {
        let identity = Identity::authenticated_only();
        assert_eq!(identity.resolve(&Extensions::new()), Err(NoUser));
        assert_eq!(identity.resolve(&http_extensions(None)), Err(NoUser));
        assert_eq!(
            identity.resolve(&http_extensions(Some(user(3)))),
            Ok(user(3))
        );
    }
}
