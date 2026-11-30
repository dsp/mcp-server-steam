//! Bounds on what a caller can keep open, and a quiet log for refusals.
//!
//! Three small things that apply before anybody has proved anything:
//!
//! - A request body has [`BODY_READ_TIMEOUT`] to arrive ([`bound_body`]
//!   for the MCP endpoint; the OAuth endpoints read their bodies under the
//!   same limit). The header timeout of the connection does not cover the
//!   body, so without this a peer could keep a request, and its connection
//!   slot, open by sending one byte at a time.
//! - One caller address can have a limited number of requests in progress
//!   ([`InFlight`]), so that a single address cannot occupy every
//!   connection slot. This needs callers to be told apart: it is only
//!   installed when a proxy reports the caller's address. Without that,
//!   every request counts as the proxy, and a cap per address would be a
//!   small cap for everybody.
//! - Requests that are refused are logged at `debug`, with a summary at
//!   `info` at most once a minute ([`RefusalSummary`]). Anybody can cause
//!   refusals, at any rate, and they must not be able to fill the log.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use http::{HeaderValue, StatusCode, header};
use tokio::time::Instant;

use super::client_ip::{CallerKey, ClientIp};

/// How long a request body may take to arrive.
pub const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Requests one caller address can have in progress at a time, when
/// callers can be told apart. Generous on purpose: all users of a hosted
/// client reach the server from the few addresses of that client.
pub const DEFAULT_MAX_REQUESTS_PER_CALLER: usize = 64;

/// How often refusals are summarized in the log.
const SUMMARY_INTERVAL: Duration = Duration::from_secs(60);

/// Whether a response is an event stream, whose body is still being
/// produced when the handler returns. Other bodies are complete in memory.
pub(crate) fn is_event_stream(response: &Response) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"))
}

// ---------------------------------------------------------------------------
// Body deadline
// ---------------------------------------------------------------------------

/// Middleware: gives the request body `time_limit` to arrive, and answers
/// `408` when it does not.
pub(crate) async fn bound_body(
    State(time_limit): State<Duration>,
    request: Request,
    next: Next,
) -> Response {
    let (parts, body) = request.into_parts();
    let deadline = Instant::now() + time_limit;
    let late = Arc::new(AtomicBool::new(false));
    let flag = late.clone();
    let chunks = futures_util::stream::unfold(Some(body.into_data_stream()), move |stream| {
        let flag = flag.clone();
        async move {
            let mut stream = stream?;
            match tokio::time::timeout_at(deadline, stream.next()).await {
                Ok(Some(chunk)) => Some((chunk.map_err(std::io::Error::other), Some(stream))),
                Ok(None) => None,
                Err(_) => {
                    flag.store(true, Ordering::Relaxed);
                    let error = std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "the request body did not arrive in time",
                    );
                    Some((Err(error), None))
                }
            }
        }
    });
    let response = next
        .run(Request::from_parts(parts, Body::from_stream(chunks)))
        .await;
    if late.load(Ordering::Relaxed) {
        // Whatever the handler made of the broken body, this is the answer.
        return (
            StatusCode::REQUEST_TIMEOUT,
            [(header::CONNECTION, HeaderValue::from_static("close"))],
            "Request Timeout: the request body did not arrive in time.",
        )
            .into_response();
    }
    response
}

// ---------------------------------------------------------------------------
// Requests in progress per caller
// ---------------------------------------------------------------------------

/// Counts the requests each caller has in progress.
#[derive(Debug)]
pub(crate) struct InFlight {
    cap: usize,
    /// Only callers with a request in progress have an entry, so the map
    /// is never larger than the number of connections.
    counts: Mutex<HashMap<CallerKey, usize>>,
}

/// One request in progress. Dropping it frees the place.
#[derive(Debug)]
pub(crate) struct Admission {
    table: Arc<InFlight>,
    key: CallerKey,
}

impl InFlight {
    pub(crate) fn new(cap: usize) -> Arc<Self> {
        Arc::new(InFlight {
            cap: cap.max(1),
            counts: Mutex::new(HashMap::new()),
        })
    }

    /// A place for one more request of `caller`, unless it has `cap` in
    /// progress already.
    pub(crate) fn admit(self: &Arc<Self>, caller: IpAddr) -> Option<Admission> {
        let key = CallerKey::from(caller);
        let mut counts = self.lock();
        let count = counts.entry(key).or_insert(0);
        if *count >= self.cap {
            return None;
        }
        *count += 1;
        Some(Admission {
            table: self.clone(),
            key,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<CallerKey, usize>> {
        self.counts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let mut counts = self.table.lock();
        if let Some(count) = counts.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.key);
            }
        }
    }
}

/// Middleware: refuses a request when its caller has too many in progress.
/// The place is held until the response is complete, including a stream.
pub(crate) async fn limit_in_flight(
    State(table): State<Arc<InFlight>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(admission) = table.admit(ClientIp::of(&request)) else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, HeaderValue::from_static("1"))],
            "Too Many Requests: too many requests from this address are in progress.",
        )
            .into_response();
    };
    let response = next.run(request).await;
    if !is_event_stream(&response) {
        return response;
    }
    let (parts, body) = response.into_parts();
    let held = body.into_data_stream().map(move |chunk| {
        let _in_progress = &admission;
        chunk
    });
    Response::from_parts(parts, Body::from_stream(held))
}

