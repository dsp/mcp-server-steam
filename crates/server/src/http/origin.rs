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
//!
//! An origin that is allowed is, by that, a browser application that is
//! meant to use the server. A browser only lets such a script read
//! responses that say so, and first asks permission with a preflight that
//! carries no credentials. So for allowed origins, and only for them, the
//! preflight is answered here, before authentication, and every response
//! (errors and `401` challenges included) names the origin. The origin is
//! always spelled out, never `*`.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http::{HeaderValue, Method, StatusCode, Uri, header};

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

    /// The scheme: `http` or `https`.
    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    /// The host, lower case; IPv6 literals keep their brackets.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Whether the host is this machine itself: `localhost` or a loopback
    /// address literal. A name that merely resolves to loopback is not.
    pub fn is_loopback(&self) -> bool {
        let host = self.host.as_str();
        let literal = host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or(host);
        host == "localhost"
            || literal
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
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
        let explicit_port =
            uri.authority().is_some_and(|a| a.port_u16().is_some()) && !origin.has_default_port();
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

/// What a script on an allowed origin may send to `/mcp`.
const CORS_ALLOW_METHODS: &str = "POST, OPTIONS";
/// The request headers of the 2026-07-28 HTTP transport, plus the ones
/// older clients still send (the server ignores those, but a preflight
/// that refuses them would stop the request).
const CORS_ALLOW_HEADERS: &str = "content-type, authorization, accept, mcp-protocol-version, \
                                  mcp-method, mcp-name, mcp-session-id, last-event-id";
/// Response headers a script may read: the challenge that starts sign-in.
const CORS_EXPOSE_HEADERS: &str = "www-authenticate";
/// How long a browser may remember a preflight answer, in seconds.
const CORS_MAX_AGE: &str = "600";

/// Longest piece of a request header that is written to the log.
const MAX_LOGGED_HEADER_CHARS: usize = 200;

/// A header value for the log: lossy, without control characters, and cut
/// short. Rejected headers are attacker-chosen and arrive before
/// authentication, so they must not be able to flood or forge log lines.
pub(crate) fn loggable(value: &HeaderValue) -> String {
    let text = String::from_utf8_lossy(value.as_bytes());
    let mut shown: String = text
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_LOGGED_HEADER_CHARS)
        .collect();
    if text.chars().count() > MAX_LOGGED_HEADER_CHARS {
        shown.push('\u{2026}');
    }
    shown
}

fn add_cors(response: &mut Response, origin: &HeaderValue) {
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
    headers.append(header::VARY, HeaderValue::from_static("origin"));
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(CORS_EXPOSE_HEADERS),
    );
}

/// Middleware: rejects requests from origins that are not allowed, and
/// speaks CORS with the ones that are.
pub(crate) async fn check_origin(
    State(policy): State<Arc<OriginPolicy>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(origin) = request.headers().get(header::ORIGIN).cloned() else {
        return next.run(request).await;
    };
    if !policy.permits(Some(&origin)) {
        // At debug: any page on the web can make a browser send these.
        tracing::debug!(
            origin = %loggable(&origin),
            "rejected a request from an origin that is not allowed"
        );
        return (
            StatusCode::FORBIDDEN,
            "Forbidden: this Origin is not allowed. The operator can allow it with \
             --allowed-origin.",
        )
            .into_response();
    }
    // A preflight asks whether the real request may be sent. It carries
    // no credentials by design, so it is answered before authentication.
    let preflight = request.method() == Method::OPTIONS
        && request
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    let mut response = if preflight {
        (
            StatusCode::NO_CONTENT,
            [
                (header::ACCESS_CONTROL_ALLOW_METHODS, CORS_ALLOW_METHODS),
                (header::ACCESS_CONTROL_ALLOW_HEADERS, CORS_ALLOW_HEADERS),
                (header::ACCESS_CONTROL_MAX_AGE, CORS_MAX_AGE),
            ],
        )
            .into_response()
    } else {
        next.run(request).await
    };
    add_cors(&mut response, &origin);
    response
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

    #[test]
    fn loopback_is_recognised_by_name_and_literal_only() {
        for local in [
            "http://localhost:8080",
            "http://LOCALHOST",
            "http://127.0.0.1:1",
            "http://127.8.9.10",
            "http://[::1]:8080",
        ] {
            assert!(origin(local).is_loopback(), "{local}");
        }
        for remote in [
            "https://steam.example.com",
            "http://localhost.example.com",
            "http://127.0.0.1.example.com",
            "http://192.168.1.20",
            "http://0.0.0.0",
            "http://[::]",
            "http://[2001:db8::1]",
        ] {
            assert!(!origin(remote).is_loopback(), "{remote}");
        }
        assert_eq!(origin("HTTPS://Example.com").scheme(), "https");
    }

    #[test]
    fn logged_header_values_are_short_and_single_line() {
        let header = |bytes: &[u8]| http::HeaderValue::from_bytes(bytes).expect("header");
        assert_eq!(
            loggable(&header(b"https://evil.example")),
            "https://evil.example"
        );
        let huge = "x".repeat(200_000);
        let shown = loggable(&header(huge.as_bytes()));
        assert_eq!(shown.chars().count(), MAX_LOGGED_HEADER_CHARS + 1);
        assert!(shown.ends_with('\u{2026}'));
        // Tabs are the only control characters a header value can carry,
        // and bytes that are not UTF-8 must not break the log line.
        assert_eq!(loggable(&header(b"a\tb\xff")), "ab\u{fffd}");
    }
}
