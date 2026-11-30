//! Which address a request is counted under by the rate limits.
//!
//! By default it is the address of the TCP peer. Behind a reverse proxy
//! that peer is the proxy for every request, so all callers share one
//! quota. The operator can then name the header in which the proxy reports
//! the caller (`--client-ip-header`).
//!
//! Such a header is only as trustworthy as the proxies that write it. Each
//! proxy appends the address it saw to whatever arrived, so entries are
//! counted from the right: the last one is the statement of the proxy next
//! to this server, the one before it the statement of the proxy in front
//! of that one, and so on. `--client-ip-hops` says how many proxies the
//! operator runs in a row (1 unless there is a CDN in front of the proxy),
//! and that entry is used. Everything further left is client-controlled
//! and ignored.
//!
//! - A header with fewer entries than hops came in without passing every
//!   proxy. Its last entry is used: it is the one statement that is known
//!   to come from the operator's own proxy.
//! - A missing header, or a chosen entry that is not an address, means no
//!   proxy vouched for anyone, and the peer address is used.
//!
//! Never set the option when clients can reach the server, or an inner
//! proxy, without passing the proxies in front: they could then choose
//! their own address and escape the limits.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use http::{HeaderMap, HeaderName};

/// The address a request is attributed to. Inserted into the request
/// extensions by [`attribute`]; used for rate limiting only, never for
/// authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClientIp(pub IpAddr);

impl ClientIp {
    /// The attribution of a request, or the unspecified address when the
    /// middleware did not run (a router served without connection info,
    /// as in some tests). All such requests then share one quota, which is
    /// the cautious direction.
    pub(crate) fn of(request: &Request) -> IpAddr {
        request
            .extensions()
            .get::<ClientIp>()
            .map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |ip| ip.0)
    }
}

/// What a caller is counted under by limits and caps: an IPv4 address, or
/// the /56 of an IPv6 address. IPv4-mapped IPv6 addresses count as their
/// IPv4 address.
///
/// A /56 is what an internet provider commonly delegates to one home
/// line, and one subscriber controls every address in it: counting per
/// address, or per /64, would hand such a caller 256 identities or more.
/// Larger sites that get a /48 still count as 256 callers; that is the
/// price of not lumping neighbours together at providers that delegate
/// less.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CallerKey {
    V4([u8; 4]),
    V6Prefix([u8; 7]),
}

impl From<IpAddr> for CallerKey {
    fn from(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => CallerKey::V4(v4.octets()),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => CallerKey::V4(v4.octets()),
                None => {
                    let mut prefix = [0u8; 7];
                    prefix.copy_from_slice(&v6.octets()[..7]);
                    CallerKey::V6Prefix(prefix)
                }
            },
        }
    }
}

/// Where the client address comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientIpSource {
    /// The header a trusted reverse proxy reports the caller in; `None`
    /// to use the TCP peer.
    pub header: Option<HeaderName>,
    /// Which entry of the header counts, from the right: the number of
    /// trusted proxies in a row. `1` is the last entry; `0` is read as 1.
    pub hops: usize,
}

impl Default for ClientIpSource {
    fn default() -> Self {
        ClientIpSource {
            header: None,
            hops: 1,
        }
    }
}

impl ClientIpSource {
    /// Whether requests of different callers are attributed to different
    /// addresses. Without a header every request behind a proxy counts as
    /// the proxy, and limits per address are limits for everybody.
    pub fn tells_callers_apart(&self) -> bool {
        self.header.is_some()
    }

    /// The address to attribute a request to.
    pub(crate) fn resolve(&self, headers: &HeaderMap, peer: Option<IpAddr>) -> IpAddr {
        self.header
            .as_ref()
            .and_then(|name| vouched_address(headers, name, self.hops.max(1)))
            .or(peer)
            .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
    }
}

/// The entry `hops` from the right of the address list in header `name`,
/// or the last entry when the list is shorter. A repeated header is one
/// list, in the order of its lines.
///
/// Splits on raw bytes before UTF-8 decoding so non-UTF-8 `obs-text` bytes
/// sent by an untrusted caller on the left cannot invalidate the
/// proxy-vouched entry on the right.
fn vouched_address(headers: &HeaderMap, name: &HeaderName, hops: usize) -> Option<IpAddr> {
    let mut entries: Vec<&[u8]> = Vec::new();
    for line in headers.get_all(name) {
        entries.extend(line.as_bytes().split(|&b| b == b','));
    }
    let chosen = if entries.len() >= hops {
        entries.get(entries.len() - hops)
    } else {
        entries.last()
    };
    chosen
        .copied()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .map(str::trim)
        .and_then(parse_address)
}

/// An address as proxies write it: bare, `[v6]`, or with a port.
fn parse_address(entry: &str) -> Option<IpAddr> {
    if let Ok(ip) = entry.parse::<IpAddr>() {
        return Some(ip);
    }
    if let Ok(socket) = entry.parse::<SocketAddr>() {
        return Some(socket.ip());
    }
    entry
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .and_then(|inner| inner.parse::<IpAddr>().ok())
}

