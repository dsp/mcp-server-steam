//! The world around the server in the OAuth tests: a stand-in for Steam,
//! a browser with a cookie jar, and the server itself, composed exactly as
//! the binary composes it.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Request, State};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use clap::Parser;
use mcp_server_steam::bootstrap::{self, Backend, Overrides};
use mcp_server_steam::config::{Cli, Config, Transport};
use mcp_server_steam::http::oauth::cimd::{
    FetchError, FetchedDocument, MetadataFetcher, MetadataUrl,
};
use mcp_server_steam::http::oauth::ratelimit::{Limits, Rule};
use mcp_server_steam::{app, http};
use reqwest::{Response, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use steam_mcp_client::BaseUrls;
use steam_mcp_core::SteamId;
use steam_mcp_core::ports::Clock;
use steam_mcp_core::testing::FixedClock;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::common::{MODERN, PATIENCE, request};

/// When the tests take place: 2027-01-15, 08:00 UTC.
pub const T0: i64 = 1_800_000_000;

pub const STEAM_OP_ENDPOINT: &str = "https://steamcommunity.com/openid/login";
const OPENID_NS: &str = "http://specs.openid.net/auth/2.0";
const SIGNED_FIELDS: &str =
    "signed,op_endpoint,claimed_id,identity,return_to,response_nonce,assoc_handle";

/// A redirect URI of a hosted client.
pub const WEB_REDIRECT: &str = "https://claude.ai/api/mcp/auth_callback";

pub fn third_user() -> SteamId {
    SteamId::new(76_561_197_960_287_932).expect("valid test id")
}

// ---------------------------------------------------------------------------
// Steam
// ---------------------------------------------------------------------------

/// A positive OpenID assertion, as the query parameters Steam appends to
/// `return_to`. Tests bend its fields to forge one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assertion {
    pub return_to: String,
    pub op_endpoint: String,
    pub claimed_id: String,
    pub identity: String,
    pub nonce: String,
    pub signed: String,
    pub sig: String,
}

impl Assertion {
    fn params(&self) -> Vec<(&'static str, &str)> {
        vec![
            ("openid.ns", OPENID_NS),
            ("openid.mode", "id_res"),
            ("openid.op_endpoint", &self.op_endpoint),
            ("openid.claimed_id", &self.claimed_id),
            ("openid.identity", &self.identity),
            ("openid.return_to", &self.return_to),
            ("openid.response_nonce", &self.nonce),
            ("openid.assoc_handle", "1234567890"),
            ("openid.signed", &self.signed),
            ("openid.sig", &self.sig),
        ]
    }

    /// The URL the browser is sent back to.
    pub fn callback(&self) -> String {
        self.callback_at(&self.return_to)
    }

    /// The assertion delivered to the callback of another transaction.
    pub fn callback_at(&self, return_to: &str) -> String {
        let mut url = Url::parse(return_to).expect("return_to is a URL");
        url.query_pairs_mut().extend_pairs(self.params());
        url.into()
    }
}

#[derive(Default)]
struct SteamState {
    /// Assertions Steam made and has not been asked to confirm yet.
    issued: Vec<Assertion>,
    personas: HashMap<u64, String>,
    confirmations: usize,
    api_calls: usize,
    serial: u64,
}

/// Stands in for Steam: the OpenID confirmation endpoint and the one Web
/// API method the sign-in pages use.
pub struct FakeSteam {
    address: SocketAddr,
    clock: Arc<FixedClock>,
    state: Arc<Mutex<SteamState>>,
}

