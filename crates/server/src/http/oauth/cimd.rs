//! Client ID Metadata Documents: clients that identify themselves by an
//! https URL at which they publish their metadata.
//!
//! Supporting them means the server fetches a URL an anonymous caller
//! chose, which is a server-side request forgery primitive unless it is
//! fenced in. The fence, from the outside in:
//!
//! 1. **The URL** ([`MetadataUrl`]): https, a domain name (no address
//!    literals), the default port, a path, no credentials, no fragment,
//!    and exactly the string the client sent.
//! 2. **The address** ([`GuardedFetcher`]): the server resolves the name
//!    itself and refuses the fetch unless *every* address is a public
//!    unicast address ([`is_public_address`]). The connection is then
//!    pinned to the vetted addresses, so the name cannot resolve to
//!    something else between the check and the connect (DNS rebinding).
//! 3. **The exchange** ([`HttpsTransport`]): no proxy, no redirects, five
//!    seconds in total, at most 64 KiB, JSON only.
//! 4. **The document** ([`ClientMetadata`]): its `client_id` must be the
//!    URL, and its redirect URIs pass the same rules as registered ones.
//!
//! Results are cached per URL, failures briefly as well, and the number of
//! fetches per minute is capped, so the server cannot be used to hammer
//! somebody else's host.
//!
//! The resolver, the transport and the whole fetcher are traits so that
//! tests can exercise every layer without a network.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::ports::Clock;
use url::{Host, Url};

use super::pages::MAX_CLIENT_NAME_CHARS;
use super::ratelimit::{RateLimiter, Rule};
use super::redirect::RedirectUri;

/// Longest accepted `client_id`, URL or not.
pub(crate) const MAX_CLIENT_ID_BYTES: usize = 1_024;
/// Largest metadata document read.
pub const MAX_DOCUMENT_BYTES: usize = 64 * 1024;
/// Total time for one fetch: connect, TLS, headers and body.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// Most redirect URIs one client may list.
pub(crate) const MAX_REDIRECT_URIS: usize = steam_mcp_storage::MAX_REDIRECT_URIS;

/// A document is reused for at least this long, whatever its headers say,
/// so that a client cannot make every authorization request cost a fetch.
const MIN_CACHE_SECONDS: u64 = 5 * 60;
/// And for at most this long, so that a client that changed its redirect
/// URIs is picked up within a day.
const MAX_CACHE_SECONDS: u64 = 24 * 60 * 60;
/// When the response says nothing about caching.
const DEFAULT_CACHE_SECONDS: u64 = 60 * 60;
/// How long a failed fetch is remembered.
const FAILURE_CACHE_SECONDS: u64 = 60;
/// Documents kept at once.
const MAX_CACHED_DOCUMENTS: usize = 256;

/// Why a client metadata document could not be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    #[error("the client id is not an acceptable metadata URL: {0}")]
    Url(&'static str),
    #[error("the host name could not be resolved")]
    Resolution,
    #[error("the host resolves to an address that is not on the public internet")]
    AddressNotPublic,
    #[error("the document could not be fetched")]
    Transport,
    #[error("the fetch timed out")]
    Timeout,
    #[error("the server answered with a redirect, which is not followed")]
    Redirect,
    #[error("the server answered with HTTP status {0}")]
    Status(u16),
    #[error("the document is not served as JSON")]
    NotJson,
    #[error("the document is larger than {MAX_DOCUMENT_BYTES} bytes")]
    TooLarge,
    #[error("the document is not valid client metadata: {0}")]
    Document(&'static str),
    #[error("too many client metadata documents are being fetched; try again in a minute")]
    Busy,
}

/// A `client_id` that is acceptable as the URL of a metadata document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataUrl {
    url: Url,
    host: String,
}

impl MetadataUrl {
    /// Whether a `client_id` asks to be treated as a metadata URL at all.
    /// Registered clients get random ids, which never look like this.
    pub(crate) fn is_candidate(client_id: &str) -> bool {
        client_id.starts_with("https://")
    }