// ---------------------------------------------------------------------------
// Refusals in the log
// ---------------------------------------------------------------------------

/// Decides when refused requests are worth a line at `info`.
#[derive(Debug, Default)]
pub(crate) struct RefusalSummary {
    state: Mutex<Tally>,
}

#[derive(Debug, Default)]
struct Tally {
    unreported: u64,
    reported_at: Option<Instant>,
}

impl RefusalSummary {
    /// Counts one refused request. Returns the number refused since the
    /// last report when a report is due: at the first refusal, and after
    /// that at most once per [`SUMMARY_INTERVAL`].
    pub(crate) fn record(&self, now: Instant) -> Option<u64> {
        let mut tally = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        tally.unreported += 1;
        let due = tally
            .reported_at
            .is_none_or(|at| now.saturating_duration_since(at) >= SUMMARY_INTERVAL);
        due.then(|| {
            tally.reported_at = Some(now);
            std::mem::take(&mut tally.unreported)
        })
    }
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::middleware::from_fn_with_state;
    use axum::routing::{get, post};
    use tokio::sync::Notify;
    use tower::ServiceExt;

    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("address")
    }

    #[test]
    fn a_caller_has_a_bounded_number_of_requests_in_progress() {
        let table = InFlight::new(2);
        let caller = ip("198.51.100.7");
        let first = table.admit(caller).expect("first");
        let second = table.admit(caller).expect("second");
        assert!(table.admit(caller).is_none());
        // Somebody else is not affected.
        let other = table.admit(ip("203.0.113.9")).expect("another caller");
        // A place that is given back can be taken again.
        drop(first);
        let third = table.admit(caller).expect("after one finished");
        assert!(table.admit(caller).is_none());
        drop((second, third, other));
        assert!(table.lock().is_empty(), "nothing is kept for idle callers");
    }

    #[test]
    fn the_addresses_of_one_ipv6_line_are_one_caller() {
        let table = InFlight::new(1);
        let _held = table.admit(ip("2001:db8:77:1::1")).expect("first");
        assert!(table.admit(ip("2001:db8:77:ff::2")).is_none(), "same /56");
        assert!(table.admit(ip("2001:db8:77:100::1")).is_some(), "another");
        // A cap of zero would refuse everything; it is read as one.
        let never_zero = InFlight::new(0);
        assert!(never_zero.admit(ip("198.51.100.7")).is_some());
    }

    #[test]
    fn refusals_are_reported_at_once_and_then_once_a_minute() {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("runtime")
            .block_on(async {
                let summary = RefusalSummary::default();
                let start = Instant::now();
                assert_eq!(summary.record(start), Some(1));
                for _ in 0..500 {
                    assert_eq!(summary.record(start + Duration::from_secs(59)), None);
                }
                assert_eq!(summary.record(start + Duration::from_secs(60)), Some(501));
                assert_eq!(summary.record(start + Duration::from_secs(61)), None);
                assert_eq!(summary.record(start + Duration::from_secs(120)), Some(2));
            });
    }

    #[tokio::test]
    async fn requests_beyond_the_cap_are_refused_until_one_finishes() {
        let table = InFlight::new(1);
        let gate = Arc::new(Notify::new());
        let app = Router::new()
            .route(
                "/",
                get({
                    let gate = gate.clone();
                    move || async move {
                        gate.notified().await;
                        "done"
                    }
                }),
            )
            .layer(from_fn_with_state(table.clone(), limit_in_flight));
        let request = || {
            http::Request::get("/")
                .body(Body::empty())
                .expect("request")
        };

        // One request is in progress, held open by its handler.
        let first = tokio::spawn(app.clone().oneshot(request()));
        while table.lock().is_empty() {
            tokio::task::yield_now().await;
        }
        // A second from the same caller is turned away at once.
        let second = app.clone().oneshot(request()).await.expect("response");
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(second.headers()[header::RETRY_AFTER], "1");
        // When the first is done there is room again.
        gate.notify_one();
        let first = first.await.expect("no panic").expect("response");
        assert_eq!(first.status(), StatusCode::OK);
        assert!(table.lock().is_empty());
        gate.notify_one();
        let third = app.oneshot(request()).await.expect("response");
        assert_eq!(third.status(), StatusCode::OK);
    }

    async fn echo(body: axum::body::Bytes) -> axum::body::Bytes {
        body
    }

    fn bounded(time_limit: Duration) -> Router {
        Router::new()
            .route("/", post(echo))
            .layer(from_fn_with_state(time_limit, bound_body))
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_arrives_in_time_passes_untouched() {
        let request = http::Request::post("/")
            .body(Body::from("hello"))
            .expect("request");
        let response = bounded(BODY_READ_TIMEOUT)
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .expect("body");
        assert_eq!(&body[..], b"hello");
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_dribbles_in_is_cut_off_at_the_deadline() {
        // One byte every nine seconds: never idle for long, never done.
        let slow = futures_util::stream::iter(0..100).then(|_| async {
            tokio::time::sleep(Duration::from_secs(9)).await;
            Ok::<_, std::io::Error>(vec![b'x'])
        });
        let request = http::Request::post("/")
            .body(Body::from_stream(slow))
            .expect("request");
        let started = Instant::now();
        let response = bounded(BODY_READ_TIMEOUT)
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(started.elapsed(), BODY_READ_TIMEOUT);
        assert_eq!(response.headers()[header::CONNECTION], "close");
    }
}
