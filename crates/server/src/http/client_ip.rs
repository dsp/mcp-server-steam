//! Which address a request is counted under by the rate limits.
//!
//! By default it is the address of the TCP peer. Behind a reverse proxy
//! that peer is the proxy for every request, so all callers would share
//! one quota. The operator can then name the header in which the proxy
//! reports the caller (`--client-ip-header`).
//!
//! Such a header is only as trustworthy as the proxy that writes it. A
//! proxy appends the address it saw to whatever the client sent, so only
//! the right-most entry is the proxy's own statement; everything to its
//! left is client-controlled and is ignored. Never set the option when
//! clients can reach the server without passing the proxy: they could then
//! choose their own address and escape the limits.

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

/// Where the client address comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientIpSource {
    /// The header a trusted reverse proxy reports the caller in; `None`
    /// to use the TCP peer.
    pub header: Option<HeaderName>,
}

impl ClientIpSource {
    /// The address to attribute a request to.
    ///
    /// With a header configured, the right-most address in it wins. When
    /// the header is missing or its last entry is not an address, the
    /// proxy did not vouch for anyone and the peer address is used.
    pub(crate) fn resolve(&self, headers: &HeaderMap, peer: Option<IpAddr>) -> IpAddr {
        self.header
            .as_ref()
            .and_then(|name| right_most_address(headers, name))
            .or(peer)
            .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
    }
}

/// The last entry of a comma-separated address list, taking the last
/// header line when the header is repeated.
fn right_most_address(headers: &HeaderMap, name: &HeaderName) -> Option<IpAddr> {
    let last_line = headers.get_all(name).iter().next_back()?.to_str().ok()?;
    let entry = last_line.rsplit(',').next()?.trim();
    parse_address(entry)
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

    fn source() -> ClientIpSource {
        ClientIpSource {
            header: Some(HeaderName::from_static("x-forwarded-for")),
        }
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("address")
    }

    #[test]
    fn the_peer_is_used_unless_a_header_is_configured() {
        let headers = forwarded(&["198.51.100.7"]);
        let default = ClientIpSource::default();
        assert_eq!(default.resolve(&headers, Some(PEER)), PEER);
        assert_eq!(
            default.resolve(&headers, None),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        );
    }

    #[test]
    fn the_right_most_entry_is_the_one_the_proxy_wrote() {
        let source = source();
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
    }

    #[test]
    fn a_missing_or_malformed_header_falls_back_to_the_peer() {
        let source = source();
        let cases: [&[&str]; 5] = [
            &[],
            &[""],
            &["unknown"],
            &["198.51.100.7, unknown"],
            &["198.51.100.7,"],
        ];
        for lines in cases {
            assert_eq!(
                source.resolve(&forwarded(lines), Some(PEER)),
                PEER,
                "{lines:?}"
            );
        }
    }
}
