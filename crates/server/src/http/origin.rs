//! Origin checking: keeping other websites' scripts away from the server.
//!
//! A browser attaches `Origin` to cross-site requests, and a page on any
//! website can make the user's browser send requests to a server on
//! `localhost` or on the user's network. Bearer tokens do not help when
//! there are none (`--auth none`), and the Host allow-list only stops DNS
//! rebinding. So a request that *has* an `Origin` must come from an origin
//! the operator allowed, or from the server's own public URL.
//!
//! Requests without `Origin` pass: that is every non-browser MCP client,
//! and a browser cannot be made to omit the header on a cross-site POST.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http::{StatusCode, Uri, header};

/// A web origin: scheme, host and port (RFC 6454).
///
/// The port is always explicit after parsing, so `https://example.com` and
/// `https://example.com:443` are the same origin.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Origin {
    scheme: String,
    host: String,
    port: u16,
}

/// Why a string is not an origin.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OriginError {
    #[error("not a URL")]
    NotAUrl,
    #[error("the scheme must be http or https")]
    Scheme,
    #[error("the host is missing")]
    Host,
    #[error("user names and passwords are not allowed")]
    UserInfo,
    #[error("only scheme, host and port are allowed, no path or query")]
    Path,
}

impl Origin {
    fn from_uri(uri: &Uri) -> Result<Self, OriginError> {
        let scheme = uri.scheme_str().ok_or(OriginError::Scheme)?;
        let default_port = match scheme {
            "http" => 80,
            "https" => 443,
            _ => return Err(OriginError::Scheme),
        };
        let authority = uri.authority().ok_or(OriginError::Host)?;
        if authority.as_str().contains('@') {
            return Err(OriginError::UserInfo);
        }
        if authority.host().is_empty() {
            return Err(OriginError::Host);
        }
        if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
            return Err(OriginError::Path);
        }
        Ok(Origin {
            scheme: scheme.to_owned(),
            host: authority.host().to_ascii_lowercase(),
            port: authority.port_u16().unwrap_or(default_port),
        })
    }

    /// The host, lower case; IPv6 literals keep their brackets.
    pub fn host(&self) -> &str {
        &self.host
    }

    fn has_default_port(&self) -> bool {
        matches!(
            (self.scheme.as_str(), self.port),
            ("http", 80) | ("https", 443)
        )
    }
}

impl FromStr for Origin {
    type Err = OriginError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let uri: Uri = text.trim().parse().map_err(|_| OriginError::NotAUrl)?;
        Origin::from_uri(&uri)
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://{}", self.scheme, self.host)?;
        if !self.has_default_port() {
            write!(f, ":{}", self.port)?;
        }
        Ok(())
    }
}

/// The URL clients use to reach this server, e.g. `https://steam.example.com`.
///
/// It is an origin: the MCP endpoint is always `/mcp` below it. Knowing it
/// lets the server accept its own host name in `Host` and its own origin in
/// `Origin` when it runs behind a reverse proxy or tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicUrl {
    origin: Origin,
    /// Whether the URL spelled out a port, which decides how strictly the
    /// `Host` header is matched.
    explicit_port: bool,
}

impl PublicUrl {
    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// The `Host` value clients send: the host, plus the port when the URL
    /// names one. Without a port any port is accepted, because proxies
    /// differ in whether they forward one.
    pub fn host_header(&self) -> String {
        if self.explicit_port {
            format!("{}:{}", self.origin.host, self.origin.port)
        } else {
            self.origin.host.clone()
        }
    }
}

impl FromStr for PublicUrl {
    type Err = OriginError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let uri: Uri = text.trim().parse().map_err(|_| OriginError::NotAUrl)?;
        let origin = Origin::from_uri(&uri)?;
        let explicit_port = uri.authority().is_some_and(|a| a.port_u16().is_some());
        Ok(PublicUrl {
            origin,
            explicit_port,
        })
    }
}

impl fmt::Display for PublicUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.origin.fmt(f)
    }
}

/// The origins browsers may call from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OriginPolicy {
    allowed: Vec<Origin>,
}

