//! Redirect URIs: which ones a client may register, and when a requested
//! one matches a registered one.
//!
//! The redirect URI is where the authorization code goes, so this is the
//! check that decides who can receive a user's code. The rules are those of
//! OAuth 2.1 and RFC 8252:
//!
//! - `https` anywhere;
//! - `http` only on this machine (`localhost`, `127.0.0.1`, `[::1]`), for
//!   native clients that listen on a loopback port;
//! - a private-use scheme of a native app (`com.example.app:/callback`),
//!   restricted to schemes that cannot be mistaken for a web or script
//!   scheme;
//! - never a fragment, never credentials.
//!
//! A requested URI must equal a registered one character for character.
//! The one exception is the port of a loopback URI, which native clients
//! pick at run time (RFC 8252, section 7.3).

use url::{Host, Url};

/// Longest accepted redirect URI.
pub(crate) const MAX_REDIRECT_URI_BYTES: usize = 2_048;

/// Schemes that are never a redirect target, whatever else is allowed.
/// `http` and `https` are here because they are handled by their own
/// rules and must not fall through to the private-use rule.
const FORBIDDEN_SCHEMES: [&str; 10] = [
    "javascript",
    "data",
    "file",
    "vbscript",
    "http",
    "https",
    "blob",
    "about",
    "ws",
    "wss",
];

/// Private-use schemes without a dot that belong to known MCP clients.
/// RFC 8252 asks for reverse-domain schemes, which contain a dot; these
/// editors registered plain ones.
const KNOWN_NATIVE_SCHEMES: [&str; 3] = ["cursor", "vscode", "vscode-insiders"];

/// Why a redirect URI was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum RedirectError {
    #[error("it is empty or longer than {MAX_REDIRECT_URI_BYTES} bytes")]
    Length,
    #[error("it contains spaces, control characters, backslashes or non-ASCII characters")]
    Characters,
    #[error("it is not an absolute URI")]
    NotAUri,
    #[error("it has a fragment")]
    Fragment,
    #[error("it contains a user name or password")]
    Credentials,
    #[error("it has no host")]
    NoHost,
    #[error("http is only allowed for localhost, 127.0.0.1 and [::1]; use https")]
    InsecureHttp,
    #[error("its scheme is not allowed")]
    Scheme,
}

/// Where a redirect URI leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedirectKind {
    /// An https URL on some website.
    Web,
    /// An http URL on this machine.
    Loopback,
    /// An app registered for a private-use scheme on the user's device.
    NativeApp,
}

/// A redirect URI that passed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RedirectUri {
    raw: String,
    url: Url,
    kind: RedirectKind,
}

impl RedirectUri {
    pub(crate) fn parse(raw: &str) -> Result<Self, RedirectError> {
        if raw.is_empty() || raw.len() > MAX_REDIRECT_URI_BYTES {
            return Err(RedirectError::Length);
        }
        // Anything a URL parser might silently repair is refused instead,
        // so that this parser and the browser cannot disagree about where
        // the URI leads.
        if !raw.bytes().all(|b| b.is_ascii_graphic() && b != b'\\') {
            return Err(RedirectError::Characters);
        }
        if raw.contains('#') {
            return Err(RedirectError::Fragment);
        }
        let url = Url::parse(raw).map_err(|_| RedirectError::NotAUri)?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(RedirectError::Credentials);
        }
        let kind = match url.scheme() {
            "https" => match url.host() {
                Some(_) => RedirectKind::Web,
                None => return Err(RedirectError::NoHost),
            },
            "http" => {
                if !is_loopback_host(url.host()) {
                    return Err(RedirectError::InsecureHttp);
                }
                RedirectKind::Loopback
            }
            scheme => {
                let private_use = !FORBIDDEN_SCHEMES.contains(&scheme)
                    && (scheme.contains('.') || KNOWN_NATIVE_SCHEMES.contains(&scheme));
                // `scheme:opaque` without a path is not a form native apps
                // use, and nothing could be appended to it reliably.
                if !private_use || url.cannot_be_a_base() {
                    return Err(RedirectError::Scheme);
                }
                RedirectKind::NativeApp
            }
        };
        Ok(RedirectUri {
            raw: raw.to_owned(),
            url,
            kind,
        })
    }

    /// The URI exactly as the client wrote it; this is what a later token
    /// request must repeat.
    pub(crate) fn as_str(&self) -> &str {
        &self.raw
    }

    pub(crate) fn kind(&self) -> RedirectKind {
        self.kind
    }

    /// Whether this requested URI is one of the client's registered ones.
    pub(crate) fn is_registered_in(&self, registered: &[String]) -> bool {
        registered.iter().any(|candidate| {
            candidate == &self.raw
                || (self.kind == RedirectKind::Loopback && self.differs_only_in_port(candidate))
        })
    }

    /// RFC 8252, section 7.3: for loopback redirects the port is not part
    /// of the comparison. Scheme, host, path and query still are, and
    /// `localhost` does not stand in for `127.0.0.1` or the reverse.
    fn differs_only_in_port(&self, registered: &str) -> bool {
        let Ok(registered) = RedirectUri::parse(registered) else {
            return false;
        };
        registered.kind == RedirectKind::Loopback
            && registered.url.host() == self.url.host()
            && registered.url.path() == self.url.path()
            && registered.url.query() == self.url.query()
    }

    /// What to call the destination on the consent page: the host of a web
    /// or loopback URI (with a non-default port), or the scheme of a
    /// native app.
    pub(crate) fn destination(&self) -> String {
        match self.kind {
            RedirectKind::NativeApp => format!("{}:", self.url.scheme()),
            RedirectKind::Web | RedirectKind::Loopback => {
                let host = self.url.host_str().unwrap_or_default();
                match self.url.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host.to_owned(),
                }
            }
        }
    }

    /// The URI with authorization response parameters appended. Existing
    /// query parameters are kept (RFC 6749, section 3.1.2).
    pub(crate) fn with_params(&self, params: &[(&str, &str)]) -> Url {
        let mut url = self.url.clone();
        {
            let mut query = url.query_pairs_mut();
            for (name, value) in params {
                query.append_pair(name, value);
            }
        }
        url
    }
}