impl FakeSteam {
    pub async fn start(clock: Arc<FixedClock>) -> Arc<Self> {
        let state = Arc::new(Mutex::new(SteamState::default()));
        let app = Router::new()
            .route("/openid/login", post(confirm))
            .route("/ISteamUser/GetPlayerSummaries/v2/", get(player_summaries))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("local address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        Arc::new(FakeSteam {
            address,
            clock,
            state,
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, SteamState> {
        self.state.lock().expect("lock")
    }

    pub fn base(&self) -> Url {
        Url::parse(&format!("http://{}", self.address)).expect("url")
    }

    pub fn openid_endpoint(&self) -> Url {
        Url::parse(&format!("http://{}/openid/login", self.address)).expect("url")
    }

    pub fn set_persona(&self, user: SteamId, name: &str) {
        self.state().personas.insert(user.as_u64(), name.to_owned());
    }

    /// A well-formed assertion that `user` signed in for `return_to`.
    /// Steam does not know it until it is [`issue`](Self::issue)d.
    pub fn assertion(&self, return_to: &str, user: SteamId) -> Assertion {
        let serial = {
            let mut state = self.state();
            state.serial += 1;
            state.serial
        };
        let issued_at = jiff::Timestamp::from_second(self.clock.now()).expect("timestamp");
        let claimed_id = format!("https://steamcommunity.com/openid/id/{user}");
        Assertion {
            return_to: return_to.to_owned(),
            op_endpoint: STEAM_OP_ENDPOINT.to_owned(),
            identity: claimed_id.clone(),
            claimed_id,
            nonce: format!("{issued_at}unique{serial}"),
            signed: SIGNED_FIELDS.to_owned(),
            sig: format!("c2lnbmF0dXJl{serial}="),
        }
    }

    /// Makes Steam confirm `assertion`, once.
    pub fn issue(&self, assertion: &Assertion) {
        self.state().issued.push(assertion.clone());
    }

    /// `user` signs in at Steam: the URL the browser comes back with.
    pub fn sign_in(&self, return_to: &str, user: SteamId) -> String {
        let assertion = self.assertion(return_to, user);
        self.issue(&assertion);
        assertion.callback()
    }

    /// How often the server asked Steam to confirm an assertion.
    pub fn confirmations(&self) -> usize {
        self.state().confirmations
    }

    /// How often the server called the Steam Web API.
    pub fn api_calls(&self) -> usize {
        self.state().api_calls
    }
}

/// `check_authentication`: true for an assertion Steam made, once.
async fn confirm(State(state): State<Arc<Mutex<SteamState>>>, body: String) -> String {
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect();
    let field = |name: &str| form.get(name).cloned().unwrap_or_default();
    let presented = Assertion {
        return_to: field("openid.return_to"),
        op_endpoint: field("openid.op_endpoint"),
        claimed_id: field("openid.claimed_id"),
        identity: field("openid.identity"),
        nonce: field("openid.response_nonce"),
        signed: field("openid.signed"),
        sig: field("openid.sig"),
    };
    let mut state = state.lock().expect("lock");
    state.confirmations += 1;
    let known = state
        .issued
        .iter()
        .position(|issued| *issued == presented)
        .filter(|_| field("openid.mode") == "check_authentication");
    let valid = known.is_some();
    if let Some(index) = known {
        state.issued.remove(index);
    }
    format!("ns:{OPENID_NS}\nis_valid:{valid}\n")
}

async fn player_summaries(
    State(state): State<Arc<Mutex<SteamState>>>,
    request: Request,
) -> ([(header::HeaderName, &'static str); 1], String) {
    let query = request.uri().query().unwrap_or_default().to_owned();
    let id = url::form_urlencoded::parse(query.as_bytes())
        .find(|(name, _)| name == "steamids")
        .and_then(|(_, value)| value.parse::<u64>().ok());
    let mut state = state.lock().expect("lock");
    state.api_calls += 1;
    let players: Vec<Value> = id
        .and_then(|id| state.personas.get(&id).map(|name| (id, name)))
        .map(|(id, name)| {
            json!({ "steamid": id.to_string(), "personaname": name, "communityvisibilitystate": 3 })
        })
        .into_iter()
        .collect();
    (
        [(header::CONTENT_TYPE, "application/json")],
        json!({ "response": { "players": players } }).to_string(),
    )
}

// ---------------------------------------------------------------------------
// Client metadata documents
// ---------------------------------------------------------------------------

/// Stands in for the web: what is published at which metadata URL.
#[derive(Default)]
pub struct Documents {
    published: Mutex<HashMap<String, Result<FetchedDocument, FetchError>>>,
    fetches: AtomicUsize,
}

impl Documents {
    pub fn publish(&self, url: &str, document: &Value) {
        self.published.lock().expect("lock").insert(
            url.to_owned(),
            Ok(FetchedDocument {
                body: document.to_string().into_bytes(),
                cache_control: None,
            }),
        );
    }

    pub fn fail(&self, url: &str, error: FetchError) {
        self.published
            .lock()
            .expect("lock")
            .insert(url.to_owned(), Err(error));
    }

    pub fn fetches(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl MetadataFetcher for Documents {
    async fn fetch(&self, url: &MetadataUrl) -> Result<FetchedDocument, FetchError> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        self.published
            .lock()
            .expect("lock")
            .get(url.as_str())
            .cloned()
            .unwrap_or(Err(FetchError::Status(404)))
    }
}

// ---------------------------------------------------------------------------
// The browser
// ---------------------------------------------------------------------------

pub fn form_body(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

/// A user's browser: keeps cookies, never follows a redirect by itself.
pub struct Browser {
    http: reqwest::Client,
    /// In the order they were set, which is the order browsers send them
    /// in (RFC 6265, section 5.4).
    cookies: Mutex<Vec<(String, String)>>,
}

impl Default for Browser {
    fn default() -> Self {
        Browser::new()
    }
}

impl Browser {
    pub fn new() -> Self {
        Browser {
            http: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(PATIENCE)
                .build()
                .expect("http client"),
            cookies: Mutex::new(Vec::new()),
        }
    }

    /// The cookies by name.
    pub fn cookies(&self) -> BTreeMap<String, String> {
        self.cookies.lock().expect("lock").iter().cloned().collect()
    }

    pub fn set_cookie(&self, name: &str, value: &str) {
        let mut cookies = self.cookies.lock().expect("lock");
        match cookies.iter_mut().find(|(known, _)| known == name) {
            Some((_, known)) => value.clone_into(known),
            None => cookies.push((name.to_owned(), value.to_owned())),
        }
    }

    fn with_cookies(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let cookies = self.cookies.lock().expect("lock");
        if cookies.is_empty() {
            return builder;
        }
        let line = cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        builder.header(header::COOKIE, line)
    }

    fn remember(&self, response: &Response) {
        for line in response.headers().get_all(header::SET_COOKIE) {
            let line = line.to_str().expect("cookie text");
            let (pair, attributes) = line.split_once(';').unwrap_or((line, ""));
            let (name, value) = pair.split_once('=').expect("name=value");
            if value.is_empty() || attributes.contains("Max-Age=0") {
                self.cookies
                    .lock()
                    .expect("lock")
                    .retain(|(known, _)| known != name);
            } else {
                self.set_cookie(name, value);
            }
        }
    }

    pub async fn get(&self, url: &str) -> Response {
        let response = self
            .with_cookies(self.http.get(url))
            .send()
            .await
            .expect("the server answers");
        self.remember(&response);
        response
    }

    /// Submits a form the way a browser does from the consent page, whose
    /// `no-referrer` policy blanks the origin.
    pub async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Response {
        self.post_form_with(url, form, &[("origin", "null")]).await
    }

    pub async fn post_form_with(
        &self,
        url: &str,
        form: &[(&str, &str)],
        headers: &[(&'static str, &str)],
    ) -> Response {
        let mut builder = self
            .http
            .post(url)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form_body(form));
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let response = self
            .with_cookies(builder)
            .send()
            .await
            .expect("the server answers");
        self.remember(&response);
        response
    }
}

// ---------------------------------------------------------------------------
// Reading responses
// ---------------------------------------------------------------------------

pub fn header_text<'r>(response: &'r Response, name: &str) -> Option<&'r str> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
}

pub fn location(response: &Response) -> String {
    header_text(response, "location")
        .unwrap_or_else(|| panic!("a Location header, got {}", response.status()))
        .to_owned()
}

pub fn query_of(url: &str) -> HashMap<String, String> {
    Url::parse(url)
        .unwrap_or_else(|_| panic!("a URL, got {url}"))
        .query_pairs()
        .into_owned()
        .collect()
}

/// A URL without its query.
pub fn base_of(url: &str) -> String {
    let mut url = Url::parse(url).unwrap_or_else(|_| panic!("a URL, got {url}"));
    url.set_query(None);
    url.into()
}

pub async fn json_body(response: Response) -> Value {
    let status = response.status();
    let body = response.text().await.expect("a body");
    serde_json::from_str(&body).unwrap_or_else(|_| panic!("JSON expected, got {status}: {body}"))
}

/// Status and page text of an HTML answer, with the checks every page of
/// the flow has to pass.
pub async fn page(response: Response) -> (StatusCode, String) {
    let status = response.status();
    assert!(
        header_text(&response, "content-type").is_some_and(|kind| kind.starts_with("text/html")),
        "an HTML page, got {status}"
    );
    assert_eq!(header_text(&response, "cache-control"), Some("no-store"));
    assert_eq!(header_text(&response, "x-frame-options"), Some("DENY"));
    assert_eq!(
        header_text(&response, "referrer-policy"),
        Some("no-referrer")
    );
    assert_eq!(
        header_text(&response, "x-content-type-options"),
        Some("nosniff")
    );
    assert_eq!(
        header_text(&response, "content-security-policy"),
        Some(
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
             frame-ancestors 'none'; base-uri 'none'"
        )
    );
    assert!(
        header_text(&response, "access-control-allow-origin").is_none(),
        "pages are not readable from other origins"
    );
    assert!(
        header_text(&response, "location").is_none(),
        "a page sends the browser nowhere"
    );
    let body = response.text().await.expect("a body");
    assert!(
        body.contains("This site is not affiliated with Valve or Steam."),
        "{body}"
    );
    (status, body)
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&amp;", "&")
}

/// The text between `prefix` and the next double quote, unescaped.
pub fn attribute(html: &str, prefix: &str) -> String {
    let start = html
        .find(prefix)
        .unwrap_or_else(|| panic!("`{prefix}` in:\n{html}"))
        + prefix.len();
    let end = html[start..].find('"').expect("a closing quote") + start;
    unescape(&html[start..end])
}

/// Where the page that answers a consent decision sends the browser.
pub fn handoff(html: &str) -> String {
    let link = attribute(html, "<a class=\"button primary\" href=\"");
    let refresh = attribute(html, "<meta http-equiv=\"refresh\" content=\"0;url=");
    assert_eq!(
        link, refresh,
        "the link and the refresh lead to the same place"
    );
    link
}

/// The consent page a signed-in user is shown.
pub struct ConsentPage {
    pub tx: String,
    pub csrf: String,
    pub html: String,
}

impl ConsentPage {
    pub fn parse(html: String) -> Self {
        ConsentPage {
            tx: attribute(&html, "name=\"tx\" value=\""),
            csrf: attribute(&html, "name=\"csrf\" value=\""),
            html,
        }
    }
}

// ---------------------------------------------------------------------------
// OAuth clients
// ---------------------------------------------------------------------------

pub fn challenge_for(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()).as_slice())
}

fn fresh_verifier() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    format!("verifier-{:0>40}", NEXT.fetch_add(1, Ordering::SeqCst))
}

/// One authorization request of a client, and what the client keeps to
/// finish it.
#[derive(Debug, Clone)]
pub struct AuthRequest {
    pub client_id: String,
    pub redirect_uri: String,
    pub verifier: String,
    /// The query of the request to `/authorize`.
    pub params: Vec<(String, String)>,
}

impl AuthRequest {
    /// A request as a well-behaved client sends it.
    pub fn new(harness: &Harness, client_id: &str, redirect_uri: &str) -> Self {
        let verifier = fresh_verifier();
        let params = [
            ("response_type", "code".to_owned()),
            ("client_id", client_id.to_owned()),
            ("redirect_uri", redirect_uri.to_owned()),
            ("state", "state-1".to_owned()),
            ("code_challenge", challenge_for(&verifier)),
            ("code_challenge_method", "S256".to_owned()),
            ("resource", harness.resource()),
            ("scope", "steam".to_owned()),
        ];
        AuthRequest {
            client_id: client_id.to_owned(),
            redirect_uri: redirect_uri.to_owned(),
            verifier,
            params: params
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
        }
    }

    /// The request with one parameter replaced (or added).
    pub fn with(mut self, name: &str, value: &str) -> Self {
        self.params.retain(|(key, _)| key != name);
        self.params.push((name.to_owned(), value.to_owned()));
        self
    }

    /// The request with one parameter sent a second time.
    pub fn with_another(mut self, name: &str, value: &str) -> Self {
        self.params.push((name.to_owned(), value.to_owned()));
        self
    }

    pub fn without(mut self, name: &str) -> Self {
        self.params.retain(|(key, _)| key != name);
        self
    }

    pub fn state(&self) -> Option<&str> {
        self.params
            .iter()
            .find(|(name, _)| name == "state")
            .map(|(_, value)| value.as_str())
    }

    fn query(&self) -> String {
        url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(&self.params)
            .finish()
    }
}

/// What a client holds after a completed flow.
#[derive(Debug, Clone)]
pub struct Tokens {
    pub access: String,
    pub refresh: String,
}

impl Tokens {
    pub fn parse(body: &Value) -> Self {
        let text = |name: &str| {
            body[name]
                .as_str()
                .unwrap_or_else(|| panic!("`{name}` in {body}"))
                .to_owned()
        };
        Tokens {
            access: text("access_token"),
            refresh: text("refresh_token"),
        }
    }
}

// ---------------------------------------------------------------------------
// The server
// ---------------------------------------------------------------------------

/// What outlives a server: time, Steam, the web, and the data directory.
#[derive(Clone)]
pub struct World {
    pub clock: Arc<FixedClock>,
    pub steam: Arc<FakeSteam>,
    pub documents: Arc<Documents>,
    pub dir: Arc<tempfile::TempDir>,
}

impl World {
    pub async fn new() -> Self {
        let clock = Arc::new(FixedClock::new(T0));
        World {
            steam: FakeSteam::start(clock.clone()).await,
            clock,
            documents: Arc::new(Documents::default()),
            dir: Arc::new(tempfile::tempdir().expect("temp dir")),
        }
    }
}

/// How a server under test is started.
#[derive(Default)]
pub struct Setup {
    /// Command line arguments after `http --auth oauth`: the sign-in
    /// policy and anything else.
    pub args: Vec<String>,
    pub limits: Option<Limits>,
    /// The URL the server believes it is reached by. Defaults to the
    /// address it listens on.
    pub public_url: Option<String>,
    /// Reuses time, Steam and the data directory of an earlier server.
    pub world: Option<World>,
}

impl Setup {
    pub fn args(args: &[&str]) -> Self {
        Setup {
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            ..Setup::default()
        }
    }

    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = Some(limits);
        self
    }
}

/// Limits no test reaches, for tests that send many requests about
/// something else. Tests without them run with the limits of the binary.
pub fn roomy() -> Limits {
    let plenty = Rule::per_minute(100_000);
    Limits {
        authorize: plenty,
        login: plenty,
        register: plenty,
        token: plenty,
        failed_bearer: plenty,
        max_pending_authorizations: 100_000,
        max_pending_per_caller: 100_000,
        ..Limits::default()
    }
}

/// A running server in oauth mode, built by the real composition root
/// against a stand-in for Steam, with SQLite in a temporary directory.
pub struct Harness {
    pub world: World,
    pub address: SocketAddr,
    /// The public URL: issuer of tokens and origin of every endpoint.
    pub issuer: String,
    pub backend: Backend,
    /// For requests that are not a browser's: no cookies, no redirects.
    pub http: reqwest::Client,
    shutdown: CancellationToken,
    serving: JoinHandle<anyhow::Result<()>>,
}

impl Harness {
    /// A server with the given sign-in policy arguments.
    pub async fn start(args: &[&str]) -> Self {
        Harness::start_with(Setup::args(args)).await
    }

