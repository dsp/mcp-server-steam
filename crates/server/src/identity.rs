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
//!
//! The configured user may be a custom URL name that Steam has to turn
//! into an id. When that lookup cannot be made at startup (no network
//! yet), the server starts with a [`PendingUser`] and requests have no
//! user until the lookup succeeds.

use std::sync::{Arc, OnceLock};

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

/// The configured account while Steam has not yet said which id its
/// custom URL name stands for. Clones share the answer.
#[derive(Debug, Clone, Default)]
pub struct PendingUser(Arc<OnceLock<SteamId>>);

impl PendingUser {
    pub fn new() -> Self {
        PendingUser::default()
    }

    /// Records the account. The first answer stays.
    pub fn set(&self, user: SteamId) {
        let _ = self.0.set(user);
    }

    /// The account, once it is known.
    pub fn get(&self) -> Option<SteamId> {
        self.0.get().copied()
    }
}

impl PartialEq for PendingUser {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PendingUser {}

/// Resolves the acting user of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    fallback: Fallback,
}

/// Who acts when a request carries no [`AuthedUser`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fallback {
    /// Nobody: the request fails.
    Nobody,
    User(SteamId),
    /// The configured user, as soon as it is known; nobody until then.
    Pending(PendingUser),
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
            fallback: Fallback::User(user),
        }
    }

    /// Like [`Identity::single_user`] for an account that is still being
    /// looked up: requests fail with [`NoUser`] until it is known.
    pub fn single_user_once_known(user: PendingUser) -> Self {
        Identity {
            fallback: Fallback::Pending(user),
        }
    }

    /// Only requests carrying an [`AuthedUser`] have a user. For every
    /// auth mode that authenticates requests.
    pub fn authenticated_only() -> Self {
        Identity {
            fallback: Fallback::Nobody,
        }
    }

    /// The user a request acts as, from the rmcp request context's
    /// extensions.
    pub fn resolve(&self, extensions: &Extensions) -> Result<SteamId, NoUser> {
        extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<AuthedUser>())
            .map(|user| user.steam_id)
            .or_else(|| match &self.fallback {
                Fallback::Nobody => None,
                Fallback::User(user) => Some(*user),
                Fallback::Pending(user) => user.get(),
            })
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
    fn a_pending_user_acts_only_once_known() {
        let pending = PendingUser::new();
        let identity = Identity::single_user_once_known(pending.clone());
        assert_eq!(identity.resolve(&Extensions::new()), Err(NoUser));
        assert_eq!(identity.resolve(&http_extensions(None)), Err(NoUser));
        pending.set(user(4));
        assert_eq!(identity.resolve(&Extensions::new()), Ok(user(4)));
        // The first answer stays.
        pending.set(user(5));
        assert_eq!(pending.get(), Some(user(4)));
        assert_eq!(identity.resolve(&Extensions::new()), Ok(user(4)));
        assert_eq!(identity, Identity::single_user_once_known(pending));
        assert_ne!(
            identity,
            Identity::single_user_once_known(PendingUser::new())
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