fn is_loopback_host(host: Option<Host<&str>>) -> bool {
    match host {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Result<RedirectUri, RedirectError> {
        RedirectUri::parse(raw)
    }

    fn registered(uris: &[&str]) -> Vec<String> {
        uris.iter().map(|uri| (*uri).to_owned()).collect()
    }

    #[test]
    fn accepts_the_redirects_real_clients_use() {
        let cases = [
            ("https://claude.ai/api/mcp/auth_callback", RedirectKind::Web),
            (
                "https://chatgpt.com/connector_platform_oauth_redirect",
                RedirectKind::Web,
            ),
            ("https://vscode.dev/redirect", RedirectKind::Web),
            ("http://localhost/callback", RedirectKind::Loopback),
            ("http://localhost:53124/callback", RedirectKind::Loopback),
            ("http://127.0.0.1:33418", RedirectKind::Loopback),
            ("http://[::1]:8080/cb?x=1", RedirectKind::Loopback),
            ("com.example.app:/oauth2redirect", RedirectKind::NativeApp),
            ("com.example.app://callback/path", RedirectKind::NativeApp),
            (
                "cursor://anysphere.cursor-mcp/oauth/callback",
                RedirectKind::NativeApp,
            ),
            (
                "vscode://publisher.extension/callback",
                RedirectKind::NativeApp,
            ),
        ];
        for (raw, kind) in cases {
            let uri = parse(raw).unwrap_or_else(|error| panic!("{raw}: {error}"));
            assert_eq!(uri.kind(), kind, "{raw}");
            assert_eq!(uri.as_str(), raw);
        }
    }

    #[test]
    fn refuses_everything_else() {
        let long = format!("https://example.com/{}", "a".repeat(MAX_REDIRECT_URI_BYTES));
        let cases = [
            ("", RedirectError::Length),
            (long.as_str(), RedirectError::Length),
            ("https://example.com/cb#fragment", RedirectError::Fragment),
            ("https://example.com/cb#", RedirectError::Fragment),
            ("https://user@example.com/cb", RedirectError::Credentials),
            ("https://user:pw@example.com/cb", RedirectError::Credentials),
            ("https://example.com/a b", RedirectError::Characters),
            (
                "https://example.com/cb\r\nSet-Cookie: x=1",
                RedirectError::Characters,
            ),
            ("https://example.com/cb\t", RedirectError::Characters),
            (" https://example.com/cb", RedirectError::Characters),
            (
                "https://example.com\\@evil.example/cb",
                RedirectError::Characters,
            ),
            ("https://exämple.com/cb", RedirectError::Characters),
            ("/relative/path", RedirectError::NotAUri),
            ("example.com/cb", RedirectError::NotAUri),
            ("https://", RedirectError::NotAUri),
            // Plain http off this machine.
            ("http://example.com/cb", RedirectError::InsecureHttp),
            (
                "http://localhost.evil.example/cb",
                RedirectError::InsecureHttp,
            ),
            ("http://127.0.0.2/cb", RedirectError::InsecureHttp),
            ("http://192.168.1.10/cb", RedirectError::InsecureHttp),
            ("http://0.0.0.0/cb", RedirectError::InsecureHttp),
            ("http://[::ffff:127.0.0.1]/cb", RedirectError::InsecureHttp),
            ("http://localhost./cb", RedirectError::InsecureHttp),
            // Script and local schemes, in any case.
            ("javascript:alert(1)", RedirectError::Scheme),
            ("JavaScript:alert(1)//.", RedirectError::Scheme),
            (
                "data:text/html,<script>alert(1)</script>",
                RedirectError::Scheme,
            ),
            ("file:///etc/passwd", RedirectError::Scheme),
            ("vbscript:msgbox(1)", RedirectError::Scheme),
            ("blob:https://example.com/x", RedirectError::Scheme),
            ("about:blank", RedirectError::Scheme),
            ("ws://example.com/cb", RedirectError::Scheme),
            // Private-use schemes must look like one.
            ("myapp://callback", RedirectError::Scheme),
            ("ftp://example.com/cb", RedirectError::Scheme),
            ("mailto:someone@example.com", RedirectError::Scheme),
            ("intent://scan/", RedirectError::Scheme),
            ("com.example.app:opaque", RedirectError::Scheme),
        ];
        for (raw, expected) in cases {
            assert_eq!(parse(raw), Err(expected), "{raw:?}");
        }
    }

    #[test]
    fn odd_spellings_of_loopback_are_normalised_by_the_parser_not_trusted() {
        // The URL parser turns these into 127.0.0.1, exactly as a browser
        // would, so they are loopback; the raw string is still what has to
        // match a registration.
        for raw in [
            "http://127.1/cb",
            "http://0x7f.0.0.1/cb",
            "http://2130706433/cb",
        ] {
            let uri = parse(raw).expect(raw);
            assert_eq!(uri.kind(), RedirectKind::Loopback);
            assert_eq!(uri.destination(), "127.0.0.1");
        }
    }

    #[test]
    fn matching_is_exact() {
        let registered = registered(&["https://claude.ai/api/mcp/auth_callback"]);
        let ok = parse("https://claude.ai/api/mcp/auth_callback").expect("uri");
        assert!(ok.is_registered_in(&registered));
        for other in [
            "https://claude.ai/api/mcp/auth_callback/",
            "https://claude.ai/api/mcp/auth_callback?x=1",
            "https://claude.ai/api/mcp/auth_callbac",
            "https://claude.ai/api/mcp/auth_callback/../evil",
            "https://claude.ai:443/api/mcp/auth_callback",
            "https://claude.ai:8443/api/mcp/auth_callback",
            "https://CLAUDE.ai/api/mcp/auth_callback",
            "https://claude.ai.evil.example/api/mcp/auth_callback",
            "https://evil.example/api/mcp/auth_callback",
            "http://localhost/api/mcp/auth_callback",
        ] {
            let uri = parse(other).expect(other);
            assert!(!uri.is_registered_in(&registered), "{other}");
        }
        assert!(!ok.is_registered_in(&[]));
    }

    #[test]
    fn loopback_ports_may_differ_and_nothing_else() {
        let registered = registered(&[
            "http://localhost/callback",
            "http://127.0.0.1:7777/callback?source=cli",
        ]);
        for accepted in [
            "http://localhost/callback",
            "http://localhost:53124/callback",
            "http://localhost:1/callback",
            "http://127.0.0.1/callback?source=cli",
            "http://127.0.0.1:9/callback?source=cli",
        ] {
            let uri = parse(accepted).expect(accepted);
            assert!(uri.is_registered_in(&registered), "{accepted}");
        }
        for refused in [
            "http://localhost:53124/other",
            "http://localhost:53124/callback/",
            "http://localhost:53124/callback?source=cli",
            "http://127.0.0.1:53124/callback",
            "http://127.0.0.1:53124/callback?source=web",
            "http://[::1]:53124/callback",
            "https://localhost:53124/callback",
        ] {
            let uri = parse(refused).expect(refused);
            assert!(!uri.is_registered_in(&registered), "{refused}");
        }
        // The exception is for loopback only: an https registration is
        // matched exactly, port included.
        let web = self::registered(&["https://example.com/callback"]);
        let other_port = parse("https://example.com:8443/callback").expect("uri");
        assert!(!other_port.is_registered_in(&web));
    }

    #[test]
    fn destinations_name_the_host_or_the_app_scheme() {
        let cases = [
            ("https://claude.ai/api/mcp/auth_callback", "claude.ai"),
            ("https://example.com:8443/cb", "example.com:8443"),
            ("http://localhost:53124/callback", "localhost:53124"),
            ("http://[::1]:8080/cb", "[::1]:8080"),
            ("com.example.app:/oauth2redirect", "com.example.app:"),
        ];
        for (raw, expected) in cases {
            assert_eq!(parse(raw).expect(raw).destination(), expected, "{raw}");
        }
    }

    #[test]
    fn parameters_are_appended_and_encoded() {
        let uri = parse("https://example.com/cb?keep=1").expect("uri");
        let url = uri.with_params(&[
            ("code", "abc"),
            ("state", "a b&c=d#e\r\nX: y\"'<>"),
            ("iss", "https://steam.example.com"),
        ]);
        assert_eq!(
            url.as_str(),
            "https://example.com/cb?keep=1&code=abc&\
             state=a+b%26c%3Dd%23e%0D%0AX%3A+y%22%27%3C%3E&\
             iss=https%3A%2F%2Fsteam.example.com"
        );
        let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs[2].1, "a b&c=d#e\r\nX: y\"'<>", "round trip");
        assert_eq!(url.fragment(), None);

        let native = parse("com.example.app:/cb").expect("uri");
        assert_eq!(
            native.with_params(&[("code", "x y")]).as_str(),
            "com.example.app:/cb?code=x+y"
        );
        let bare = parse("http://127.0.0.1:33418").expect("uri");
        assert_eq!(
            bare.with_params(&[("code", "x")]).as_str(),
            "http://127.0.0.1:33418/?code=x"
        );
    }
}