    /// The same without rate limits in the way.
    pub async fn start_roomy(args: &[&str]) -> Self {
        Harness::start_with(Setup::args(args).limits(roomy())).await
    }

    pub async fn start_with(setup: Setup) -> Self {
        let world = match setup.world {
            Some(world) => world,
            None => World::new().await,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("local address");
        let issuer = setup
            .public_url
            .unwrap_or_else(|| format!("http://{address}"));

        let data_dir = world.dir.path().to_str().expect("utf-8 path").to_owned();
        let mut args = vec![
            "mcp-server-steam".to_owned(),
            "http".to_owned(),
            "--auth".to_owned(),
            "oauth".to_owned(),
            "--public-url".to_owned(),
            issuer.clone(),
            "--data-dir".to_owned(),
            data_dir,
        ];
        args.extend(setup.args);
        let cli = Cli::try_parse_from(args).expect("command line");
        let env = |name: &str| {
            (name == "STEAM_API_KEY").then(|| "0123456789ABCDEF0123456789ABCDEF".to_owned())
        };
        let config = Config::resolve(cli, &env).expect("configuration");

        let overrides = Overrides {
            base_urls: BaseUrls {
                steam_web_api: world.steam.base(),
                steam_store: world.steam.base(),
                itad: world.steam.base(),
            },
            clock: world.clock.clone(),
            openid_endpoint: Some(world.steam.openid_endpoint()),
            metadata_fetcher: Some(world.documents.clone()),
            oauth_limits: setup.limits,
            ..Overrides::default()
        };
        let backend = bootstrap::build_services_with(&config, overrides)
            .await
            .expect("backend");
        let legacy_protocol = config.legacy_protocol;
        let Transport::Http(settings) = config.transport else {
            panic!("the http transport was asked for");
        };
        let (server, http_config) =
            app::http_app(settings, legacy_protocol, &backend).expect("http app");
        let shutdown = CancellationToken::new();
        let serving = tokio::spawn(http::serve_on(
            listener,
            server,
            http_config,
            shutdown.clone(),
        ));
        Harness {
            world,
            address,
            issuer,
            backend,
            http: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(PATIENCE)
                .build()
                .expect("http client"),
            shutdown,
            serving,
        }
    }

    /// Stops the server and hands back what outlives it.
    pub async fn stop(self) -> World {
        self.shutdown.cancel();
        self.serving
            .await
            .expect("no panic")
            .expect("a requested shutdown is not an error");
        self.world
    }

    pub fn steam(&self) -> &FakeSteam {
        &self.world.steam
    }

    pub fn clock(&self) -> &FixedClock {
        &self.world.clock
    }

    /// The canonical URI of the MCP endpoint.
    pub fn resource(&self) -> String {
        format!("{}/mcp", self.issuer)
    }

    /// Where a request for `path` actually goes.
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    /// A URL under the public URL, as this test reaches it.
    pub fn local(&self, url: &str) -> String {
        match url.strip_prefix(&self.issuer) {
            Some(rest) => self.url(rest),
            None => panic!("{url} is not under {}", self.issuer),
        }
    }

    // -- clients --------------------------------------------------------------

    pub async fn post_json(&self, path: &str, body: &Value) -> Response {
        self.http
            .post(self.url(path))
            .json(body)
            .send()
            .await
            .expect("the server answers")
    }

    pub async fn post_form(&self, path: &str, form: &[(&str, &str)]) -> Response {
        self.http
            .post(self.url(path))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form_body(form))
            .send()
            .await
            .expect("the server answers")
    }