impl OriginPolicy {
    pub(crate) fn new(public_url: Option<&PublicUrl>, allowed: &[Origin]) -> Self {
        let mut all: Vec<Origin> = allowed.to_vec();
        all.extend(public_url.map(|url| url.origin().clone()));
        OriginPolicy { allowed: all }
    }

    /// Whether a request with this `Origin` header (or none) may proceed.
    fn permits(&self, origin: Option<&http::HeaderValue>) -> bool {
        let Some(value) = origin else {
            return true;
        };
        // `Origin: null` (sandboxed frames, file:// pages) and anything
        // unparsable is never on the list.
        value
            .to_str()
            .ok()
            .and_then(|text| text.parse::<Origin>().ok())
            .is_some_and(|origin| self.allowed.contains(&origin))
    }
}

/// Middleware: rejects requests from origins that are not allowed.
pub(crate) async fn check_origin(
    State(policy): State<Arc<OriginPolicy>>,
    request: Request,
    next: Next,
) -> Response {
    if policy.permits(request.headers().get(header::ORIGIN)) {
        return next.run(request).await;
    }
    tracing::warn!(
        origin = ?request.headers().get(header::ORIGIN),
        "rejected a request from an origin that is not allowed"
    );
    (
        StatusCode::FORBIDDEN,
        "Forbidden: this Origin is not allowed. The operator can allow it with --allowed-origin.",
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(text: &str) -> Origin {
        text.parse().expect("origin")
    }

    #[test]
    fn default_ports_are_filled_in() {
        assert_eq!(origin("https://claude.ai"), origin("https://claude.ai:443"));
        assert_eq!(origin("http://LOCALHOST"), origin("http://localhost:80/"));
        assert_ne!(origin("http://localhost"), origin("http://localhost:6274"));
        assert_ne!(origin("http://claude.ai"), origin("https://claude.ai"));
        assert_eq!(
            origin("https://claude.ai:443").to_string(),
            "https://claude.ai"
        );
        assert_eq!(
            origin("http://localhost:6274").to_string(),
            "http://localhost:6274"
        );
        assert_eq!(origin("http://[::1]:8080").host(), "[::1]");
    }

    #[test]
    fn rejects_what_is_not_an_origin() {
        let cases = [
            ("claude.ai", OriginError::Scheme),
            ("ftp://claude.ai", OriginError::Scheme),
            ("https://claude.ai/chat", OriginError::Path),
            ("https://claude.ai/?q=1", OriginError::Path),
            ("https://user:pw@claude.ai", OriginError::UserInfo),
            ("null", OriginError::Scheme),
            ("https://exa mple.com", OriginError::NotAUrl),
            ("", OriginError::NotAUrl),
        ];
        for (text, expected) in cases {
            assert_eq!(text.parse::<Origin>(), Err(expected), "{text:?}");
        }
    }

    #[test]
    fn public_url_host_header_follows_the_port() {
        let plain: PublicUrl = "https://steam.example.com".parse().expect("url");
        assert_eq!(plain.host_header(), "steam.example.com");
        assert_eq!(plain.to_string(), "https://steam.example.com");
        let with_port: PublicUrl = "http://steam.example.com:8443/".parse().expect("url");
        assert_eq!(with_port.host_header(), "steam.example.com:8443");
        assert!(
            "https://steam.example.com/mcp"
                .parse::<PublicUrl>()
                .is_err()
        );
    }

    #[test]
    fn policy_passes_no_origin_and_listed_origins_only() {
        let public: PublicUrl = "https://steam.example.com".parse().expect("url");
        let policy = OriginPolicy::new(Some(&public), &[origin("https://claude.ai")]);
        let header = |text: &str| http::HeaderValue::from_str(text).expect("header");
        assert!(policy.permits(None));
        assert!(policy.permits(Some(&header("https://claude.ai"))));
        assert!(policy.permits(Some(&header("https://steam.example.com:443"))));
        assert!(!policy.permits(Some(&header("https://evil.example"))));
        assert!(!policy.permits(Some(&header("http://claude.ai"))));
        assert!(!policy.permits(Some(&header("null"))));
        assert!(!policy.permits(Some(&header("not an origin"))));
        assert!(!OriginPolicy::default().permits(Some(&header("http://localhost:8080"))));
    }
}
