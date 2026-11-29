//! Helpers shared by the integration tests.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use steam_mcp_client::{ApiKey, HttpConfig, RateLimit, RetryPolicy, Upstream, Url};
use steam_mcp_core::model::Region;
use wiremock::{MockServer, ResponseTemplate};

pub const STEAM_KEY: &str = "0123456789ABCDEF0123456789ABCDEF";
pub const ITAD_KEY: &str = "itad-secret-5f2c9a7e41";

pub fn steam_key() -> ApiKey {
    ApiKey::new(STEAM_KEY).expect("non-empty key")
}

/// Reads a fixture relative to `tests/fixtures`.
pub fn fixture(name: &str) -> serde_json::Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("cannot read fixture {}: {err}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("fixture {} is not JSON: {err}", path.display()))
}

/// A 200 response carrying a fixture.
pub fn ok(name: &str) -> ResponseTemplate {
    json(200, fixture(name))
}

pub fn json(status: u16, body: serde_json::Value) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(body)
}

/// Retries that do not slow the tests down.
pub fn fast_http() -> HttpConfig {
    HttpConfig {
        retry: RetryPolicy {
            max_attempts: 2,
            base_delay: Duration::from_millis(2),
            max_delay: Duration::from_millis(20),
        },
        ..HttpConfig::default()
    }
}

/// An upstream pointed at a mock server, with limits loose enough that
/// tests exercise behaviour rather than pacing.
pub fn upstream(server: &MockServer, service: &'static str) -> Arc<Upstream> {
    let limit = RateLimit {
        burst: 1_000,
        per_second: 1_000.0,
        max_concurrent: 8,
        max_wait: Duration::from_secs(1),
    };
    Arc::new(
        Upstream::new(
            service,
            Url::parse(&server.uri()).expect("mock server URL"),
            limit,
            &fast_http(),
        )
        .expect("upstream"),
    )
}

pub fn region(country: &str, language: &str) -> Region {
    Region {
        country: country.to_owned(),
        language: language.to_owned(),
    }
}

/// Every request the server received for `path`, as (query pairs, headers).
pub async fn requests_to(server: &MockServer, path: &str) -> Vec<wiremock::Request> {
    server
        .received_requests()
        .await
        .expect("request recording is on")
        .into_iter()
        .filter(|request| request.url.path() == path)
        .collect()
}

pub fn query(request: &wiremock::Request, name: &str) -> Option<String> {
    request
        .url
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}