    pub async fn get(&self, path: &str) -> Response {
        self.http
            .get(self.url(path))
            .send()
            .await
            .expect("the server answers")
    }

    /// Registers a client and returns its id.
    pub async fn register(&self, name: &str, redirect_uris: &[&str]) -> String {
        let response = self
            .post_json(
                "/register",
                &json!({ "client_name": name, "redirect_uris": redirect_uris }),
            )
            .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        json_body(response).await["client_id"]
            .as_str()
            .expect("a client id")
            .to_owned()
    }

    /// A registered hosted client and a request from it.
    pub async fn web_client(&self) -> AuthRequest {
        let client_id = self.register("Test Client", &[WEB_REDIRECT]).await;
        AuthRequest::new(self, &client_id, WEB_REDIRECT)
    }

    // -- the browser's steps --------------------------------------------------

    pub async fn authorize(&self, browser: &Browser, request: &AuthRequest) -> Response {
        browser
            .get(&self.url(&format!("/authorize?{}", request.query())))
            .await
    }

    /// Starts an authorization that is expected to lead to Steam, and
    /// returns the `return_to` URL Steam is asked to send the user back to.
    pub async fn begin(&self, browser: &Browser, request: &AuthRequest) -> String {
        let response = self.authorize(browser, request).await;
        assert_eq!(response.status(), StatusCode::FOUND, "redirect to Steam");
        let target = location(&response);
        assert_eq!(
            base_of(&target),
            self.steam().openid_endpoint().as_str(),
            "the browser is sent to Steam"
        );
        let asked = query_of(&target);
        assert_eq!(asked["openid.mode"], "checkid_setup");
        assert_eq!(asked["openid.realm"], format!("{}/", self.issuer));
        let return_to = asked["openid.return_to"].clone();
        assert!(
            return_to.starts_with(&format!("{}/auth/steam/callback?tx=", self.issuer)),
            "{return_to}"
        );
        return_to
    }