/// Middleware: records the address a request is attributed to.
pub(crate) async fn attribute(
    State(source): State<Arc<ClientIpSource>>,
    mut request: Request,
    next: Next,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(address)| address.ip());
    let ip = source.resolve(request.headers(), peer);
    request.extensions_mut().insert(ClientIp(ip));
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;

    const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

    fn forwarded(lines: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for line in lines {
            headers.append(
                "x-forwarded-for",
                HeaderValue::from_str(line).expect("header"),
            );
        }
        headers
    }

    fn source(hops: usize) -> ClientIpSource {
        ClientIpSource {
            header: Some(HeaderName::from_static("x-forwarded-for")),
            hops,
        }
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("address")
    }

    #[test]
    fn the_peer_is_used_unless_a_header_is_configured() {
        let headers = forwarded(&["198.51.100.7"]);
        let default = ClientIpSource::default();
        assert!(!default.tells_callers_apart());
        assert!(source(1).tells_callers_apart());
        assert_eq!(default.resolve(&headers, Some(PEER)), PEER);
        assert_eq!(
            default.resolve(&headers, None),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        );
    }

    #[test]
    fn the_right_most_entry_is_the_one_the_proxy_wrote() {
        let source = source(1);
        let cases: [(&[&str], &str); 7] = [
            (&["198.51.100.7"], "198.51.100.7"),
            // A client can prepend whatever it likes.
            (&["127.0.0.1, 198.51.100.7"], "198.51.100.7"),
            (&["1.2.3.4,5.6.7.8 ,  198.51.100.7 "], "198.51.100.7"),
            (&["127.0.0.1", "198.51.100.7"], "198.51.100.7"),
            (&["2001:db8::1"], "2001:db8::1"),
            (&["[2001:db8::1]:4711"], "2001:db8::1"),
            (&["198.51.100.7:4711"], "198.51.100.7"),
        ];
        for (lines, expected) in cases {
            assert_eq!(
                source.resolve(&forwarded(lines), Some(PEER)),
                ip(expected),
                "{lines:?}"
            );
        }
        // Zero hops is not "trust nothing in particular": it is one.
        let zero = self::source(0);
        assert_eq!(
            zero.resolve(&forwarded(&["127.0.0.1, 198.51.100.7"]), Some(PEER)),
            ip("198.51.100.7")
        );
    }

    #[test]
    fn with_more_proxies_in_a_row_the_entry_of_the_outermost_one_counts() {
        // client -> CDN -> proxy -> server: the CDN appended the client,
        // the proxy appended the CDN.
        let two = source(2);
        let cases: [(&[&str], &str); 5] = [
            (&["198.51.100.7, 192.0.2.10"], "198.51.100.7"),
            // What the client sent itself is further left and ignored.
            (&["127.0.0.1, 198.51.100.7, 192.0.2.10"], "198.51.100.7"),
            (&["127.0.0.1", "198.51.100.7", "192.0.2.10"], "198.51.100.7"),
            (&["127.0.0.1, 198.51.100.7", "192.0.2.10"], "198.51.100.7"),
            // A request that skipped the CDN: only the proxy's statement
            // exists, and it is the one that is used.
            (&["203.0.113.9"], "203.0.113.9"),
        ];
        for (lines, expected) in cases {
            assert_eq!(
                two.resolve(&forwarded(lines), Some(PEER)),
                ip(expected),
                "{lines:?}"
            );
        }
        let three = source(3);
        assert_eq!(
            three.resolve(
                &forwarded(&["9.9.9.9, 198.51.100.7, 192.0.2.10, 192.0.2.20"]),
                None
            ),
            ip("198.51.100.7")
        );
    }

    #[test]
    fn a_missing_or_malformed_header_falls_back_to_the_peer() {
        let cases: [&[&str]; 5] = [
            &[],
            &[""],
            &["unknown"],
            &["198.51.100.7, unknown"],
            &["198.51.100.7,"],
        ];
        for lines in cases {
            assert_eq!(
                source(1).resolve(&forwarded(lines), Some(PEER)),
                PEER,
                "{lines:?}"
            );
        }
        // The chosen entry has to be an address; a neighbour is not taken
        // in its place.
        assert_eq!(
            source(2).resolve(&forwarded(&["unknown, 192.0.2.10"]), Some(PEER)),
            PEER
        );
        // An opaque byte in the chosen entry falls back to the peer.
        let mut headers = forwarded(&["198.51.100.7"]);
        headers.append(
            "x-forwarded-for",
            HeaderValue::from_bytes(b"\xff").expect("opaque bytes are a header value"),
        );
        assert_eq!(source(1).resolve(&headers, Some(PEER)), PEER);
        // Untrusted opaque bytes on the left must not defeat the proxy-vouched
        // address appended on the right.
        let mut poisoned = HeaderMap::new();
        poisoned.append(
            "x-forwarded-for",
            HeaderValue::from_bytes(b"\xff, 198.51.100.7").expect("header"),
        );
        assert_eq!(source(1).resolve(&poisoned, Some(PEER)), ip("198.51.100.7"));
    }
}