    pub fn parse(client_id: &str) -> Result<Self, FetchError> {
        if client_id.len() > MAX_CLIENT_ID_BYTES {
            return Err(FetchError::Url("it is too long"));
        }
        if !client_id
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'\\')
        {
            return Err(FetchError::Url(
                "it contains spaces, control characters, backslashes or non-ASCII characters",
            ));
        }
        let url = Url::parse(client_id).map_err(|_| FetchError::Url("it is not a URL"))?;
        if url.scheme() != "https" {
            return Err(FetchError::Url("it must use https"));
        }
        // The document must name itself by this exact string, so a string
        // the parser had to normalise (dot segments, upper case host, a
        // default port, a missing path) can never match and is refused
        // here with a clearer message.
        if url.as_str() != client_id {
            return Err(FetchError::Url(
                "it is not in canonical form (lower-case host, no default port, no dot segments)",
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(FetchError::Url("it contains a user name or password"));
        }
        if url.fragment().is_some() {
            return Err(FetchError::Url("it has a fragment"));
        }
        if url.port().is_some() {
            return Err(FetchError::Url(
                "it names a port; only the default port is fetched",
            ));
        }
        if url.path() == "/" {
            return Err(FetchError::Url("it has no path"));
        }
        let host = match url.host() {
            Some(Host::Domain(name)) if name.contains('.') && !name.ends_with('.') => {
                name.to_owned()
            }
            Some(Host::Domain(_)) => {
                return Err(FetchError::Url("its host is not a public domain name"));
            }
            _ => {
                return Err(FetchError::Url(
                    "its host must be a domain name, not an address",
                ));
            }
        };
        Ok(MetadataUrl { url, host })
    }

    pub fn as_str(&self) -> &str {
        self.url.as_str()
    }

    /// The domain the document is published on.
    pub fn host(&self) -> &str {
        &self.host
    }
}

/// Whether an address belongs to the public internet.
///
/// Written as an allow-list of what is public, so that an address class
/// nobody thought of is refused: loopback, private, link-local, CGNAT,
/// multicast, unspecified, documentation, benchmarking, reserved, and
/// every IPv6 form that embeds an IPv4 address (mapped, compatible, NAT64,
/// 6to4, Teredo) are all outside.
pub fn is_public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let blocked = a == 0                                  // 0.0.0.0/8: "this network"
        || a == 10                                        // 10.0.0.0/8: private
        || (a == 100 && (64..=127).contains(&b))          // 100.64.0.0/10: carrier-grade NAT
        || a == 127                                       // 127.0.0.0/8: loopback
        || (a == 169 && b == 254)                         // 169.254.0.0/16: link-local, cloud metadata
        || (a == 172 && (16..=31).contains(&b))           // 172.16.0.0/12: private
        || (a == 192 && b == 0 && c == 0)                 // 192.0.0.0/24: protocol assignments
        || (a == 192 && b == 0 && c == 2)                 // 192.0.2.0/24: documentation
        || (a == 192 && b == 88 && c == 99)               // 192.88.99.0/24: 6to4 relays
        || (a == 192 && b == 168)                         // 192.168.0.0/16: private
        || (a == 198 && (18..=19).contains(&b))           // 198.18.0.0/15: benchmarking
        || (a == 198 && b == 51 && c == 100)              // 198.51.100.0/24: documentation
        || (a == 203 && b == 0 && c == 113)               // 203.0.113.0/24: documentation
        || a >= 224; // 224.0.0.0/4 multicast, 240.0.0.0/4 reserved, broadcast
    !blocked
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    // Global unicast is 2000::/3. Everything else (unspecified, loopback,
    // IPv4-mapped and IPv4-compatible, NAT64 64:ff9b::/96, discard-only,
    // unique-local fc00::/7, link-local fe80::/10, site-local, multicast
    // ff00::/8) lies outside it.
    if segments[0] & 0xe000 != 0x2000 {
        return false;
    }
    let blocked = (segments[0] == 0x2001 && segments[1] < 0x0200)       // 2001::/23: Teredo, benchmarking, ORCHID
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)             // 2001:db8::/32: documentation
        || segments[0] == 0x2002                                        // 2002::/16: 6to4, embeds IPv4
        || (segments[0] == 0x3fff && segments[1] < 0x1000); // 3fff::/20: documentation
    !blocked
}

/// Turns a host name into addresses.
#[async_trait]
pub trait Resolver: Send + Sync {
    async fn resolve(&self, host: &str) -> std::io::Result<Vec<IpAddr>>;
}

/// The operating system's resolver.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemResolver;

#[async_trait]
impl Resolver for SystemResolver {
    async fn resolve(&self, host: &str) -> std::io::Result<Vec<IpAddr>> {
        let addresses = tokio::net::lookup_host((host, 443)).await?;
        Ok(addresses.map(|address| address.ip()).collect())
    }
}

/// A fetched document, before it is parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedDocument {
    pub body: Vec<u8>,
    /// The response's `Cache-Control` header, if any.
    pub cache_control: Option<String>,
}

/// Performs the HTTPS exchange with a host whose addresses were vetted.
#[async_trait]
pub trait PinnedTransport: Send + Sync {
    /// Fetches `url`, connecting only to `addresses`.
    async fn get(
        &self,
        url: &MetadataUrl,
        addresses: &[SocketAddr],
    ) -> Result<FetchedDocument, FetchError>;
}

/// Fetches the document behind a metadata URL.
#[async_trait]
pub trait MetadataFetcher: Send + Sync {
    async fn fetch(&self, url: &MetadataUrl) -> Result<FetchedDocument, FetchError>;
}

/// The fetcher used in production: resolve, vet, then fetch pinned.
pub struct GuardedFetcher {
    resolver: Arc<dyn Resolver>,
    transport: Arc<dyn PinnedTransport>,
}

impl GuardedFetcher {
    pub fn new(resolver: Arc<dyn Resolver>, transport: Arc<dyn PinnedTransport>) -> Self {
        GuardedFetcher {
            resolver,
            transport,
        }
    }

    /// The system resolver and a direct HTTPS connection.
    pub fn system() -> Self {
        GuardedFetcher::new(Arc::new(SystemResolver), Arc::new(HttpsTransport::new()))
    }
}

#[async_trait]
impl MetadataFetcher for GuardedFetcher {
    async fn fetch(&self, url: &MetadataUrl) -> Result<FetchedDocument, FetchError> {
        let resolved = tokio::time::timeout(FETCH_TIMEOUT, self.resolver.resolve(url.host()))
            .await
            .map_err(|_| FetchError::Timeout)?
            .map_err(|_| FetchError::Resolution)?;
        if resolved.is_empty() {
            return Err(FetchError::Resolution);
        }
        // One private address among public ones is enough to refuse: the
        // connection could otherwise be steered to it by failing the rest.
        if !resolved.iter().copied().all(is_public_address) {
            return Err(FetchError::AddressNotPublic);
        }
        let addresses: Vec<SocketAddr> = resolved
            .into_iter()
            .map(|ip| SocketAddr::new(ip, 443))
            .collect();
        self.transport.get(url, &addresses).await
    }
}

/// The HTTPS exchange: pinned addresses, no proxy, no redirects, bounded
/// time and size, JSON only.
#[derive(Debug, Clone, Copy)]
pub struct HttpsTransport {
    https_only: bool,
    timeout: Duration,
}