    /// `/authorize`, the sign-in at Steam as `user`, and the consent page.
    pub async fn reach_consent(
        &self,
        browser: &Browser,
        request: &AuthRequest,
        user: SteamId,
    ) -> ConsentPage {
        let return_to = self.begin(browser, request).await;
        let callback = self.steam().sign_in(&return_to, user);
        let response = browser.get(&self.local(&callback)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "on to consent");
        let consent = location(&response);
        assert!(consent.starts_with("/authorize/consent?tx="), "{consent}");
        assert!(!consent.contains("openid"), "the assertion is left behind");
        let (status, html) = page(browser.get(&self.url(&consent)).await).await;
        assert_eq!(status, StatusCode::OK, "{html}");
        ConsentPage::parse(html)
    }

    pub async fn decide(
        &self,
        browser: &Browser,
        consent: &ConsentPage,
        decision: &str,
    ) -> Response {
        browser
            .post_form(
                &self.url("/authorize/decision"),
                &[
                    ("tx", &consent.tx),
                    ("csrf", &consent.csrf),
                    ("decision", decision),
                ],
            )
            .await
    }

    /// The whole browser part, allowed by the user: the authorization
    /// code the client receives.
    pub async fn grant(&self, browser: &Browser, request: &AuthRequest, user: SteamId) -> String {
        let consent = self.reach_consent(browser, request, user).await;
        let (status, html) = page(self.decide(browser, &consent, "allow").await).await;
        assert_eq!(status, StatusCode::OK, "{html}");
        let target = handoff(&html);
        assert_eq!(base_of(&target), base_of(&request.redirect_uri));
        let answer = query_of(&target);
        assert_eq!(answer.get("state").map(String::as_str), request.state());
        assert_eq!(answer["iss"], self.issuer, "RFC 9207");
        assert!(!answer.contains_key("error"), "{target}");
        answer["code"].clone()
    }

