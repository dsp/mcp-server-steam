//! Who may sign in.

use std::collections::BTreeSet;
use std::sync::Arc;

use steam_mcp_core::SteamId;

/// The sign-in policy of an `oauth` deployment.
///
/// There is no default: a deployment is either open to every Steam account
/// or restricted to a non-empty list, and the operator has to say which.
/// The policy is checked when a user signs in, when a code is exchanged,
/// when a token is refreshed and on every MCP request, so narrowing the
/// list and restarting locks a removed account out at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginPolicy(Kind);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Public,
    AllowList(Arc<BTreeSet<SteamId>>),
}

impl LoginPolicy {
    /// Anyone with a Steam account may sign in and gets their own data.
    pub fn public() -> Self {
        LoginPolicy(Kind::Public)
    }

    /// Only the listed accounts may sign in. `None` when the list is
    /// empty: a private server nobody can use is a configuration mistake,
    /// and an empty list must never be read as "no restriction".
    pub fn allow_list(ids: impl IntoIterator<Item = SteamId>) -> Option<Self> {
        let ids: BTreeSet<SteamId> = ids.into_iter().collect();
        (!ids.is_empty()).then(|| LoginPolicy(Kind::AllowList(Arc::new(ids))))
    }

    pub fn allows(&self, user: SteamId) -> bool {
        match &self.0 {
            Kind::Public => true,
            Kind::AllowList(ids) => ids.contains(&user),
        }
    }

    pub fn is_public(&self) -> bool {
        matches!(self.0, Kind::Public)
    }

    /// How many accounts are listed; `None` for a public deployment.
    pub fn allowed_accounts(&self) -> Option<usize> {
        match &self.0 {
            Kind::Public => None,
            Kind::AllowList(ids) => Some(ids.len()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(n: u64) -> SteamId {
        SteamId::new(76_561_197_960_265_728 + n).expect("valid id")
    }

    #[test]
    fn public_allows_everyone() {
        let policy = LoginPolicy::public();
        assert!(policy.is_public());
        assert!(policy.allows(user(1)));
        assert_eq!(policy.allowed_accounts(), None);
    }

    #[test]
    fn allow_list_allows_only_its_members() {
        let policy = LoginPolicy::allow_list([user(1), user(2), user(1)]).expect("policy");
        assert!(!policy.is_public());
        assert_eq!(policy.allowed_accounts(), Some(2));
        assert!(policy.allows(user(1)));
        assert!(policy.allows(user(2)));
        assert!(!policy.allows(user(3)));
    }

    #[test]
    fn an_empty_allow_list_is_not_a_policy() {
        assert_eq!(LoginPolicy::allow_list([]), None);
    }
}
