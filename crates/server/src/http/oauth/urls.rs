//! Every URL the authorization server names itself by.
//!
//! All of them derive from the operator's `--public-url`, never from a
//! request's `Host` header: a client must not be able to make the server
//! describe itself under a name the operator did not choose.

use url::Url;

use crate::http::MCP_PATH;
use crate::http::origin::PublicUrl;

pub(crate) const AUTHORIZE_PATH: &str = "/authorize";
pub(crate) const CALLBACK_PATH: &str = "/auth/steam/callback";
pub(crate) const CONSENT_PATH: &str = "/authorize/consent";
pub(crate) const DECISION_PATH: &str = "/authorize/decision";
pub(crate) const TOKEN_PATH: &str = "/token";
pub(crate) const REGISTER_PATH: &str = "/register";
pub(crate) const REVOKE_PATH: &str = "/revoke";
pub(crate) const PROTECTED_RESOURCE_PATH: &str = "/.well-known/oauth-protected-resource";
pub(crate) const AUTHORIZATION_SERVER_PATH: &str = "/.well-known/oauth-authorization-server";
pub(crate) const OPENID_CONFIGURATION_PATH: &str = "/.well-known/openid-configuration";

/// The public URL cannot carry an OAuth deployment.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "--public-url `{0}` must use https for --auth oauth: tokens and sign-in cookies would \
     otherwise cross the network in the clear. Plain http is accepted only for localhost, \
     127.0.0.1 and [::1]"
)]
pub struct InsecurePublicUrl(pub String);

/// The issuer, the canonical MCP resource and the endpoints below them.
///
/// The public URL is an origin (path prefixes are rejected when it is
/// parsed), so the issuer is that origin and every endpoint sits at a fixed
/// path under it. That keeps discovery to the simplest well-known URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerUrls {
    /// `https://steam.example.com`, without a trailing slash.
    issuer: String,
    /// `https://steam.example.com/mcp`.
    resource: String,
    secure: bool,
}

impl ServerUrls {
    pub fn new(public_url: &PublicUrl) -> Result<Self, InsecurePublicUrl> {
        let origin = public_url.origin();
        let secure = origin.scheme() == "https";
        if !secure && !origin.is_loopback() {
            return Err(InsecurePublicUrl(public_url.to_string()));
        }
        let issuer = public_url.to_string();
        Ok(ServerUrls {
            resource: format!("{issuer}{MCP_PATH}"),
            issuer,
            secure,
        })
    }

    /// The issuer identifier: the public URL's origin.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// The canonical URI of the MCP endpoint, which is the audience of
    /// every token this server issues.
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// Whether the public URL is https (as opposed to http on loopback).
    pub fn is_secure(&self) -> bool {
        self.secure
    }

    /// The absolute URL of a path on this server.
    pub fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.issuer)
    }

    /// Where the protected resource metadata lives, as named in the
    /// `WWW-Authenticate` challenge.
    pub fn resource_metadata(&self) -> String {
        format!("{}{PROTECTED_RESOURCE_PATH}{MCP_PATH}", self.issuer)
    }

    /// Whether a client's `resource` parameter names this server's MCP
    /// endpoint. Nothing is ignored but one trailing slash.
    pub fn is_resource(&self, candidate: &str) -> bool {
        candidate == self.resource
            || candidate
                .strip_suffix('/')
                .is_some_and(|trimmed| trimmed == self.resource)
    }

    /// The OpenID realm Steam shows the user: the issuer origin.
    pub(crate) fn realm(&self) -> Url {
        self.parsed(&self.issuer)
    }

    /// The OpenID `return_to` for one pending authorization.
    pub(crate) fn steam_callback(&self, transaction_id: &str) -> Url {
        let mut url = self.parsed(&self.endpoint(CALLBACK_PATH));
        url.query_pairs_mut().append_pair("tx", transaction_id);
        url
    }

    /// The path the browser is sent to for the consent page.
    pub(crate) fn consent_location(transaction_id: &str) -> String {
        // Relative on purpose: the browser stays on whatever host it used.
        let query: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("tx", transaction_id)
            .finish();
        format!("{CONSENT_PATH}?{query}")
    }

    fn parsed(&self, text: &str) -> Url {
        // `issuer` came out of `PublicUrl`'s own parser (scheme, host and
        // port only), so it is a valid absolute URL by construction.
        Url::parse(text).expect("URLs built from the validated public URL parse")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(public: &str) -> ServerUrls {
        ServerUrls::new(&public.parse().expect("public url")).expect("urls")
    }

    #[test]
    fn everything_derives_from_the_public_url() {
        let urls = urls("https://steam.example.com");
        assert_eq!(urls.issuer(), "https://steam.example.com");
        assert_eq!(urls.resource(), "https://steam.example.com/mcp");
        assert!(urls.is_secure());
        assert_eq!(urls.endpoint(TOKEN_PATH), "https://steam.example.com/token");
        assert_eq!(
            urls.resource_metadata(),
            "https://steam.example.com/.well-known/oauth-protected-resource/mcp"
        );
        assert_eq!(urls.realm().as_str(), "https://steam.example.com/");
        assert_eq!(
            urls.steam_callback("abc_-123").as_str(),
            "https://steam.example.com/auth/steam/callback?tx=abc_-123"
        );
        assert_eq!(
            ServerUrls::consent_location("abc_-123"),
            "/authorize/consent?tx=abc_-123"
        );
    }

    #[test]
    fn the_canonical_form_drops_default_ports_and_upper_case() {
        let urls = urls("HTTPS://Steam.Example.com:443/");
        assert_eq!(urls.issuer(), "https://steam.example.com");
        let with_port = self::urls("https://steam.example.com:8443");
        assert_eq!(with_port.resource(), "https://steam.example.com:8443/mcp");
    }

    #[test]
    fn plain_http_is_for_loopback_only() {
        for local in [
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            let urls = urls(local);
            assert!(!urls.is_secure(), "{local}");
            assert_eq!(urls.issuer(), local);
        }
        for exposed in [
            "http://steam.example.com",
            "http://192.168.1.20:8080",
            "http://localhost.example.com",
            "http://127.0.0.1.example.com",
        ] {
            let error = ServerUrls::new(&exposed.parse().expect("public url")).expect_err(exposed);
            assert!(error.to_string().contains("must use https"), "{error}");
        }
    }

    #[test]
    fn path_prefixes_are_rejected_when_the_public_url_is_parsed() {
        for prefixed in [
            "https://example.com/steam",
            "https://example.com/steam/",
            "https://example.com/mcp",
            "https://example.com/?x=1",
        ] {
            let error = prefixed.parse::<PublicUrl>().expect_err(prefixed);
            assert!(error.to_string().contains("no path"), "{error}");
        }
    }

    #[test]
    fn resource_matching_ignores_only_a_trailing_slash() {
        let urls = urls("https://steam.example.com");
        assert!(urls.is_resource("https://steam.example.com/mcp"));
        assert!(urls.is_resource("https://steam.example.com/mcp/"));
        for other in [
            "https://steam.example.com",
            "https://steam.example.com/",
            "https://steam.example.com/mcp//",
            "https://steam.example.com/mcp?x=1",
            "https://steam.example.com/mcp#x",
            "https://steam.example.com/MCP",
            "http://steam.example.com/mcp",
            "https://steam.example.com:8443/mcp",
            "https://evil.example/mcp",
            "https://steam.example.com.evil.example/mcp",
            "https://steam.example.com/mcp/extra",
            "",
        ] {
            assert!(!urls.is_resource(other), "{other:?}");
        }
    }
}