impl HttpsTransport {
    pub fn new() -> Self {
        HttpsTransport {
            https_only: true,
            timeout: FETCH_TIMEOUT,
        }
    }

    /// Without the https requirement and with a short timeout, so the
    /// exchange rules can be tested against a local server.
    #[cfg(test)]
    fn insecure_for_tests() -> Self {
        HttpsTransport {
            https_only: false,
            timeout: Duration::from_millis(300),
        }
    }

    async fn exchange(
        &self,
        target: &Url,
        host: &str,
        addresses: &[SocketAddr],
    ) -> Result<FetchedDocument, FetchError> {
        // A client per fetch, because the pinning is per fetch: this
        // client can reach `host` at `addresses` and nowhere else.
        let client = reqwest::Client::builder()
            // A proxy would resolve the name again, on its own.
            .no_proxy()
            .https_only(self.https_only)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.timeout)
            .resolve_to_addrs(host, addresses)
            .user_agent(concat!("mcp-server-steam/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| FetchError::Transport)?;
        let failed = |error: reqwest::Error| {
            if error.is_timeout() {
                FetchError::Timeout
            } else {
                FetchError::Transport
            }
        };
        let mut response = client
            .get(target.clone())
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(failed)?;
        let status = response.status();
        if status.is_redirection() {
            return Err(FetchError::Redirect);
        }
        if status != reqwest::StatusCode::OK {
            return Err(FetchError::Status(status.as_u16()));
        }
        let header = |name: reqwest::header::HeaderName| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        if !header(reqwest::header::CONTENT_TYPE).is_some_and(|value| is_json(&value)) {
            return Err(FetchError::NotJson);
        }
        let cache_control = header(reqwest::header::CACHE_CONTROL);
        if response
            .content_length()
            .is_some_and(|length| length > MAX_DOCUMENT_BYTES as u64)
        {
            return Err(FetchError::TooLarge);
        }
        // The declared length is only a hint; the cap is enforced on what
        // actually arrives.
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(failed)? {
            if body.len() + chunk.len() > MAX_DOCUMENT_BYTES {
                return Err(FetchError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(FetchedDocument {
            body,
            cache_control,
        })
    }
}

impl Default for HttpsTransport {
    fn default() -> Self {
        HttpsTransport::new()
    }
}

#[async_trait]
impl PinnedTransport for HttpsTransport {
    async fn get(
        &self,
        url: &MetadataUrl,
        addresses: &[SocketAddr],
    ) -> Result<FetchedDocument, FetchError> {
        self.exchange(&url.url, url.host(), addresses).await
    }
}

/// `application/json` or a `+json` type, with or without parameters.
fn is_json(content_type: &str) -> bool {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    essence == "application/json"
        || (essence.starts_with("application/") && essence.ends_with("+json"))
}

/// How long to keep a document, from its `Cache-Control` header.
fn cache_seconds(cache_control: Option<&str>) -> u64 {
    let Some(header) = cache_control else {
        return DEFAULT_CACHE_SECONDS;
    };
    let mut max_age = None;
    for directive in header.split(',') {
        let directive = directive.trim().to_ascii_lowercase();
        if matches!(directive.as_str(), "no-store" | "no-cache") {
            return MIN_CACHE_SECONDS;
        }
        if let Some(value) = directive.strip_prefix("max-age=") {
            max_age = value.trim_matches('"').parse::<u64>().ok();
        }
    }
    max_age
        .unwrap_or(DEFAULT_CACHE_SECONDS)
        .clamp(MIN_CACHE_SECONDS, MAX_CACHE_SECONDS)
}

/// What the server needs from a client metadata document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClientMetadata {
    pub client_name: Option<String>,
    pub redirect_uris: Vec<String>,
}

#[derive(Deserialize)]
struct RawDocument {
    client_id: Option<String>,
    client_name: Option<String>,
    redirect_uris: Option<Vec<String>>,
    token_endpoint_auth_method: Option<String>,
}

impl ClientMetadata {
    fn parse(url: &MetadataUrl, body: &[u8]) -> Result<Self, FetchError> {
        let raw: RawDocument = serde_json::from_slice(body)
            .map_err(|_| FetchError::Document("it is not a JSON object of the expected shape"))?;
        // The document vouches for the URL only if it names it, exactly.
        if raw.client_id.as_deref() != Some(url.as_str()) {
            return Err(FetchError::Document(
                "its client_id is not the URL it was fetched from",
            ));
        }
        // Only public clients are supported. A client that asks to be
        // authenticated must not be silently treated as one that is not.
        if raw
            .token_endpoint_auth_method
            .as_deref()
            .is_some_and(|method| method != "none")
        {
            return Err(FetchError::Document(
                "its token_endpoint_auth_method is not \"none\"",
            ));
        }
        let redirect_uris = raw.redirect_uris.unwrap_or_default();
        if redirect_uris.is_empty() {
            return Err(FetchError::Document("it lists no redirect_uris"));
        }
        if redirect_uris.len() > MAX_REDIRECT_URIS {
            return Err(FetchError::Document("it lists too many redirect_uris"));
        }
        if redirect_uris
            .iter()
            .any(|uri| RedirectUri::parse(uri).is_err())
        {
            return Err(FetchError::Document(
                "one of its redirect_uris is not allowed",
            ));
        }
        Ok(ClientMetadata {
            client_name: raw
                .client_name
                .map(|name| super::pages::display_text(&name, MAX_CLIENT_NAME_CHARS)),
            redirect_uris,
        })
    }
}

struct Cached {
    outcome: Result<ClientMetadata, FetchError>,
    expires_at: UnixSeconds,
}

/// Fetches, validates and caches client metadata documents.
pub(crate) struct MetadataDocuments {
    fetcher: Arc<dyn MetadataFetcher>,
    clock: Arc<dyn Clock>,
    /// One shared quota: the limit protects other people's hosts, so it
    /// does not matter who asks.
    budget: RateLimiter,
    cache: Mutex<HashMap<String, Cached>>,
}

impl MetadataDocuments {
    pub(crate) fn new(
        fetcher: Arc<dyn MetadataFetcher>,
        fetches: Rule,
        clock: Arc<dyn Clock>,
    ) -> Self {
        MetadataDocuments {
            fetcher,
            budget: RateLimiter::new(fetches, 1, clock.clone()),
            clock,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// The metadata of the client that identifies itself by `url`.
    pub(crate) async fn get(&self, url: &MetadataUrl) -> Result<ClientMetadata, FetchError> {
        let now = self.clock.now();
        if let Some(cached) = self
            .lock()
            .get(url.as_str())
            .filter(|cached| cached.expires_at > now)
        {
            return cached.outcome.clone();
        }
        if self.budget.hit(IpAddr::V4(Ipv4Addr::UNSPECIFIED)).is_err() {
            // Not cached: the next caller may find room again.
            return Err(FetchError::Busy);
        }
        let (outcome, keep_seconds) = match self.fetcher.fetch(url).await {
            Ok(document) => match ClientMetadata::parse(url, &document.body) {
                Ok(metadata) => (
                    Ok(metadata),
                    cache_seconds(document.cache_control.as_deref()),
                ),
                Err(error) => (Err(error), FAILURE_CACHE_SECONDS),
            },
            Err(error) => (Err(error), FAILURE_CACHE_SECONDS),
        };
        if let Err(error) = &outcome {
            tracing::info!(host = url.host(), %error, "client metadata document refused");
        }
        let expires_at = now.saturating_add_unsigned(keep_seconds);
        let mut cache = self.lock();
        if cache.len() >= MAX_CACHED_DOCUMENTS && !cache.contains_key(url.as_str()) {
            cache.retain(|_, cached| cached.expires_at > now);
            if cache.len() >= MAX_CACHED_DOCUMENTS {
                let soonest = cache
                    .iter()
                    .min_by_key(|(_, cached)| cached.expires_at)
                    .map(|(key, _)| key.clone());
                if let Some(key) = soonest {
                    cache.remove(&key);
                }
            }
        }
        cache.insert(
            url.as_str().to_owned(),
            Cached {
                outcome: outcome.clone(),
                expires_at,
            },
        );
        outcome
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Cached>> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    use super::*;

    const CLIENT: &str = "https://client.example/oauth/metadata.json";

    fn url(text: &str) -> MetadataUrl {
        MetadataUrl::parse(text).unwrap_or_else(|error| panic!("{text}: {error}"))
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("address")
    }

    #[test]
    fn metadata_urls_are_https_urls_with_a_path_on_a_domain() {
        for ok in [
            CLIENT,
            "https://claude.ai/oauth/claude-code-client-metadata",
            "https://chatgpt.com/oauth/abc123/client.json",
            "https://sub.domain.example/a?version=2",
        ] {
            assert_eq!(url(ok).as_str(), ok);
            assert!(MetadataUrl::is_candidate(ok));
        }
        assert_eq!(url(CLIENT).host(), "client.example");
        assert!(!MetadataUrl::is_candidate("http://client.example/a"));
        assert!(!MetadataUrl::is_candidate("c_k3v7q2hdx4wa6ybn"));

        let long = format!("https://client.example/{}", "a".repeat(MAX_CLIENT_ID_BYTES));
        for bad in [
            "http://client.example/metadata.json",
            "https://client.example",
            "https://client.example/",
            "https://client.example/a#fragment",
            "https://user:pw@client.example/a",
            "https://user@client.example/a",
            "https://client.example:443/a",
            "https://client.example:8443/a",
            "https://CLIENT.example/a",
            "https://client.example/a/../b",
            "https://client.example/./a",
            "https://client.example/a b",
            "https://client.example\\@evil.example/a",
            "https://clïent.example/a",
            // Address literals and names that are not public domains.
            "https://127.0.0.1/a",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/a",
            "https://2130706433/a",
            "https://0x7f.1/a",
            "https://localhost/a",
            "https://intranet/a",
            "https://client.example./a",
            long.as_str(),
            "",
        ] {
            assert!(
                matches!(MetadataUrl::parse(bad), Err(FetchError::Url(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn public_addresses_are_an_allow_list() {
        for public in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "160.79.104.10",
            "100.63.255.255",
            "100.128.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "198.17.255.255",
            "198.20.0.0",
            "223.255.255.255",
            "2606:4700:4700::1111",
            "2a00:1450:4001:81b::200e",
            "2001:200::1",
            "2003::1",
            "3fff:1000::1",
        ] {
            assert!(is_public_address(ip(public)), "{public} is public");
        }
        let blocked = [
            // Unspecified and "this network".
            ("0.0.0.0", "unspecified"),
            ("0.1.2.3", "this network"),
            // Loopback.
            ("127.0.0.1", "loopback"),
            ("127.255.255.254", "loopback"),
            // Private.
            ("10.0.0.1", "private"),
            ("10.255.255.255", "private"),
            ("172.16.0.1", "private"),
            ("172.31.255.255", "private"),
            ("192.168.0.1", "private"),
            ("192.168.255.255", "private"),
            // Link-local, where cloud metadata services live.
            ("169.254.0.1", "link-local"),
            ("169.254.169.254", "cloud metadata"),
            // Carrier-grade NAT.
            ("100.64.0.1", "CGNAT"),
            ("100.127.255.255", "CGNAT"),
            // Documentation, benchmarking and protocol assignments.
            ("192.0.0.1", "protocol assignments"),
            ("192.0.2.1", "documentation"),
            ("198.51.100.1", "documentation"),
            ("203.0.113.1", "documentation"),
            ("198.18.0.1", "benchmarking"),
            ("198.19.255.255", "benchmarking"),
            ("192.88.99.1", "6to4 relay"),
            // Multicast, reserved and broadcast.
            ("224.0.0.1", "multicast"),
            ("239.255.255.255", "multicast"),
            ("240.0.0.1", "reserved"),
            ("255.255.255.255", "broadcast"),
            // IPv6.
            ("::", "unspecified"),
            ("::1", "loopback"),
            ("::ffff:127.0.0.1", "IPv4-mapped loopback"),
            ("::ffff:10.0.0.1", "IPv4-mapped private"),
            ("::ffff:8.8.8.8", "IPv4-mapped, even of a public address"),
            ("::127.0.0.1", "IPv4-compatible"),
            ("::8.8.8.8", "IPv4-compatible"),
            ("64:ff9b::7f00:1", "NAT64"),
            ("64:ff9b:1::1", "local NAT64"),
            ("100::1", "discard-only"),
            ("fc00::1", "unique-local"),
            ("fd12:3456:789a::1", "unique-local"),
            ("fe80::1", "link-local"),
            ("febf::1", "link-local"),
            ("fec0::1", "site-local"),
            ("ff02::1", "multicast"),
            ("ff0e::1", "multicast"),
            ("2001::1", "Teredo"),
            ("2001:0:4136:e378:8000:63bf:3fff:fdd2", "Teredo"),
            ("2001:2::1", "benchmarking"),
            ("2001:10::1", "ORCHID"),
            ("2001:db8::1", "documentation"),
            ("2002:7f00:1::1", "6to4 of loopback"),
            ("2002:808:808::1", "6to4"),
            ("3fff::1", "documentation"),
            ("3fff:fff::1", "documentation"),
            ("4000::1", "unallocated"),
            ("e000::1", "unallocated"),
        ];
        for (address, class) in blocked {
            assert!(!is_public_address(ip(address)), "{address} ({class})");
        }
    }

    struct FixedResolver(std::io::Result<Vec<IpAddr>>);

    #[async_trait]
    impl Resolver for FixedResolver {
        async fn resolve(&self, _host: &str) -> std::io::Result<Vec<IpAddr>> {
            match &self.0 {
                Ok(addresses) => Ok(addresses.clone()),
                Err(error) => Err(std::io::Error::new(error.kind(), "resolution failed")),
            }
        }
    }

    /// Records where it was told to connect.
    #[derive(Default)]
    struct RecordingTransport {
        connected: Mutex<Vec<Vec<SocketAddr>>>,
    }

    #[async_trait]
    impl PinnedTransport for RecordingTransport {
        async fn get(
            &self,
            _url: &MetadataUrl,
            addresses: &[SocketAddr],
        ) -> Result<FetchedDocument, FetchError> {
            self.connected
                .lock()
                .expect("lock")
                .push(addresses.to_vec());
            Ok(FetchedDocument {
                body: b"{}".to_vec(),
                cache_control: None,
            })
        }
    }

    async fn guarded(
        resolved: &[&str],
    ) -> (Result<FetchedDocument, FetchError>, Vec<Vec<SocketAddr>>) {
        let transport = Arc::new(RecordingTransport::default());
        let resolver = FixedResolver(Ok(resolved.iter().map(|text| ip(text)).collect()));
        let fetcher = GuardedFetcher::new(Arc::new(resolver), transport.clone());
        let outcome = fetcher.fetch(&url(CLIENT)).await;
        let connected = transport.connected.lock().expect("lock").clone();
        (outcome, connected)
    }

    #[tokio::test]
    async fn the_guard_connects_only_to_vetted_public_addresses() {
        let (outcome, connected) = guarded(&["93.184.216.34", "2606:4700:4700::1111"]).await;
        assert!(outcome.is_ok());
        assert_eq!(
            connected,
            [vec![
                "93.184.216.34:443".parse::<SocketAddr>().expect("address"),
                "[2606:4700:4700::1111]:443".parse().expect("address"),
            ]],
            "pinned to exactly what was vetted, on port 443"
        );
    }

    #[tokio::test]
    async fn the_guard_refuses_names_that_resolve_inward() {
        let inward: [&[&str]; 12] = [
            &["127.0.0.1"],
            &["10.0.0.5"],
            &["172.16.0.1"],
            &["192.168.1.1"],
            &["169.254.169.254"],
            &["100.64.0.1"],
            &["0.0.0.0"],
            &["::1"],
            &["::ffff:127.0.0.1"],
            &["fd00::1"],
            &["fe80::1"],
            // One bad address among good ones is enough.
            &["93.184.216.34", "10.0.0.5"],
        ];
        for resolved in inward {
            let (outcome, connected) = guarded(resolved).await;
            assert_eq!(outcome, Err(FetchError::AddressNotPublic), "{resolved:?}");
            assert!(connected.is_empty(), "nothing was contacted: {resolved:?}");
        }
    }

    #[tokio::test]
    async fn the_guard_reports_resolution_failures() {
        let (outcome, connected) = guarded(&[]).await;
        assert_eq!(outcome, Err(FetchError::Resolution));
        assert!(connected.is_empty());

        let transport = Arc::new(RecordingTransport::default());
        let failing = FixedResolver(Err(std::io::Error::other("no such host")));
        let fetcher = GuardedFetcher::new(Arc::new(failing), transport.clone());
        assert_eq!(
            fetcher.fetch(&url(CLIENT)).await,
            Err(FetchError::Resolution)
        );
        assert!(transport.connected.lock().expect("lock").is_empty());
    }

    // -- The exchange, against a local plain-HTTP server --------------------

    use axum::Router;
    use axum::response::IntoResponse;
    use axum::routing::get;

    async fn serve(app: Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        address
    }

    /// Fetches `path` from a local server under the name `client.example`,
    /// which only the pinning can make reachable.
    async fn exchange(app: Router, path: &str) -> Result<FetchedDocument, FetchError> {
        let address = serve(app).await;
        let target =
            Url::parse(&format!("http://client.example:{}{path}", address.port())).expect("url");
        HttpsTransport::insecure_for_tests()
            .exchange(&target, "client.example", &[address])
            .await
    }

    fn json(body: &'static str) -> impl IntoResponse {
        ([(http::header::CONTENT_TYPE, "application/json")], body)
    }

    #[tokio::test]
    async fn the_exchange_reads_json_through_the_pinned_address() {
        let app = Router::new().route(
            "/doc",
            get(|| async {
                (
                    [
                        (
                            http::header::CONTENT_TYPE,
                            "application/json; charset=utf-8",
                        ),
                        (http::header::CACHE_CONTROL, "max-age=600"),
                    ],
                    "{\"ok\":true}",
                )
            }),
        );
        let document = exchange(app, "/doc").await.expect("document");
        assert_eq!(document.body, b"{\"ok\":true}");
        assert_eq!(document.cache_control.as_deref(), Some("max-age=600"));
    }

    #[tokio::test]
    async fn the_exchange_does_not_follow_redirects() {
        let reached = Arc::new(AtomicUsize::new(0));
        let counter = reached.clone();
        let app = Router::new()
            .route(
                "/doc",
                get(|| async {
                    (
                        http::StatusCode::FOUND,
                        [(http::header::LOCATION, "/internal")],
                    )
                }),
            )
            .route(
                "/moved",
                get(|| async {
                    (
                        http::StatusCode::TEMPORARY_REDIRECT,
                        [(http::header::LOCATION, "http://169.254.169.254/latest/")],
                    )
                }),
            )
            .route(
                "/internal",
                get(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    async { json("{}") }
                }),
            );
        assert_eq!(
            exchange(app.clone(), "/doc").await,
            Err(FetchError::Redirect)
        );
        assert_eq!(exchange(app, "/moved").await, Err(FetchError::Redirect));
        assert_eq!(
            reached.load(Ordering::SeqCst),
            0,
            "the redirect target was not requested"
        );
    }

    #[tokio::test]
    async fn the_exchange_refuses_other_statuses_and_content_types() {
        let app = Router::new()
            .route("/missing", get(|| async { http::StatusCode::NOT_FOUND }))
            .route(
                "/html",
                get(|| async { ([(http::header::CONTENT_TYPE, "text/html")], "<html>") }),
            )
            .route("/untyped", get(|| async { http::StatusCode::OK }))
            .route(
                "/partial",
                get(|| async { (http::StatusCode::PARTIAL_CONTENT, json("{}")) }),
            );
        assert_eq!(
            exchange(app.clone(), "/missing").await,
            Err(FetchError::Status(404))
        );
        assert_eq!(
            exchange(app.clone(), "/html").await,
            Err(FetchError::NotJson)
        );
        assert_eq!(
            exchange(app.clone(), "/untyped").await,
            Err(FetchError::NotJson)
        );
        assert_eq!(
            exchange(app, "/partial").await,
            Err(FetchError::Status(206))
        );
    }

    #[tokio::test]
    async fn the_exchange_caps_the_body_whatever_the_length_header_says() {
        let exact = "x".repeat(MAX_DOCUMENT_BYTES);
        let over = "x".repeat(MAX_DOCUMENT_BYTES + 1);
        let streamed = over.clone();
        let app =
            Router::new()
                .route(
                    "/exact",
                    get(move || async move {
                        ([(http::header::CONTENT_TYPE, "application/json")], exact)
                    }),
                )
                .route(
                    "/over",
                    get(move || async move {
                        ([(http::header::CONTENT_TYPE, "application/json")], over)
                    }),
                )
                .route(
                    "/streamed",
                    get(move || async move {
                        // No Content-Length: chunks of a few kilobytes.
                        let chunks: Vec<Result<String, std::io::Error>> = streamed
                            .as_bytes()
                            .chunks(4096)
                            .map(|chunk| Ok(String::from_utf8_lossy(chunk).into_owned()))
                            .collect();
                        (
                            [(http::header::CONTENT_TYPE, "application/json")],
                            axum::body::Body::from_stream(futures_util::stream::iter(chunks)),
                        )
                    }),
                );
        let document = exchange(app.clone(), "/exact").await.expect("at the cap");
        assert_eq!(document.body.len(), MAX_DOCUMENT_BYTES);
        assert_eq!(
            exchange(app.clone(), "/over").await,
            Err(FetchError::TooLarge)
        );
        assert_eq!(exchange(app, "/streamed").await, Err(FetchError::TooLarge));
    }

    #[tokio::test]
    async fn the_exchange_times_out() {
        assert_eq!(HttpsTransport::new().timeout, Duration::from_secs(5));
        let app = Router::new()
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    json("{}")
                }),
            )
            .route(
                "/trickle",
                get(|| async {
                    // Headers at once, then a body that never finishes: the
                    // limit covers the whole exchange, not just its start.
                    let chunks = futures_util::stream::unfold(0u8, |n| async move {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        Some((Ok::<_, std::io::Error>(" ".to_owned()), n))
                    });
                    (
                        [(http::header::CONTENT_TYPE, "application/json")],
                        axum::body::Body::from_stream(chunks),
                    )
                }),
            );
        let started = std::time::Instant::now();
        assert_eq!(
            exchange(app.clone(), "/slow").await,
            Err(FetchError::Timeout)
        );
        assert_eq!(exchange(app, "/trickle").await, Err(FetchError::Timeout));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn production_transport_refuses_plain_http() {
        let app = Router::new().route("/doc", get(|| async { json("{}") }));
        let address = serve(app).await;
        let target =
            Url::parse(&format!("http://client.example:{}/doc", address.port())).expect("url");
        let outcome = HttpsTransport::new()
            .exchange(&target, "client.example", &[address])
            .await;
        assert_eq!(outcome, Err(FetchError::Transport));
    }

    // -- Documents and the cache --------------------------------------------

    #[test]
    fn content_types_and_cache_headers() {
        for json in [
            "application/json",
            "Application/JSON; charset=utf-8",
            "application/cimd+json",
        ] {
            assert!(is_json(json), "{json}");
        }
        for other in ["text/html", "text/json", "application/jsonp", "", "json"] {
            assert!(!is_json(other), "{other}");
        }
        assert_eq!(cache_seconds(None), DEFAULT_CACHE_SECONDS);
        assert_eq!(cache_seconds(Some("public")), DEFAULT_CACHE_SECONDS);
        assert_eq!(cache_seconds(Some("public, max-age=7200")), 7200);
        assert_eq!(cache_seconds(Some("MAX-AGE=600")), 600);
        assert_eq!(cache_seconds(Some("max-age=1")), MIN_CACHE_SECONDS);
        assert_eq!(cache_seconds(Some("max-age=0")), MIN_CACHE_SECONDS);
        assert_eq!(cache_seconds(Some("max-age=31536000")), MAX_CACHE_SECONDS);
        assert_eq!(cache_seconds(Some("no-store")), MIN_CACHE_SECONDS);
        assert_eq!(
            cache_seconds(Some("max-age=7200, no-cache")),
            MIN_CACHE_SECONDS
        );
        assert_eq!(cache_seconds(Some("max-age=abc")), DEFAULT_CACHE_SECONDS);
    }

    fn document(client_id: &str, extra: &str) -> Vec<u8> {
        format!(
            "{{\"client_id\":\"{client_id}\",\"client_name\":\"Example Client\",\
             \"redirect_uris\":[\"https://client.example/callback\",\
             \"http://localhost/callback\"]{extra}}}"
        )
        .into_bytes()
    }

    #[test]
    fn a_document_must_name_its_own_url_exactly() {
        let url = url(CLIENT);
        let parsed = ClientMetadata::parse(&url, &document(CLIENT, "")).expect("metadata");
        assert_eq!(parsed.client_name.as_deref(), Some("Example Client"));
        assert_eq!(
            parsed.redirect_uris,
            [
                "https://client.example/callback",
                "http://localhost/callback"
            ]
        );
        for other in [
            "https://client.example/oauth/metadata.json/",
            "https://client.example/oauth/metadata.json?x=1",
            "https://client.example/oauth/metadata",
            "https://CLIENT.example/oauth/metadata.json",
            "https://evil.example/oauth/metadata.json",
            "http://client.example/oauth/metadata.json",
            "",
        ] {
            assert!(
                matches!(
                    ClientMetadata::parse(&url, &document(other, "")),
                    Err(FetchError::Document(_))
                ),
                "{other:?}"
            );
        }
    }

    #[test]
    fn documents_are_validated() {
        let url = url(CLIENT);
        let ok = |body: &str| ClientMetadata::parse(&url, body.as_bytes());
        let with_auth = |method: &str| {
            document(
                CLIENT,
                &format!(",\"token_endpoint_auth_method\":\"{method}\""),
            )
        };
        assert!(ClientMetadata::parse(&url, &with_auth("none")).is_ok());
        for confidential in [
            "private_key_jwt",
            "client_secret_basic",
            "client_secret_post",
        ] {
            assert!(
                ClientMetadata::parse(&url, &with_auth(confidential)).is_err(),
                "{confidential}"
            );
        }
        let many: Vec<String> = (0..=MAX_REDIRECT_URIS)
            .map(|n| format!("\"https://client.example/cb{n}\""))
            .collect();
        for bad in [
            String::new(),
            "not json".to_owned(),
            "[]".to_owned(),
            "\"https://client.example/oauth/metadata.json\"".to_owned(),
            "{}".to_owned(),
            format!("{{\"client_id\":\"{CLIENT}\"}}"),
            format!("{{\"client_id\":\"{CLIENT}\",\"redirect_uris\":[]}}"),
            format!(
                "{{\"client_id\":\"{CLIENT}\",\"redirect_uris\":\"https://client.example/cb\"}}"
            ),
            format!(
                "{{\"client_id\":\"{CLIENT}\",\"redirect_uris\":[\"http://evil.example/cb\"]}}"
            ),
            format!("{{\"client_id\":\"{CLIENT}\",\"redirect_uris\":[\"javascript:alert(1)\"]}}"),
            format!(
                "{{\"client_id\":\"{CLIENT}\",\"redirect_uris\":[\"https://client.example/cb\",\"https://client.example/cb#f\"]}}"
            ),
            format!(
                "{{\"client_id\":\"{CLIENT}\",\"redirect_uris\":[{}]}}",
                many.join(",")
            ),
            r#"{"client_id":42,"redirect_uris":["https://client.example/cb"]}"#.to_owned(),
        ] {
            assert!(ok(&bad).is_err(), "{bad}");
        }
        // Names are cleaned and cut when they come in.
        let named = format!(
            "{{\"client_id\":\"{CLIENT}\",\"client_name\":\"Evil\\u202E{}\",\
             \"redirect_uris\":[\"https://client.example/cb\"]}}",
            "x".repeat(500)
        );
        let name = ok(&named).expect("metadata").client_name.expect("name");
        assert!(name.starts_with("Evilxxx"), "{name}");
        assert_eq!(name.chars().count(), MAX_CLIENT_NAME_CHARS + 1);
    }

    struct TestClock(AtomicI64);

    impl Clock for TestClock {
        fn now(&self) -> UnixSeconds {
            self.0.load(Ordering::SeqCst)
        }
    }

    /// Serves one canned answer and counts how often it was asked.
    struct CountingFetcher {
        answer: Mutex<Result<FetchedDocument, FetchError>>,
        fetches: AtomicUsize,
    }

    impl CountingFetcher {
        fn new(answer: Result<FetchedDocument, FetchError>) -> Arc<Self> {
            Arc::new(CountingFetcher {
                answer: Mutex::new(answer),
                fetches: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl MetadataFetcher for CountingFetcher {
        async fn fetch(&self, _url: &MetadataUrl) -> Result<FetchedDocument, FetchError> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            self.answer.lock().expect("lock").clone()
        }
    }

    fn fetched(cache_control: Option<&str>) -> Result<FetchedDocument, FetchError> {
        Ok(FetchedDocument {
            body: document(CLIENT, ""),
            cache_control: cache_control.map(str::to_owned),
        })
    }

    #[tokio::test]
    async fn documents_are_cached_within_bounds() {
        let clock = Arc::new(TestClock(AtomicI64::new(1_000_000)));
        let fetcher = CountingFetcher::new(fetched(Some("max-age=600")));
        let documents =
            MetadataDocuments::new(fetcher.clone(), Rule::per_minute(100), clock.clone());
        let url = url(CLIENT);
        for _ in 0..5 {
            assert!(documents.get(&url).await.is_ok());
        }
        assert_eq!(fetcher.fetches.load(Ordering::SeqCst), 1);
        clock.0.fetch_add(599, Ordering::SeqCst);
        assert!(documents.get(&url).await.is_ok());
        assert_eq!(fetcher.fetches.load(Ordering::SeqCst), 1);
        clock.0.fetch_add(1, Ordering::SeqCst);
        assert!(documents.get(&url).await.is_ok());
        assert_eq!(
            fetcher.fetches.load(Ordering::SeqCst),
            2,
            "refetched after max-age"
        );
    }

    #[tokio::test]
    async fn failures_are_cached_briefly_and_never_as_success() {
        let clock = Arc::new(TestClock(AtomicI64::new(1_000_000)));
        let fetcher = CountingFetcher::new(Err(FetchError::AddressNotPublic));
        let documents =
            MetadataDocuments::new(fetcher.clone(), Rule::per_minute(100), clock.clone());
        let url = url(CLIENT);
        for _ in 0..5 {
            assert_eq!(documents.get(&url).await, Err(FetchError::AddressNotPublic));
        }
        assert_eq!(fetcher.fetches.load(Ordering::SeqCst), 1);
        *fetcher.answer.lock().expect("lock") = fetched(None);
        clock
            .0
            .fetch_add(FAILURE_CACHE_SECONDS as i64, Ordering::SeqCst);
        assert!(documents.get(&url).await.is_ok());
        assert_eq!(fetcher.fetches.load(Ordering::SeqCst), 2);

        // A document that does not validate is a failure too.
        let wrong = CountingFetcher::new(Ok(FetchedDocument {
            body: document("https://evil.example/metadata.json", ""),
            cache_control: Some("max-age=86400".to_owned()),
        }));
        let documents = MetadataDocuments::new(wrong.clone(), Rule::per_minute(100), clock.clone());
        assert!(matches!(
            documents.get(&url).await,
            Err(FetchError::Document(_))
        ));
        clock
            .0
            .fetch_add(FAILURE_CACHE_SECONDS as i64, Ordering::SeqCst);
        assert!(documents.get(&url).await.is_err());
        assert_eq!(wrong.fetches.load(Ordering::SeqCst), 2, "kept only briefly");
    }

    #[tokio::test]
    async fn fetches_are_budgeted_and_the_cache_is_bounded() {
        let clock = Arc::new(TestClock(AtomicI64::new(1_000_000)));
        let fetcher = CountingFetcher::new(Err(FetchError::Transport));
        let documents = MetadataDocuments::new(fetcher.clone(), Rule::per_minute(3), clock.clone());
        let nth = |n: usize| url(&format!("https://client.example/clients/{n}"));
        for n in 0..3 {
            assert_eq!(documents.get(&nth(n)).await, Err(FetchError::Transport));
        }
        assert_eq!(documents.get(&nth(3)).await, Err(FetchError::Busy));
        assert_eq!(fetcher.fetches.load(Ordering::SeqCst), 3, "the budget held");
        // Cached answers do not need the budget.
        assert_eq!(documents.get(&nth(0)).await, Err(FetchError::Transport));

        let roomy =
            MetadataDocuments::new(fetcher.clone(), Rule::per_minute(100_000), clock.clone());
        for n in 0..MAX_CACHED_DOCUMENTS * 2 {
            let _ = roomy.get(&nth(n)).await;
        }
        assert!(roomy.lock().len() <= MAX_CACHED_DOCUMENTS);
    }
}
