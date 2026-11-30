//! The `Host` check: a request has to be addressed to a name this server
//! knows as its own.
//!
//! A page on any site can make a browser send requests to a server on the
//! user's machine or network under a host name the page controls (DNS
//! rebinding). Such a request carries that name in `Host`, so a server
//! that only answers to its own names is out of reach for the page.
//!
//! The MCP library makes the same check and stays in place behind this
//! one. This one runs first because of what is logged: the library writes
//! a warning for every refused request, and anybody can send those at any
//! rate. Here a refusal is a line at `debug`, and the request log counts
//! it with the other refused requests in its summary.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http::uri::Authority;
use http::{HeaderMap, StatusCode, Uri, header};

/// Longest `Host` value that is logged.
const MAX_LOGGED_HOST_CHARS: usize = 80;

const PLAIN_TEXT: &str = "text/plain; charset=utf-8";

/// A host name with an optional port, in the form names are compared in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HostName {
    host: String,
    port: Option<u16>,
}

impl HostName {
    /// Lower case, and an IPv6 address without its brackets.
    fn new(host: &str, port: Option<u16>) -> Self {
        HostName {
            host: host
                .trim_matches('[')
                .trim_matches(']')
                .to_ascii_lowercase(),
            port,
        }
    }

    /// An entry of the allow-list, or `None` for an empty one.
    fn entry(allowed: &str) -> Option<Self> {
        let allowed = allowed.trim();
        if allowed.is_empty() {
            return None;
        }
        Some(match Authority::try_from(allowed) {
            Ok(authority) => HostName::new(authority.host(), authority.port_u16()),
            // A bare IPv6 address such as `::1`.
            Err(_) => HostName::new(allowed, None),
        })
    }
}

/// The names this server answers to.
#[derive(Debug)]
pub struct HostRules {
    allowed: Vec<HostName>,
}

/// What the rules say about one request.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    Accepted,
    /// Addressed to a name that is not this server's; the name as sent.
    Foreign(String),
    /// No usable `Host` at all; what to answer.
    Unreadable(&'static str),
}

impl HostRules {
    /// Rules that accept `allowed`: host names, each with or without a
    /// port. An entry without a port stands for every port.
    pub fn new(allowed: &[String]) -> Self {
        HostRules {
            allowed: allowed
                .iter()
                .filter_map(|entry| HostName::entry(entry))
                .collect(),
        }
    }

    fn judge(&self, uri: &Uri, headers: &HeaderMap) -> Verdict {
        let (name, sent) = match headers.get(header::HOST) {
            Some(value) => {
                let Ok(text) = value.to_str() else {
                    return Verdict::Unreadable("Bad Request: Invalid Host header encoding");
                };
                if text.contains('@') {
                    return Verdict::Unreadable("Bad Request: Invalid Host header");
                }
                let Ok(authority) = Authority::try_from(text) else {
                    return Verdict::Unreadable("Bad Request: Invalid Host header");
                };
                (
                    HostName::new(authority.host(), authority.port_u16()),
                    text.to_owned(),
                )
            }
            // A request line with an absolute URL names the host there.
            None => match uri.authority() {
                Some(authority) => (
                    HostName::new(authority.host(), authority.port_u16()),
                    authority.as_str().to_owned(),
                ),
                None => return Verdict::Unreadable("Bad Request: missing Host header"),
            },
        };
        let accepted = self.allowed.is_empty()
            || self.allowed.iter().any(|allowed| {
                allowed.host == name.host && allowed.port.is_none_or(|port| name.port == Some(port))
            });
        if accepted {
            Verdict::Accepted
        } else {
            Verdict::Foreign(sent)
        }
    }
}

/// Middleware: answers a request for a host that is not this server's
/// with `403`, and one without a readable `Host` with `400`, before the
/// MCP library sees it.
pub async fn check_host(
    State(rules): State<Arc<HostRules>>,
    request: Request,
    next: Next,
) -> Response {
    match rules.judge(request.uri(), request.headers()) {
        Verdict::Accepted => next.run(request).await,
        Verdict::Foreign(host) => {
            // The value passed as a URL authority, so it has no spaces,
            // quotes or control characters; its length is the caller's.
            let host: String = host.chars().take(MAX_LOGGED_HOST_CHARS).collect();
            tracing::debug!(
                host,
                "refused a request addressed to a host name that is not this server's \
                 (localhost, the listen address, the --public-url host)"
            );
            (
                StatusCode::FORBIDDEN,
                [(header::CONTENT_TYPE, PLAIN_TEXT)],
                "Forbidden: Host header is not allowed",
            )
                .into_response()
        }
        Verdict::Unreadable(answer) => {
            tracing::debug!("refused a request without a usable Host header");
            (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, PLAIN_TEXT)],
                answer,
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(allowed: &[&str]) -> HostRules {
        let allowed: Vec<String> = allowed.iter().map(|entry| (*entry).to_owned()).collect();
        HostRules::new(&allowed)
    }

    fn judge(rules: &HostRules, host: &str) -> Verdict {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, host.parse().expect("a header value"));
        rules.judge(&Uri::from_static("/mcp"), &headers)
    }

    #[test]
    fn a_request_has_to_name_one_of_the_servers_hosts() {
        let rules = rules(&[
            "localhost",
            "127.0.0.1",
            "::1",
            "steam.example.com:8443",
            "192.168.1.20",
        ]);
        for own in [
            "localhost",
            "LOCALHOST:8080",
            "127.0.0.1:18097",
            "[::1]:8080",
            "[::1]",
            "steam.example.com:8443",
            "Steam.Example.com:8443",
            "192.168.1.20:8080",
        ] {
            assert_eq!(judge(&rules, own), Verdict::Accepted, "{own}");
        }
        for foreign in [
            "evil.example",
            "mybox.lan:18097",
            "steam.example.com.evil.example:8443",
            // The public URL has a port, and it is part of the name.
            "steam.example.com",
            "steam.example.com:443",
            "192.168.1.21:8080",
            "localhost.evil.example",
        ] {
            assert_eq!(
                judge(&rules, foreign),
                Verdict::Foreign(foreign.to_owned()),
                "{foreign}"
            );
        }
    }

    #[test]
    fn a_request_without_a_usable_host_is_a_bad_request() {
        let rules = rules(&["localhost"]);
        let none = HeaderMap::new();
        assert_eq!(
            rules.judge(&Uri::from_static("/mcp"), &none),
            Verdict::Unreadable("Bad Request: missing Host header")
        );
        // An absolute URL in the request line names the host.
        assert_eq!(
            rules.judge(&Uri::from_static("http://localhost:8080/mcp"), &none),
            Verdict::Accepted
        );
        assert_eq!(
            rules.judge(&Uri::from_static("http://evil.example/mcp"), &none),
            Verdict::Foreign("evil.example".to_owned())
        );
        assert_eq!(
            judge(&rules, "not a host"),
            Verdict::Unreadable("Bad Request: Invalid Host header")
        );
        assert_eq!(
            judge(&rules, "attacker@localhost"),
            Verdict::Unreadable("Bad Request: Invalid Host header")
        );
        let mut headers = HeaderMap::new();
        let bytes = http::HeaderValue::from_bytes(b"caf\xe9.example").expect("opaque bytes");
        headers.insert(header::HOST, bytes);
        assert_eq!(
            rules.judge(&Uri::from_static("/mcp"), &headers),
            Verdict::Unreadable("Bad Request: Invalid Host header encoding")
        );
    }
}