    // -- the client's steps ---------------------------------------------------

    pub async fn redeem(&self, request: &AuthRequest, code: &str) -> Response {
        self.post_form(
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("code_verifier", &request.verifier),
                ("client_id", &request.client_id),
                ("redirect_uri", &request.redirect_uri),
                ("resource", &self.resource()),
            ],
        )
        .await
    }

    /// The whole flow for `user` in a fresh browser.
    pub async fn tokens_for(&self, request: &AuthRequest, user: SteamId) -> Tokens {
        let code = self.grant(&Browser::new(), request, user).await;
        let response = self.redeem(request, &code).await;
        assert_eq!(response.status(), StatusCode::OK);
        Tokens::parse(&json_body(response).await)
    }

    /// Signs `user` in through a newly registered client.
    pub async fn sign_in(&self, user: SteamId) -> (AuthRequest, Tokens) {
        let request = self.web_client().await;
        let tokens = self.tokens_for(&request, user).await;
        (request, tokens)
    }

    pub async fn refresh(&self, client_id: &str, refresh_token: &str) -> Response {
        self.post_form(
            "/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", client_id),
            ],
        )
        .await
    }

    // -- MCP ------------------------------------------------------------------

    pub fn mcp_request(&self, method: &str, params: Value) -> reqwest::RequestBuilder {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut builder = self
            .http
            .post(self.url("/mcp"))
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("MCP-Protocol-Version", MODERN)
            .header("Mcp-Method", method)
            .json(&request(1, method, params));
        if let Some(name) = name {
            builder = builder.header("Mcp-Name", name);
        }
        builder
    }

    pub async fn mcp(&self, token: Option<&str>, method: &str, params: Value) -> Response {
        let mut builder = self.mcp_request(method, params);
        if let Some(token) = token {
            builder = builder.bearer_auth(token);
        }
        builder.send().await.expect("the server answers")
    }

    /// The status a `tools/list` gets with `token`.
    pub async fn status_with(&self, token: &str) -> StatusCode {
        self.mcp(Some(token), "tools/list", json!({}))
            .await
            .status()
    }

    /// Calls a tool and returns its text, which must not be an error.
    pub async fn call_tool(&self, token: &str, name: &str, arguments: Value) -> String {
        let params = json!({ "name": name, "arguments": arguments });
        let response = self.mcp(Some(token), "tools/call", params).await;
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        let body = json_body(response).await;
        assert_ne!(body["result"]["isError"], true, "{body}");
        body["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("text content in {body}"))
            .to_owned()
    }
}

/// The OAuth error of a JSON answer.
pub async fn oauth_error(response: Response) -> (StatusCode, String) {
    let status = response.status();
    assert_eq!(header_text(&response, "cache-control"), Some("no-store"));
    let body = json_body(response).await;
    let error = body["error"]
        .as_str()
        .unwrap_or_else(|| panic!("an OAuth error, got {status}: {body}"))
        .to_owned();
    assert!(body["error_description"].is_string(), "{body}");
    (status, error)
}

/// The parts of the `WWW-Authenticate` challenge of a refused request.
pub fn challenge(response: &Response) -> String {
    header_text(response, "www-authenticate")
        .unwrap_or_else(|| panic!("a challenge, got {}", response.status()))
        .to_owned()
}
