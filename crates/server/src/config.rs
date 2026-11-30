//! Configuration: command line and environment in, a validated [`Config`] out.
//!
//! Two stages keep the rules testable. [`Cli`] is what clap parsed: plain
//! values, each backed by an environment variable so a container needs no
//! arguments. [`Config::resolve`] then checks everything that spans several
//! values, reads the secrets, and reports the first problem as a
//! [`ConfigError`] that says what to change.
//!
//! Secrets (`STEAM_API_KEY`, `ITAD_API_KEY`, `MCP_AUTH_TOKENS`) are read
//! from the environment only. They are deliberately not command line
//! options: arguments show up in `ps`, shell history and crash reports.
//! They live in [`Secret`], whose `Debug` prints `[redacted]`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use clap::builder::FalseyValueParser;
use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use steam_mcp_core::SteamId;
use steam_mcp_core::model::Region;

use crate::http::auth::{AuthMode, TokenError, TokenSet};
use crate::http::client_ip::ClientIpSource;
use crate::http::oauth::urls::{InsecurePublicUrl, ServerUrls};
use crate::http::oauth::{LoginPolicy, OAuthServer};
use crate::http::origin::{Origin, PublicUrl};
use crate::http::{self, HttpConfig, UnauthenticatedExposure};
use crate::secret::Secret;
use crate::tool_prefix::{InvalidToolPrefix, ToolPrefix};

/// Environment variable holding the Steam Web API key.
pub const STEAM_API_KEY_VAR: &str = "STEAM_API_KEY";
/// Environment variable holding the IsThereAnyDeal API key.
pub const ITAD_API_KEY_VAR: &str = "ITAD_API_KEY";
/// Environment variable holding the bearer tokens for `--auth token`.
pub const AUTH_TOKENS_VAR: &str = "MCP_AUTH_TOKENS";

const SECRETS_HELP: &str = "\
Secrets (environment only, never on the command line):
  STEAM_API_KEY    Steam Web API key, from https://steamcommunity.com/dev/apikey.
                   Needed for library, play history and wishlist tools; store
                   search, game details and deals work without it. Required
                   for `http --auth oauth`.
  ITAD_API_KEY     IsThereAnyDeal API key. Optional: adds price history to buy
                   advice and deals.
  MCP_AUTH_TOKENS  Bearer tokens for `http --auth token`: comma separated, at
                   least 32 characters each (e.g. `openssl rand -hex 32`).

Examples:
  STEAM_ID=76561197960287930 STEAM_API_KEY=... mcp-server-steam
  docker run -i -e STEAM_ID -e STEAM_API_KEY mcp-server-steam
  STEAM_ID=76561197960287930 MCP_AUTH_TOKENS=... mcp-server-steam http \\
      --listen 0.0.0.0:8080 --auth token --public-url https://steam.example.com
  STEAM_ID=76561197960287930 STEAM_API_KEY=... mcp-server-steam http --auth oauth \\
      --public-url https://steam.example.com";

const HTTP_HELP: &str = "\
Endpoints: POST /mcp (MCP, stateless, JSON responses) and GET /healthz.

The server speaks plain HTTP. To reach it from the internet, put it behind a
reverse proxy that terminates TLS, and give --public-url the https URL of that
proxy. Without authentication the server refuses to start as soon as other
machines can reach it: on a non-loopback --listen address, or with a
--public-url that is not this machine.

With `--auth token`, set MCP_AUTH_TOKENS in the environment: one or more
comma-separated bearer tokens of at least 32 characters. Clients send
`Authorization: Bearer <token>`; every token acts as the configured STEAM_ID.

With `--auth oauth`, users sign in through Steam and each gets their own data.
The server is then also an OAuth 2.1 authorization server: clients discover it
from the 401 answer of /mcp, register themselves, and send the user's browser
to /authorize. It needs --public-url (https; http only for localhost) and
STEAM_API_KEY, and you have to say who may sign in:
  private  STEAM_ALLOWED_IDS=7656...,7656... (or --allowed-steam-id), and/or
           STEAM_ID for yourself. Everybody else is refused after signing in.
  public   --oauth-public (MCP_OAUTH_PUBLIC=1): anyone with a Steam account.
STEAM_ID is optional in this mode. Further endpoints: /authorize, /token,
/register, /revoke, /auth/steam/callback and the /.well-known/ documents.

Requests are checked before they reach a tool: the Host header must be
localhost, the listen address or the --public-url host (so with --listen
0.0.0.0:8080, set --public-url http://<address>:8080 for other machines, or
they get 403); an Origin header, when
present, must be the --public-url or an --allowed-origin (those origins also
get CORS answers, so browser-based clients can use the server); bodies are
limited to 1 MiB.

Sign-in and token endpoints are rate limited per client address. Behind a
reverse proxy every request comes from the proxy's address, so without further
configuration all callers share one budget and a flood from anywhere slows
sign-ins for everybody (requests with a valid token are never refused for
that). Name the header the proxy reports the caller in with --client-ip-header
(for example X-Forwarded-For). The last entry of the header is used, or with
--client-ip-hops N the Nth from the end, for N proxies of yours in a row.
Only set it when clients cannot reach the server except through those
proxies.";

/// What `--version` prints after the name.
#[cfg(not(feature = "interop"))]
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// What `--version` prints after the name. A build that can be pointed at
/// stand-ins for Steam says so wherever it is asked what it is.
#[cfg(feature = "interop")]
pub const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (interop test build, not for release: honours STEAM_MCP_INTEROP_* overrides)"
);

/// The command line, as clap parsed it.
#[derive(Debug, Parser)]
#[command(
    name = "mcp-server-steam",
    version = VERSION,
    about = "Steam advisor MCP server: play history, buy advice and recommendations.",
    long_about = "Steam advisor MCP server: play history, buy advice and recommendations \
                  steered by the user's saved preferences.\n\nSpeaks MCP revision 2026-07-28 \
                  over stdio (the default, one client per process) or stateless HTTP. \
                  Clients of older revisions, which start with `initialize`, are served \
                  too unless --strict-protocol is given. Every option can also be set \
                  through the environment variable shown next to it.",
    after_long_help = SECRETS_HELP
)]
pub struct Cli {
    /// Transport to serve; `stdio` when omitted.
    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub global: GlobalArgs,
}

/// The transports.
// One value per process: boxing the options would only add indirection.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Serve one client over stdin/stdout (the default). Logs go to stderr.
    Stdio,
    /// Serve over HTTP: POST /mcp and GET /healthz.
    #[command(after_long_help = HTTP_HELP)]
    Http(HttpArgs),
}

/// Options shared by every transport.
#[derive(Debug, Args)]
#[command(next_help_heading = "Global options")]
pub struct GlobalArgs {
    /// Steam account to act as: a 17-digit steamid64 (`STEAM_0:0:11101` and
    /// `[U:1:22202]` are converted), a custom URL name (vanity, needs
    /// STEAM_API_KEY) or a profile URL. The number is the safer choice: a
    /// name can pass to another account. Required, except with `http
    /// --auth oauth`, where it adds that account to the allowed ones and
    /// has to be the number.
    #[arg(
        long,
        env = "STEAM_ID",
        hide_env_values = true,
        global = true,
        value_name = "ID"
    )]
    pub steam_id: Option<String>,

    /// Store region for prices and availability: a two-letter country code
    /// [default: US].
    #[arg(
        long,
        env = "STEAM_COUNTRY",
        hide_env_values = true,
        global = true,
        value_name = "CC"
    )]
    pub country: Option<String>,

    /// Language of store texts, as Steam names it (english, german, schinese, ...).
    #[arg(
        long,
        env = "STEAM_LANGUAGE",
        hide_env_values = true,
        global = true,
        value_name = "NAME",
        default_value = "english"
    )]
    pub language: String,

    /// Where memories and caches are stored
    /// [default: the platform data directory + "mcp-server-steam"].
    #[arg(
        long,
        env = "STEAM_MCP_DATA_DIR",
        hide_env_values = true,
        global = true,
        value_name = "DIR"
    )]
    pub data_dir: Option<PathBuf>,

    /// How much to log, to stderr: error, warn, info, debug or trace. An
    /// unknown value logs at `info` and says so. The MCP library's own
    /// messages are kept one step quieter (warnings at `info`, `info` at
    /// `debug`): its `debug` output contains tool arguments and results
    /// (memories, libraries). Only `trace` shows everything.
    #[arg(
        long,
        env = "LOG_LEVEL",
        hide_env_values = true,
        global = true,
        value_name = "LEVEL",
        default_value = "info"
    )]
    pub log_level: String,

    /// Accept only MCP revision 2026-07-28. Without this option the older
    /// revisions (clients that start with `initialize`) are accepted too;
    /// the server stays stateless either way.
    #[arg(
        long,
        env = "MCP_STRICT_PROTOCOL",
        hide_env_values = true,
        global = true,
        action = ArgAction::SetTrue,
        value_parser = FalseyValueParser::new()
    )]
    pub strict_protocol: bool,

    /// Text to put in front of every tool name, e.g. `steam_` for
    /// `steam_get_library`. Use it when another server of the client has
    /// tools of the same name. At most 32 letters, digits, `_` or `-`.
    #[arg(
        long,
        env = "TOOL_PREFIX",
        hide_env_values = true,
        global = true,
        value_name = "PREFIX"
    )]
    pub tool_prefix: Option<String>,
}

/// Options of the `http` transport.
// The doc comments below are `--help` text, where `<...>` would be noise.
#[allow(rustdoc::bare_urls)]
#[derive(Debug, Args)]
pub struct HttpArgs {
    /// Address and port to listen on. A host name is looked up once, at
    /// start: `localhost:8080` is `127.0.0.1:8080`.
    #[arg(
        long,
        env = "MCP_LISTEN",
        hide_env_values = true,
        value_name = "ADDR",
        default_value = "127.0.0.1:8080",
        value_parser = listen_address
    )]
    pub listen: SocketAddr,

    /// URL clients use to reach this server, e.g. https://steam.example.com
    /// (scheme, host and optional port, no path; the endpoint is always
    /// /mcp). Set it behind a reverse proxy or tunnel so its host name is
    /// accepted. Required for `--auth oauth`, where it must be https.
    #[arg(
        long,
        env = "MCP_PUBLIC_URL",
        hide_env_values = true,
        value_name = "URL"
    )]
    pub public_url: Option<PublicUrl>,

    /// How clients authenticate. `none` is refused where other machines
    /// can reach the server unless --i-understand-no-auth is given.
    #[arg(
        long,
        env = "MCP_AUTH",
        hide_env_values = true,
        value_enum,
        value_name = "MODE",
        default_value = "none"
    )]
    pub auth: AuthKind,

    /// Browser origin allowed to call the server, e.g. https://claude.ai.
    /// Repeat the option or separate origins with commas.
    #[arg(
        long = "allowed-origin",
        env = "MCP_ALLOWED_ORIGINS",
        hide_env_values = true,
        value_name = "ORIGIN",
        value_delimiter = ','
    )]
    pub allowed_origins: Vec<Origin>,

    /// Serve without authentication on an address other machines can
    /// reach. Only when a proxy in front of this server authenticates.
    #[arg(long = "i-understand-no-auth")]
    pub allow_unauthenticated_remote: bool,

    /// With `--auth oauth`: a Steam account that may sign in, as a
    /// 17-digit steamid64. Repeat the option or separate ids with commas.
    /// STEAM_ID, when set, is allowed as well.
    // `None` is an empty entry, as in `id, id,`: nothing to allow.
    #[arg(
        long = "allowed-steam-id",
        env = "STEAM_ALLOWED_IDS",
        hide_env_values = true,
        value_name = "STEAMID64",
        value_delimiter = ',',
        value_parser = allowed_steam_id
    )]
    pub allowed_steam_ids: Vec<Option<SteamId>>,

    /// With `--auth oauth`: let anyone with a Steam account sign in, each
    /// to their own data. Cannot be combined with an allow-list.
    #[arg(
        long = "oauth-public",
        env = "MCP_OAUTH_PUBLIC",
        hide_env_values = true,
        action = ArgAction::SetTrue,
        value_parser = FalseyValueParser::new()
    )]
    pub oauth_public: bool,

    /// Header in which a reverse proxy reports the client address, e.g.
    /// X-Forwarded-For. Rate limits then count per client instead of
    /// counting everybody as the proxy. Off by default. Set it only when
    /// every request passes through that proxy.
    #[arg(
        long,
        env = "MCP_CLIENT_IP_HEADER",
        hide_env_values = true,
        value_name = "NAME"
    )]
    pub client_ip_header: Option<::http::HeaderName>,

    /// Which entry of --client-ip-header to use, counted from the right:
    /// the number of proxies of yours that each append the address they
    /// saw. 1 (one proxy) uses the last entry; 2 is a CDN in front of
    /// your proxy.
    #[arg(
        long,
        env = "MCP_CLIENT_IP_HOPS",
        hide_env_values = true,
        value_name = "N",
        default_value_t = 1,
        value_parser = clap::value_parser!(u64).range(1..=8)
    )]
    pub client_ip_hops: u64,

    /// Connections served at once; further ones wait.
    #[arg(
        long,
        env = "MCP_MAX_CONNECTIONS",
        hide_env_values = true,
        value_name = "N",
        default_value_t = http::DEFAULT_MAX_CONNECTIONS as u64,
        value_parser = clap::value_parser!(u64).range(1..=65_535)
    )]
    pub max_connections: u64,

    /// Seconds one request may take before it is cancelled.
    #[arg(
        long,
        env = "MCP_REQUEST_TIMEOUT",
        hide_env_values = true,
        value_name = "SECONDS",
        default_value_t = http::DEFAULT_REQUEST_TIMEOUT.as_secs(),
        value_parser = clap::value_parser!(u64).range(1..=3600)
    )]
    pub request_timeout: u64,
}

/// The authentication modes selectable on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AuthKind {
    /// No authentication; every request acts as STEAM_ID.
    None,
    /// Static bearer tokens from MCP_AUTH_TOKENS.
    Token,
    /// Sign in through Steam; the server is its own OAuth 2.1
    /// authorization server. Needs --public-url and STEAM_API_KEY.
    Oauth,
}

/// `--listen`: an address and a port. A host name is looked up here, once,
/// so that `localhost:8080` works like it does everywhere else.
fn listen_address(raw: &str) -> Result<SocketAddr, String> {
    const HINT: &str = "use an IP address and a port, such as 127.0.0.1:8080";
    let raw = raw.trim();
    if let Ok(address) = raw.parse::<SocketAddr>() {
        return Ok(address);
    }
    let named = raw
        .rsplit_once(':')
        .filter(|(host, _)| !host.is_empty())
        .and_then(|(host, port)| Some((host, port.parse::<u16>().ok()?)));
    let Some((host, port)) = named else {
        return Err(format!("it is not an address with a port; {HINT}"));
    };
    let found: Vec<SocketAddr> = std::net::ToSocketAddrs::to_socket_addrs(&(host, port))
        .map_err(|error| format!("cannot look up the host name `{host}` ({error}); {HINT}"))?
        .collect();
    // A name such as localhost has an IPv4 and an IPv6 address. IPv4 is
    // what the default listens on and what most clients try.
    found
        .iter()
        .find(|address| address.is_ipv4())
        .or(found.first())
        .copied()
        .ok_or_else(|| format!("the host name `{host}` has no address; {HINT}"))
}

/// One entry of `STEAM_ALLOWED_IDS`. Spaces around it do not count, and an
/// empty entry (`id, id,`) is nothing rather than a mistake.
fn allowed_steam_id(raw: &str) -> Result<Option<SteamId>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    raw.parse::<SteamId>()
        .map(Some)
        .map_err(|error| error.to_string())
}

/// Log verbosity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    /// The level a name stands for, in any case. `warning` is `warn`.
    fn named(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "error" => Some(LogLevel::Error),
            "warn" | "warning" => Some(LogLevel::Warn),
            "info" => Some(LogLevel::Info),
            "debug" => Some(LogLevel::Debug),
            "trace" => Some(LogLevel::Trace),
            _ => None,
        }
    }
}

impl From<LogLevel> for tracing::Level {
    fn from(level: LogLevel) -> Self {
        match level {
            LogLevel::Error => tracing::Level::ERROR,
            LogLevel::Warn => tracing::Level::WARN,
            LogLevel::Info => tracing::Level::INFO,
            LogLevel::Debug => tracing::Level::DEBUG,
            LogLevel::Trace => tracing::Level::TRACE,
        }
    }
}

/// The configured Steam account, as the operator wrote it.
///
/// A vanity name needs a Steam Web API call to become an id, so it is
/// resolved once at startup by the composition root, not here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserRef {
    Id(SteamId),
    /// The name in `steamcommunity.com/id/<name>`.
    Vanity(String),
}

impl FromStr for UserRef {
    type Err = ConfigError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let invalid = |reason: &str| ConfigError::InvalidSteamId {
            value: raw.trim().to_owned(),
            reason: reason.to_owned(),
        };
        let text = raw.trim().trim_end_matches('/');
        // The older spellings of an account id, as other tools print them.
        if let Some(converted) = older_steam_id(text) {
            return converted.map(UserRef::Id).ok_or_else(|| {
                invalid(
                    "an id in this form is STEAM_0:0:11101 or [U:1:22202], for an individual \
                     account",
                )
            });
        }
        // Profile URLs are what people have at hand, with or without the
        // scheme; take what follows /profiles/ or /id/.
        let scheme = ["https://", "http://"]
            .iter()
            .find_map(|scheme| text.strip_prefix(scheme));
        let location = scheme.unwrap_or(text);
        let location = location.strip_prefix("www.").unwrap_or(location);
        let text = if scheme.is_some() || location.starts_with("steamcommunity.com") {
            location
                .strip_prefix("steamcommunity.com/profiles/")
                .or_else(|| location.strip_prefix("steamcommunity.com/id/"))
                .ok_or_else(|| {
                    invalid("the URL is not a steamcommunity.com/profiles/ or /id/ profile URL")
                })?
        } else {
            text
        };
        if text.is_empty() {
            return Err(invalid("it is empty"));
        }
        if text.bytes().all(|b| b.is_ascii_digit()) {
            return text.parse::<SteamId>().map(UserRef::Id).map_err(|_| {
                invalid("a numeric id must be a 17-digit steamid64 of an individual account")
            });
        }
        let vanity_like = (2..=32).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !vanity_like {
            return Err(invalid(
                "use a 17-digit steamid64 such as 76561197960287930, an id such as \
                 STEAM_0:0:11101 or [U:1:22202], a steamcommunity.com profile URL, or a vanity \
                 name (2 to 32 letters, digits, `_` or `-`)",
            ));
        }
        Ok(UserRef::Vanity(text.to_owned()))
    }
}

/// The steamid64 of the first individual account; an account number is
/// added to it.
const STEAM_ID64_BASE: u64 = 76_561_197_960_265_728;

/// Converts `STEAM_X:Y:Z` (account number `Z * 2 + Y`) and `[U:1:N]`
/// (account number `N`) to a steamid64.
///
/// `None` when `text` is in neither form, `Some(None)` when it is but
/// names no individual account.
fn older_steam_id(text: &str) -> Option<Option<SteamId>> {
    let account = if let Some(inner) = text.strip_prefix('[') {
        let mut parts = inner.strip_suffix(']').unwrap_or(inner).split(':');
        let individual = parts.next().is_some_and(|kind| kind == "U" || kind == "u");
        let public = parts.next() == Some("1");
        let number = parts.next().and_then(|n| n.parse::<u32>().ok());
        number.filter(|_| individual && public && parts.next().is_none())
    } else {
        // A vanity name may start with `steam_` too; the colons decide.
        let (_, rest) = text
            .split_at_checked(6)
            .filter(|(start, rest)| start.eq_ignore_ascii_case("STEAM_") && rest.contains(':'))?;
        let mut parts = rest.split(':');
        let universe = parts.next().and_then(|x| x.parse::<u8>().ok());
        let low = parts.next().and_then(|y| y.parse::<u32>().ok());
        let high = parts.next().and_then(|z| z.parse::<u32>().ok());
        match (universe, low, high, parts.next()) {
            (Some(_), Some(low @ (0 | 1)), Some(high), None) => {
                high.checked_mul(2).and_then(|n| n.checked_add(low))
            }
            _ => None,
        }
    };
    Some(account.and_then(|account| SteamId::new(STEAM_ID64_BASE + u64::from(account))))
}

/// Which transport to serve, with its settings.
// One value per process, like `Command`.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum Transport {
    Stdio,
    Http(HttpSettings),
}

/// Validated settings of the HTTP transport.
///
/// One step short of [`HttpConfig`]: the token mode needs the configured
/// user as a [`SteamId`], which is only known once a vanity name has been
/// resolved, and the oauth mode needs the storage and Steam clients.
/// [`HttpSettings::into_http_config`] takes that last step.
#[derive(Debug, Clone)]
pub struct HttpSettings {
    pub listen: SocketAddr,
    pub public_url: Option<PublicUrl>,
    pub auth: AuthSetting,
    pub allowed_origins: Vec<Origin>,
    pub allow_unauthenticated_remote: bool,
    pub request_timeout: Duration,
    pub client_ip_header: Option<::http::HeaderName>,
    /// Which entry of that header counts, from the right; at least 1.
    pub client_ip_hops: usize,
    pub max_connections: usize,
}

/// The authentication mode with its validated credentials.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum AuthSetting {
    None,
    Token(TokenSet),
    OAuth(LoginSetting),
}

/// Who may sign in with `--auth oauth`, as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginSetting {
    /// Anyone with a Steam account.
    Public,
    /// The accounts of `STEAM_ALLOWED_IDS`. The configured `STEAM_ID`
    /// joins them once it is resolved; without one the list is not empty.
    AllowList(Vec<SteamId>),
}

impl LoginSetting {
    /// The sign-in policy, with the configured user added to an
    /// allow-list. There is no fallback: a private server whose list
    /// would be empty is an error, never a server open to everyone.
    pub fn policy(&self, configured_user: Option<SteamId>) -> Result<LoginPolicy, ConfigError> {
        match self {
            LoginSetting::Public => Ok(LoginPolicy::public()),
            LoginSetting::AllowList(ids) => {
                LoginPolicy::allow_list(ids.iter().copied().chain(configured_user))
                    .ok_or(ConfigError::OAuthNeedsLoginPolicy)
            }
        }
    }
}

impl HttpSettings {
    /// The runtime configuration, with `user` as the configured account.
    ///
    /// `oauth` builds the authorization server for the public URL and the
    /// sign-in policy; it is only called in oauth mode.
    pub fn into_http_config(
        self,
        user: Option<SteamId>,
        oauth: impl FnOnce(PublicUrl, LoginPolicy) -> anyhow::Result<Arc<OAuthServer>>,
    ) -> anyhow::Result<HttpConfig> {
        let auth = match self.auth {
            AuthSetting::None => AuthMode::None,
            AuthSetting::Token(tokens) => AuthMode::Token {
                tokens,
                user: user.ok_or(ConfigError::MissingSteamId)?,
            },
            AuthSetting::OAuth(login) => {
                let public_url = self
                    .public_url
                    .clone()
                    .ok_or(ConfigError::OAuthNeedsPublicUrl)?;
                AuthMode::OAuth(oauth(public_url, login.policy(user)?)?)
            }
        };
        Ok(HttpConfig {
            public_url: self.public_url,
            allowed_origins: self.allowed_origins,
            allow_unauthenticated_remote: self.allow_unauthenticated_remote,
            request_timeout: self.request_timeout,
            client_ip: ClientIpSource {
                header: self.client_ip_header,
                hops: self.client_ip_hops,
            },
            max_connections: self.max_connections,
            ..HttpConfig::new(self.listen, auth)
        })
    }
}

/// Everything the process needs to start, validated.
#[derive(Debug, Clone)]
pub struct Config {
    /// The Steam account stdio requests, unauthenticated HTTP requests and
    /// static bearer tokens act as. Always present for those; optional
    /// with `http --auth oauth`, where every request acts as whoever
    /// signed in and this account is merely one that may.
    pub user: Option<UserRef>,
    /// Absent: tools that need the Steam Web API report "not configured".
    pub steam_api_key: Option<Secret>,
    /// Absent: no price history.
    pub itad_api_key: Option<Secret>,
    pub region: Region,
    /// Whether the country of `region` was given (`--country` or
    /// `STEAM_COUNTRY`) rather than being the default. A country somebody
    /// chose should win over the one of a Steam profile; the default
    /// should not.
    pub region_explicit: bool,
    pub data_dir: PathBuf,
    pub log_level: LogLevel,
    /// Also accept MCP revisions before 2026-07-28. True unless
    /// `--strict-protocol` (`MCP_STRICT_PROTOCOL`) is given.
    pub legacy_protocol: bool,
    /// What every tool name starts with; empty by default.
    pub tool_prefix: ToolPrefix,
    pub transport: Transport,
    /// What the operator should be told once logging is up: settings that
    /// were ignored or replaced. None of them stops the start. Names only,
    /// never the value of a secret.
    pub warnings: Vec<String>,
}

/// A configuration problem, worded for the operator who has to fix it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error(
        "STEAM_ID is not set. Set it (or pass --steam-id) to the Steam account to act as: a \
         17-digit steamid64 such as 76561197960287930, a vanity name, or a profile URL"
    )]
    MissingSteamId,
    #[error("STEAM_ID `{value}` is not usable: {reason}")]
    InvalidSteamId { value: String, reason: String },
    #[error(
        "STEAM_ID `{name}` is a vanity name, and looking it up needs the Steam Web API. Set \
         STEAM_API_KEY (https://steamcommunity.com/dev/apikey), or set STEAM_ID to the 17-digit \
         steamid64, which needs no lookup"
    )]
    VanityNeedsApiKey { name: String },
    #[error("STEAM_COUNTRY `{0}` is not a two-letter ISO 3166-1 country code such as US, DE or JP")]
    InvalidCountry(String),
    #[error(
        "STEAM_COUNTRY `{value}` is not an ISO 3166-1 country code; did you mean {suggestion}?"
    )]
    CountryAlias {
        value: String,
        suggestion: &'static str,
    },
    #[error(
        "STEAM_LANGUAGE `{0}` is not a Steam language name such as english, german or schinese"
    )]
    InvalidLanguage(String),
    #[error(
        "STEAM_LANGUAGE `{value}` is a language code, and Steam names its languages in full; did \
         you mean {suggestion}?"
    )]
    LanguageCode {
        value: String,
        suggestion: &'static str,
    },
    #[error(
        "cannot determine a data directory on this platform; set STEAM_MCP_DATA_DIR (or pass \
         --data-dir) to a writable directory"
    )]
    NoDataDir,
    #[error(
        "TOOL_PREFIX `{value}` is not usable: {reason}. Use a short prefix such as `steam_`, or \
         leave it unset to keep the tool names as they are"
    )]
    InvalidToolPrefix {
        value: String,
        reason: InvalidToolPrefix,
    },
    #[error(
        "--auth token needs MCP_AUTH_TOKENS in the environment: one or more comma-separated \
         bearer tokens of at least 32 characters each (e.g. `openssl rand -hex 32`)"
    )]
    MissingTokens,
    #[error("MCP_AUTH_TOKENS is not usable: {0}")]
    Tokens(#[from] TokenError),
    #[error(
        "MCP_AUTH_TOKENS is set but --auth is `{auth}`, so the tokens would not be checked. Pass \
         --auth token (or MCP_AUTH=token) to require them, or unset MCP_AUTH_TOKENS"
    )]
    UnusedTokens { auth: &'static str },
    #[error(transparent)]
    Exposure(#[from] UnauthenticatedExposure),
    #[error(
        "--auth oauth needs --public-url (MCP_PUBLIC_URL): the https URL clients use to reach \
         this server, for example https://steam.example.com. The server itself speaks plain \
         HTTP and expects a reverse proxy in front of it that terminates TLS"
    )]
    OAuthNeedsPublicUrl,
    #[error(transparent)]
    OAuthInsecurePublicUrl(#[from] InsecurePublicUrl),
    #[error(
        "--auth oauth needs STEAM_API_KEY in the environment: every signed-in user's library is \
         read with the server's own Steam Web API key (https://steamcommunity.com/dev/apikey)"
    )]
    OAuthNeedsApiKey,
    #[error(
        "--auth oauth needs to know who may sign in, and there is no default. For a private \
         server set STEAM_ALLOWED_IDS (or --allowed-steam-id) to a comma-separated list of \
         17-digit steamid64, or set STEAM_ID to your own account. To let anyone with a Steam \
         account sign in, pass --oauth-public (MCP_OAUTH_PUBLIC=1)"
    )]
    OAuthNeedsLoginPolicy,
    #[error(
        "--oauth-public opens sign-in to every Steam account, but {restriction} restricts it to \
         some. Choose one: drop --oauth-public (MCP_OAUTH_PUBLIC) for a private server, or \
         unset STEAM_ALLOWED_IDS and STEAM_ID for a public one"
    )]
    OAuthPolicyConflict { restriction: &'static str },
    #[error(
        "{option} only has an effect with --auth oauth, but --auth is `{auth}`. Pass --auth \
         oauth (or MCP_AUTH=oauth), or remove the option"
    )]
    OAuthOptionWithoutOAuth {
        option: &'static str,
        auth: &'static str,
    },
    #[error(
        "with --auth oauth, STEAM_ID `{name}` has to be a 17-digit steamid64, not a profile \
         name. STEAM_ID puts an account on the list of those who may sign in, and a name does \
         not stay with an account: whoever holds `{name}` when the server starts would be let \
         in. The number is in the address of the profile page \
         (steamcommunity.com/profiles/<number>) and in the Steam client under Account details"
    )]
    OAuthNeedsNumericSteamId { name: String },
    #[error(
        "--client-ip-hops only has an effect with --client-ip-header. Name the header your \
         proxy reports the client address in, or remove the option"
    )]
    HopsWithoutHeader,
}

/// Reads a variable from the process environment.
pub fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// A secret from the environment; unset and blank are the same.
fn secret(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<Secret> {
    env(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(Secret::new)
}

/// The store region when neither `--country` nor `STEAM_COUNTRY` is given.
pub const DEFAULT_COUNTRY: &str = "US";

/// Two-letter language codes people try, with what Steam calls the
/// language. Steam would answer such a code with English texts and no
/// error, so the mistake is caught here.
const LANGUAGE_CODES: [(&str, &str); 12] = [
    ("en", "english"),
    ("de", "german"),
    ("fr", "french"),
    ("es", "spanish or latam"),
    ("it", "italian"),
    ("ja", "japanese"),
    ("ko", "koreana"),
    ("pt", "portuguese or brazilian"),
    ("ru", "russian"),
    ("zh", "schinese or tchinese"),
    ("pl", "polish"),
    ("tr", "turkish"),
];

fn region(country: &str, language: &str) -> Result<Region, ConfigError> {
    let country = country.trim();
    if country.len() != 2 || !country.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(ConfigError::InvalidCountry(country.to_owned()));
    }
    // The United Kingdom is GB. The store answers UK like a country it
    // does not know, with prices of another region.
    if country.eq_ignore_ascii_case("UK") {
        return Err(ConfigError::CountryAlias {
            value: country.to_owned(),
            suggestion: "GB",
        });
    }
    let language = language.trim();
    if !(2..=20).contains(&language.len()) || !language.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(ConfigError::InvalidLanguage(language.to_owned()));
    }
    let code = LANGUAGE_CODES
        .iter()
        .find(|(code, _)| language.eq_ignore_ascii_case(code));
    if let Some((_, suggestion)) = code {
        return Err(ConfigError::LanguageCode {
            value: language.to_owned(),
            suggestion,
        });
    }
    Ok(Region {
        country: country.to_ascii_uppercase(),
        language: language.to_ascii_lowercase(),
    })
}

/// Variables that only the `http` transport reads.
const HTTP_ONLY_VARS: [&str; 11] = [
    "MCP_LISTEN",
    "MCP_PUBLIC_URL",
    "MCP_AUTH",
    AUTH_TOKENS_VAR,
    "MCP_ALLOWED_ORIGINS",
    "STEAM_ALLOWED_IDS",
    "MCP_OAUTH_PUBLIC",
    "MCP_CLIENT_IP_HEADER",
    "MCP_CLIENT_IP_HOPS",
    "MCP_MAX_CONNECTIONS",
    "MCP_REQUEST_TIMEOUT",
];

/// What to say when the stdio transport was started with settings of the
/// HTTP one: most likely a container that was meant to serve HTTP and
/// lacks the `http` argument.
fn ignored_http_settings(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let set: Vec<&str> = HTTP_ONLY_VARS
        .into_iter()
        .filter(|name| env(name).is_some_and(|value| !value.trim().is_empty()))
        .collect();
    if set.is_empty() {
        return None;
    }
    Some(format!(
        "set but ignored: {}. These variables only apply to `mcp-server-steam http`, and this \
         process serves a single client on stdin and stdout. To serve HTTP, add the `http` \
         argument (with docker: after the image name)",
        set.join(", ")
    ))
}

/// The log level for `name`, and what to tell the operator when the name
/// is not one. A typo in LOG_LEVEL is not worth a server that stays down.
fn parse_log_level(name: &str) -> (LogLevel, Option<String>) {
    match LogLevel::named(name) {
        Some(level) => (level, None),
        None => (
            LogLevel::Info,
            Some(format!(
                "LOG_LEVEL `{}` is not a log level, logging at `info`. The levels are error, \
                 warn, info, debug and trace",
                crate::render::sanitize(name.trim(), 48)
            )),
        ),
    }
}

impl Config {
    /// Validates the command line and reads the secrets through `env`
    /// (pass [`process_env`]; tests pass a closure).
    pub fn resolve(cli: Cli, env: &dyn Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let global = cli.global;
        let command = cli.command.unwrap_or(Command::Stdio);
        // Only the oauth mode has no single account that every request
        // acts as. Everywhere else a missing STEAM_ID stops the start.
        let has_own_users = matches!(&command, Command::Http(args) if args.auth == AuthKind::Oauth);
        let user = global
            .steam_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::parse::<UserRef>)
            .transpose()?;
        // Before the missing STEAM_ID: who set an allow-list meant the
        // oauth mode, where STEAM_ID is optional, and forgot to ask for it.
        if let Command::Http(args) = &command {
            oauth_options_have_an_effect(args)?;
        }
        if user.is_none() && !has_own_users {
            return Err(ConfigError::MissingSteamId);
        }
        // What decides who may sign in is never looked up by name.
        if let (true, Some(UserRef::Vanity(name))) = (has_own_users, &user) {
            return Err(ConfigError::OAuthNeedsNumericSteamId { name: name.clone() });
        }
        // An empty STEAM_COUNTRY counts as not set, like every other
        // optional variable.
        let country = global
            .country
            .as_deref()
            .map(str::trim)
            .filter(|country| !country.is_empty());
        let region_explicit = country.is_some();
        let region = region(country.unwrap_or(DEFAULT_COUNTRY), &global.language)?;
        let data_dir = global
            .data_dir
            .filter(|dir| !dir.as_os_str().is_empty())
            .or_else(|| dirs::data_dir().map(|dir| dir.join("mcp-server-steam")))
            .ok_or(ConfigError::NoDataDir)?;
        let tool_prefix = global.tool_prefix.as_deref().unwrap_or_default();
        let tool_prefix =
            tool_prefix
                .parse::<ToolPrefix>()
                .map_err(|reason| ConfigError::InvalidToolPrefix {
                    value: crate::render::sanitize(tool_prefix.trim(), 48),
                    reason,
                })?;
        let steam_api_key = secret(env, STEAM_API_KEY_VAR);
        // A name is looked up through the Steam Web API. Without a key
        // that cannot work, and it is known here, before anything starts.
        if let (Some(UserRef::Vanity(name)), None) = (&user, &steam_api_key) {
            return Err(ConfigError::VanityNeedsApiKey { name: name.clone() });
        }
        let (log_level, unknown_level) = parse_log_level(&global.log_level);
        let mut warnings: Vec<String> = unknown_level.into_iter().collect();
        let transport = match command {
            Command::Stdio => {
                warnings.extend(ignored_http_settings(env));
                Transport::Stdio
            }
            Command::Http(args) => Transport::Http(http_settings(
                args,
                env,
                user.is_some(),
                steam_api_key.is_some(),
            )?),
        };
        Ok(Config {
            user,
            steam_api_key,
            itad_api_key: secret(env, ITAD_API_KEY_VAR),
            region,
            region_explicit,
            data_dir,
            log_level,
            legacy_protocol: !global.strict_protocol,
            tool_prefix,
            transport,
            warnings,
        })
    }
}

/// Options that would silently do nothing are refused: an operator who set
/// an allow-list believes it is being enforced.
fn oauth_options_have_an_effect(args: &HttpArgs) -> Result<(), ConfigError> {
    if args.auth == AuthKind::Oauth {
        return Ok(());
    }
    let option = if args.allowed_steam_ids.iter().any(Option::is_some) {
        "STEAM_ALLOWED_IDS (--allowed-steam-id)"
    } else if args.oauth_public {
        "--oauth-public (MCP_OAUTH_PUBLIC)"
    } else {
        return Ok(());
    };
    Err(ConfigError::OAuthOptionWithoutOAuth {
        option,
        auth: auth_name(args.auth),
    })
}

fn auth_name(kind: AuthKind) -> &'static str {
    match kind {
        AuthKind::None => "none",
        AuthKind::Token => "token",
        AuthKind::Oauth => "oauth",
    }
}

fn http_settings(
    args: HttpArgs,
    env: &dyn Fn(&str) -> Option<String>,
    has_user: bool,
    has_steam_api_key: bool,
) -> Result<HttpSettings, ConfigError> {
    let tokens = secret(env, AUTH_TOKENS_VAR);
    oauth_options_have_an_effect(&args)?;
    let auth = match (args.auth, tokens) {
        (AuthKind::None, None) => AuthSetting::None,
        (AuthKind::Token, Some(tokens)) => AuthSetting::Token(TokenSet::parse(&tokens)?),
        (AuthKind::Token, None) => return Err(ConfigError::MissingTokens),
        (kind @ (AuthKind::None | AuthKind::Oauth), Some(_)) => {
            return Err(ConfigError::UnusedTokens {
                auth: auth_name(kind),
            });
        }
        (AuthKind::Oauth, None) => {
            let public_url = args
                .public_url
                .as_ref()
                .ok_or(ConfigError::OAuthNeedsPublicUrl)?;
            ServerUrls::new(public_url)?;
            if !has_steam_api_key {
                return Err(ConfigError::OAuthNeedsApiKey);
            }
            AuthSetting::OAuth(login_setting(
                args.oauth_public,
                args.allowed_steam_ids.iter().copied().flatten().collect(),
                has_user,
            )?)
        }
    };
    http::check_exposure(
        args.listen,
        args.public_url.as_ref(),
        !matches!(auth, AuthSetting::None),
        args.allow_unauthenticated_remote,
    )?;
    if args.client_ip_header.is_none() && args.client_ip_hops != 1 {
        return Err(ConfigError::HopsWithoutHeader);
    }
    Ok(HttpSettings {
        listen: args.listen,
        public_url: args.public_url,
        auth,
        allowed_origins: args.allowed_origins,
        allow_unauthenticated_remote: args.allow_unauthenticated_remote,
        request_timeout: Duration::from_secs(args.request_timeout),
        client_ip_header: args.client_ip_header,
        client_ip_hops: usize::try_from(args.client_ip_hops).unwrap_or(1),
        max_connections: usize::try_from(args.max_connections)
            .unwrap_or(http::DEFAULT_MAX_CONNECTIONS),
    })
}

/// Who may sign in. Exactly one of "everyone" and "these accounts" has to
/// be chosen; neither and both are errors.
fn login_setting(
    public: bool,
    allowed: Vec<SteamId>,
    has_user: bool,
) -> Result<LoginSetting, ConfigError> {
    match (public, !allowed.is_empty(), has_user) {
        (true, true, _) => Err(ConfigError::OAuthPolicyConflict {
            restriction: "STEAM_ALLOWED_IDS (--allowed-steam-id)",
        }),
        (true, false, true) => Err(ConfigError::OAuthPolicyConflict {
            restriction: "STEAM_ID (--steam-id)",
        }),
        (true, false, false) => Ok(LoginSetting::Public),
        (false, false, false) => Err(ConfigError::OAuthNeedsLoginPolicy),
        (false, _, _) => Ok(LoginSetting::AllowList(allowed)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "76561197960287930";
    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn cli(args: &[&str]) -> Cli {
        let full = std::iter::once("mcp-server-steam").chain(args.iter().copied());
        Cli::try_parse_from(full).expect("arguments parse")
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn resolve(args: &[&str]) -> Result<Config, ConfigError> {
        Config::resolve(cli(args), &no_env)
    }

    /// For modes that must not build an authorization server.
    fn no_oauth(_: PublicUrl, _: LoginPolicy) -> anyhow::Result<Arc<OAuthServer>> {
        panic!("this mode has no authorization server")
    }

    fn http(config: Config) -> HttpSettings {
        match config.transport {
            Transport::Http(settings) => settings,
            Transport::Stdio => panic!("expected the http transport"),
        }
    }

    #[test]
    fn stdio_is_the_default_transport() {
        let config = resolve(&["--steam-id", USER, "--data-dir", "/tmp/steam"]).expect("config");
        assert!(matches!(config.transport, Transport::Stdio));
        assert_eq!(config.user, Some(UserRef::Id(USER.parse().expect("id"))));
        assert_eq!(config.region, Region::default());
        assert_eq!(config.data_dir, PathBuf::from("/tmp/steam"));
        assert_eq!(config.log_level, LogLevel::Info);
        assert!(
            config.legacy_protocol,
            "older revisions are served by default"
        );
        assert!(config.steam_api_key.is_none());

        let explicit =
            resolve(&["stdio", "--steam-id", USER, "--strict-protocol"]).expect("config");
        assert!(matches!(explicit.transport, Transport::Stdio));
        assert!(!explicit.legacy_protocol);
    }

    #[test]
    fn a_tool_prefix_is_optional_and_checked() {
        let default = resolve(&["--steam-id", USER]).expect("config");
        assert!(default.tool_prefix.is_empty());
        let blank = resolve(&["--steam-id", USER, "--tool-prefix", "  "]).expect("config");
        assert!(blank.tool_prefix.is_empty(), "blank means unset");
        let set =
            resolve(&["http", "--steam-id", USER, "--tool-prefix", "steam_"]).expect("config");
        assert_eq!(set.tool_prefix.as_str(), "steam_");

        let error = resolve(&["--steam-id", USER, "--tool-prefix", "my steam."]).expect_err("bad");
        assert_eq!(
            error,
            ConfigError::InvalidToolPrefix {
                value: "my steam.".to_owned(),
                reason: InvalidToolPrefix::Character,
            }
        );
        let message = error.to_string();
        for needle in [
            "TOOL_PREFIX `my steam.` is not usable",
            "only ASCII letters, digits, `_` and `-` are allowed",
            "such as `steam_`",
        ] {
            assert!(message.contains(needle), "{message}");
        }
        let long = "x".repeat(33);
        let error = resolve(&["--steam-id", USER, "--tool-prefix", &long]).expect_err("long");
        assert!(
            error
                .to_string()
                .contains("it has 33 characters and at most 32 are allowed"),
            "{error}"
        );
    }

    #[test]
    fn the_former_legacy_switch_is_gone() {
        // Older revisions are served without asking, so the option that
        // used to ask for them does not exist. The variable of the same
        // name is not read at all: a deployment that still sets it starts.
        let parsed = Cli::try_parse_from(["mcp-server-steam", "--legacy-protocol"]);
        assert!(parsed.is_err());
        let parsed = Cli::try_parse_from(["mcp-server-steam", "http", "--strict-protocol"]);
        assert!(parsed.expect("a global option").global.strict_protocol);
    }

    #[test]
    fn steam_id_is_required_and_checked() {
        assert_eq!(resolve(&[]).err(), Some(ConfigError::MissingSteamId));
        assert_eq!(
            resolve(&["--steam-id", "  "]).err(),
            Some(ConfigError::MissingSteamId)
        );
        let error = resolve(&["--steam-id", "12345"]).expect_err("too short");
        assert!(error.to_string().contains("17-digit steamid64"), "{error}");
    }

    #[test]
    fn user_refs_accept_ids_vanity_names_and_profile_urls() {
        let id = UserRef::Id(USER.parse().expect("id"));
        assert_eq!(USER.parse::<UserRef>(), Ok(id.clone()));
        assert_eq!(
            format!("https://steamcommunity.com/profiles/{USER}/").parse::<UserRef>(),
            Ok(id)
        );
        let gabe = UserRef::Vanity("gabelogannewell".to_owned());
        assert_eq!("gabelogannewell".parse::<UserRef>(), Ok(gabe.clone()));
        assert_eq!(
            "http://www.steamcommunity.com/id/gabelogannewell".parse::<UserRef>(),
            Ok(gabe)
        );
        for bad in [
            "",
            "x",
            "has space",
            "https://example.com/id/gabe",
            "103582791429521408",
        ] {
            assert!(bad.parse::<UserRef>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn region_is_normalized_and_validated() {
        let config = resolve(&[
            "--steam-id",
            USER,
            "--country",
            "de",
            "--language",
            "German",
        ])
        .expect("config");
        assert_eq!(config.region.country, "DE");
        assert_eq!(config.region.language, "german");
        assert!(config.region_explicit);
        // Nobody chose the default country, and the configuration says so.
        let defaulted = resolve(&["--steam-id", USER]).expect("config");
        assert_eq!(defaulted.region.country, DEFAULT_COUNTRY);
        assert!(!defaulted.region_explicit);
        let blank = resolve(&["--steam-id", USER, "--country", " "]).expect("config");
        assert_eq!(blank.region.country, DEFAULT_COUNTRY);
        assert!(!blank.region_explicit);
        assert_eq!(
            resolve(&["--steam-id", USER, "--country", "DEU"]).err(),
            Some(ConfigError::InvalidCountry("DEU".to_owned()))
        );
        assert_eq!(
            resolve(&["--steam-id", USER, "--language", "en-US"]).err(),
            Some(ConfigError::InvalidLanguage("en-US".to_owned()))
        );
    }

    #[test]
    fn secrets_come_from_the_environment_and_stay_redacted() {
        let env = |name: &str| match name {
            STEAM_API_KEY_VAR => Some("  STEAMKEY0123456789  ".to_owned()),
            ITAD_API_KEY_VAR => Some(String::new()),
            AUTH_TOKENS_VAR => Some(TOKEN.to_owned()),
            _ => None,
        };
        let args = ["http", "--steam-id", USER, "--auth", "token"];
        let config = Config::resolve(cli(&args), &env).expect("config");
        assert_eq!(
            config.steam_api_key.as_ref().map(Secret::expose),
            Some("STEAMKEY0123456789")
        );
        assert!(config.itad_api_key.is_none(), "blank means unset");
        let printed = format!("{config:?}");
        assert!(!printed.contains("STEAMKEY"), "{printed}");
        assert!(!printed.contains(TOKEN), "{printed}");
        assert!(printed.contains("[redacted]"), "{printed}");
    }

    #[test]
    fn http_defaults_are_local_and_unauthenticated() {
        let settings = http(resolve(&["http", "--steam-id", USER]).expect("config"));
        assert_eq!(settings.listen, "127.0.0.1:8080".parse().expect("address"));
        assert!(matches!(settings.auth, AuthSetting::None));
        assert!(settings.public_url.is_none());
        assert!(settings.allowed_origins.is_empty());
        assert_eq!(settings.request_timeout, http::DEFAULT_REQUEST_TIMEOUT);
        assert!(settings.client_ip_header.is_none());
        assert_eq!(settings.max_connections, http::DEFAULT_MAX_CONNECTIONS);
        let config = settings
            .into_http_config(USER.parse().ok(), no_oauth)
            .expect("http config");
        assert!(!config.auth.authenticates());
        assert_eq!(config.max_body_bytes, http::DEFAULT_MAX_BODY_BYTES);
        assert_eq!(config.client_ip, ClientIpSource::default());
    }

    #[test]
    fn http_options_are_parsed() {
        let env = |name: &str| (name == AUTH_TOKENS_VAR).then(|| format!("{TOKEN},{TOKEN}x"));
        let args = [
            "http",
            "--steam-id",
            USER,
            "--listen",
            "0.0.0.0:9000",
            "--auth",
            "token",
            "--public-url",
            "https://steam.example.com",
            "--allowed-origin",
            "https://claude.ai",
            "--allowed-origin",
            "http://localhost:6274,https://example.org",
            "--request-timeout",
            "30",
            "--client-ip-header",
            "X-Forwarded-For",
            "--max-connections",
            "64",
        ];
        let settings = http(Config::resolve(cli(&args), &env).expect("config"));
        assert_eq!(settings.allowed_origins.len(), 3);
        assert_eq!(settings.request_timeout, Duration::from_secs(30));
        assert_eq!(settings.max_connections, 64);
        assert_eq!(
            settings.public_url.as_ref().map(ToString::to_string),
            Some("https://steam.example.com".to_owned())
        );
        let user: SteamId = USER.parse().expect("id");
        // A token without an account to act as is not a configuration.
        let error = settings
            .clone()
            .into_http_config(None, no_oauth)
            .expect_err("no user");
        assert!(error.to_string().contains("STEAM_ID is not set"), "{error}");
        let config = settings
            .into_http_config(Some(user), no_oauth)
            .expect("http config");
        assert!(matches!(
            config.auth,
            AuthMode::Token { ref tokens, user: acting } if tokens.len() == 2 && acting == user
        ));
        assert_eq!(
            config
                .client_ip
                .header
                .as_ref()
                .map(::http::HeaderName::as_str),
            Some("x-forwarded-for")
        );
        assert_eq!(config.max_connections, 64);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn token_mode_and_tokens_must_agree() {
        let with_tokens = |name: &str| (name == AUTH_TOKENS_VAR).then(|| TOKEN.to_owned());
        let weak = |name: &str| (name == AUTH_TOKENS_VAR).then(|| "hunter2".to_owned());
        let token_mode = ["http", "--steam-id", USER, "--auth", "token"];
        assert_eq!(resolve(&token_mode).err(), Some(ConfigError::MissingTokens));
        let error = Config::resolve(cli(&token_mode), &weak).expect_err("weak token");
        assert_eq!(
            error,
            ConfigError::Tokens(TokenError::TooShort { position: 1 })
        );
        assert!(!error.to_string().contains("hunter2"), "{error}");
        let none_mode = ["http", "--steam-id", USER];
        assert_eq!(
            Config::resolve(cli(&none_mode), &with_tokens).err(),
            Some(ConfigError::UnusedTokens { auth: "none" })
        );
    }

    // -- oauth ---------------------------------------------------------------

    const OTHER: &str = "76561197960287931";
    const PUBLIC_URL: &str = "https://steam.example.com";

    fn with_api_key(name: &str) -> Option<String> {
        (name == STEAM_API_KEY_VAR).then(|| "STEAMKEY0123456789".to_owned())
    }

    fn oauth(extra: &[&str]) -> Result<Config, ConfigError> {
        let mut args = vec!["http", "--auth", "oauth"];
        args.extend_from_slice(extra);
        Config::resolve(cli(&args), &with_api_key)
    }

    fn login(config: Config) -> LoginSetting {
        match http(config).auth {
            AuthSetting::OAuth(login) => login,
            other => panic!("expected oauth, got {other:?}"),
        }
    }

    fn id(text: &str) -> SteamId {
        text.parse().expect("id")
    }

    #[test]
    fn oauth_refuses_to_start_without_saying_who_may_sign_in() {
        let error = oauth(&["--public-url", PUBLIC_URL]).expect_err("no policy");
        assert_eq!(error, ConfigError::OAuthNeedsLoginPolicy);
        let message = error.to_string();
        for needle in [
            "STEAM_ALLOWED_IDS",
            "STEAM_ID",
            "--oauth-public",
            "no default",
        ] {
            assert!(message.contains(needle), "{message}");
        }
    }

    #[test]
    fn oauth_private_mode_is_an_allow_list_united_with_steam_id() {
        // The allow-list alone; STEAM_ID is optional in this mode.
        let config = oauth(&[
            "--public-url",
            PUBLIC_URL,
            "--allowed-steam-id",
            &format!("{USER},{OTHER}"),
        ])
        .expect("config");
        assert!(config.user.is_none());
        let setting = login(config);
        assert_eq!(setting, LoginSetting::AllowList(vec![id(USER), id(OTHER)]));
        let policy = setting.policy(None).expect("policy");
        assert!(policy.allows(id(USER)) && policy.allows(id(OTHER)));
        assert_eq!(policy.allowed_accounts(), Some(2));

        // STEAM_ID alone: just the owner.
        let config = oauth(&["--public-url", PUBLIC_URL, "--steam-id", USER]).expect("config");
        assert_eq!(config.user, Some(UserRef::Id(id(USER))));
        let setting = login(config);
        assert_eq!(setting, LoginSetting::AllowList(vec![]));
        let policy = setting.policy(Some(id(USER))).expect("policy");
        assert!(policy.allows(id(USER)));
        assert!(!policy.allows(id(OTHER)));
        // Without the account the list would be empty, which is an error
        // and never an open door.
        assert_eq!(
            setting.policy(None).err(),
            Some(ConfigError::OAuthNeedsLoginPolicy)
        );

        // Both: united.
        let config = oauth(&[
            "--public-url",
            PUBLIC_URL,
            "--steam-id",
            USER,
            "--allowed-steam-id",
            OTHER,
        ])
        .expect("config");
        let policy = login(config).policy(Some(id(USER))).expect("policy");
        assert_eq!(policy.allowed_accounts(), Some(2));
        assert!(!policy.is_public());
    }

    #[test]
    fn what_feeds_the_allow_list_is_a_number_and_never_a_name() {
        // A custom URL name belongs to whoever holds it at the moment. If
        // the allow-list followed it, giving up or losing the name would
        // hand the server to the next holder.
        for name in [
            "gabelogannewell",
            "https://steamcommunity.com/id/gabelogannewell",
        ] {
            let error =
                oauth(&["--public-url", PUBLIC_URL, "--steam-id", name]).expect_err("a name");
            assert_eq!(
                error,
                ConfigError::OAuthNeedsNumericSteamId {
                    name: "gabelogannewell".to_owned()
                }
            );
            let message = error.to_string();
            for needle in [
                "--auth oauth",
                "`gabelogannewell`",
                "17-digit steamid64",
                "steamcommunity.com/profiles/<number>",
            ] {
                assert!(message.contains(needle), "{message}");
            }
            // Not even next to a proper allow-list, or in public mode.
            for extra in [
                ["--allowed-steam-id", OTHER].as_slice(),
                &["--oauth-public"],
            ] {
                let mut args = vec!["--public-url", PUBLIC_URL, "--steam-id", name];
                args.extend_from_slice(extra);
                assert!(
                    matches!(
                        oauth(&args),
                        Err(ConfigError::OAuthNeedsNumericSteamId { .. })
                    ),
                    "{args:?}"
                );
            }
        }
        // The number in any spelling is fine, and names are still accepted
        // where they only say whose data a single-user server reads.
        let profile = format!("https://steamcommunity.com/profiles/{USER}");
        assert!(oauth(&["--public-url", PUBLIC_URL, "--steam-id", &profile]).is_ok());
        for args in [
            ["--steam-id", "gabelogannewell"].as_slice(),
            &["http", "--steam-id", "gabelogannewell"],
        ] {
            assert!(
                Config::resolve(cli(args), &with_api_key).is_ok(),
                "{args:?}"
            );
        }
        // The list itself only ever took numbers.
        let parsed = Cli::try_parse_from([
            "mcp-server-steam",
            "http",
            "--auth",
            "oauth",
            "--allowed-steam-id",
            "gabelogannewell",
        ]);
        assert!(parsed.is_err());
    }

    #[test]
    fn the_client_address_comes_from_a_chosen_entry_of_the_proxy_header() {
        let env = |name: &str| (name == AUTH_TOKENS_VAR).then(|| TOKEN.to_owned());
        let settings = |extra: &[&str]| {
            let mut args = vec!["http", "--steam-id", USER, "--auth", "token"];
            args.extend_from_slice(extra);
            Config::resolve(cli(&args), &env).map(http)
        };
        let default = settings(&[]).expect("config");
        assert!(default.client_ip_header.is_none());
        assert_eq!(default.client_ip_hops, 1);
        let config = default
            .into_http_config(Some(id(USER)), no_oauth)
            .expect("config");
        assert!(!config.client_ip.tells_callers_apart());

        let one = settings(&["--client-ip-header", "X-Forwarded-For"]).expect("config");
        assert_eq!(
            one.client_ip_hops, 1,
            "the last entry unless told otherwise"
        );
        let two = settings(&[
            "--client-ip-header",
            "x-forwarded-for",
            "--client-ip-hops",
            "2",
        ])
        .expect("config");
        let config = two
            .into_http_config(Some(id(USER)), no_oauth)
            .expect("config");
        assert!(config.client_ip.tells_callers_apart());
        assert_eq!(config.client_ip.hops, 2);

        // A hop count without a header would silently do nothing.
        assert_eq!(
            settings(&["--client-ip-hops", "2"]).err(),
            Some(ConfigError::HopsWithoutHeader)
        );
        for bad in ["0", "9", "-1", "two"] {
            let parsed = Cli::try_parse_from([
                "mcp-server-steam",
                "http",
                "--client-ip-header",
                "x-forwarded-for",
                "--client-ip-hops",
                bad,
            ]);
            assert!(parsed.is_err(), "{bad}");
        }
    }

    #[test]
    fn oauth_public_mode_is_explicit_and_exclusive() {
        let config = oauth(&["--public-url", PUBLIC_URL, "--oauth-public"]).expect("config");
        assert!(config.user.is_none());
        let setting = login(config);
        assert_eq!(setting, LoginSetting::Public);
        assert!(setting.policy(None).expect("policy").is_public());

        let with_list = oauth(&[
            "--public-url",
            PUBLIC_URL,
            "--oauth-public",
            "--allowed-steam-id",
            USER,
        ])
        .expect_err("both");
        assert!(matches!(with_list, ConfigError::OAuthPolicyConflict { .. }));
        assert!(
            with_list.to_string().contains("STEAM_ALLOWED_IDS"),
            "{with_list}"
        );
        let with_user = oauth(&[
            "--public-url",
            PUBLIC_URL,
            "--oauth-public",
            "--steam-id",
            USER,
        ])
        .expect_err("both");
        assert!(with_user.to_string().contains("STEAM_ID"), "{with_user}");
        assert!(with_user.to_string().contains("Choose one"), "{with_user}");
    }

    #[test]
    fn oauth_needs_a_secure_public_url_and_the_api_key() {
        let private = ["--allowed-steam-id", USER];
        assert_eq!(
            oauth(&private).err(),
            Some(ConfigError::OAuthNeedsPublicUrl)
        );

        let mut insecure = private.to_vec();
        insecure.extend(["--public-url", "http://steam.example.com"]);
        let error = oauth(&insecure).expect_err("plain http");
        assert!(matches!(error, ConfigError::OAuthInsecurePublicUrl(_)));
        assert!(error.to_string().contains("must use https"), "{error}");

        // Plain http is fine on this machine, for trying things out.
        let mut local = private.to_vec();
        local.extend(["--public-url", "http://localhost:8080"]);
        assert!(oauth(&local).is_ok());

        let mut complete = vec!["http", "--auth", "oauth", "--public-url", PUBLIC_URL];
        complete.extend(private);
        let error = Config::resolve(cli(&complete), &no_env).expect_err("no key");
        assert_eq!(error, ConfigError::OAuthNeedsApiKey);
        assert!(error.to_string().contains("STEAM_API_KEY"), "{error}");

        // A path prefix is not supported, and says so.
        let parse = Cli::try_parse_from([
            "mcp-server-steam",
            "http",
            "--public-url",
            "https://example.com/steam",
        ]);
        let error = parse.expect_err("path prefix").to_string();
        assert!(error.contains("no path"), "{error}");
    }

    #[test]
    fn oauth_options_do_nothing_silently_in_other_modes() {
        let stray_list = resolve(&["http", "--steam-id", USER, "--allowed-steam-id", OTHER]);
        assert_eq!(
            stray_list.err(),
            Some(ConfigError::OAuthOptionWithoutOAuth {
                option: "STEAM_ALLOWED_IDS (--allowed-steam-id)",
                auth: "none"
            })
        );
        let stray_public = resolve(&["http", "--steam-id", USER, "--oauth-public"]);
        assert!(matches!(
            stray_public.err(),
            Some(ConfigError::OAuthOptionWithoutOAuth { auth: "none", .. })
        ));
        // And static tokens are not checked in oauth mode.
        let env = |name: &str| match name {
            AUTH_TOKENS_VAR => Some(TOKEN.to_owned()),
            other => with_api_key(other),
        };
        let args = [
            "http",
            "--auth",
            "oauth",
            "--public-url",
            PUBLIC_URL,
            "--oauth-public",
        ];
        assert_eq!(
            Config::resolve(cli(&args), &env).err(),
            Some(ConfigError::UnusedTokens { auth: "oauth" })
        );
    }

    #[test]
    fn oauth_serves_on_any_address_and_never_has_a_default_user() {
        let config = oauth(&[
            "--public-url",
            PUBLIC_URL,
            "--listen",
            "0.0.0.0:8080",
            "--steam-id",
            USER,
        ])
        .expect("authenticated, so not an exposure");
        let settings = http(config);
        // The policy handed to the authorization server is the united one.
        let mut seen = None;
        let outcome = settings.into_http_config(Some(id(USER)), |public_url, policy| {
            seen = Some((public_url.to_string(), policy));
            anyhow::bail!("stop here: building the server needs storage")
        });
        assert!(outcome.is_err());
        let (public_url, policy) = seen.expect("the builder was called");
        assert_eq!(public_url, PUBLIC_URL);
        assert!(policy.allows(id(USER)));
        assert!(!policy.allows(id(OTHER)));
    }

    #[test]
    fn a_public_url_without_authentication_is_refused() {
        // Loopback listener, default `--auth none`, but reachable through
        // whatever serves the public URL.
        let tunnelled = ["http", "--steam-id", USER, "--public-url", PUBLIC_URL];
        let error = resolve(&tunnelled).expect_err("refused");
        assert!(matches!(
            error,
            ConfigError::Exposure(UnauthenticatedExposure::PublicUrl { .. })
        ));
        assert!(
            error.to_string().contains("--i-understand-no-auth"),
            "{error}"
        );

        let mut acknowledged = tunnelled.to_vec();
        acknowledged.push("--i-understand-no-auth");
        assert!(resolve(&acknowledged).is_ok());
        let local = [
            "http",
            "--steam-id",
            USER,
            "--public-url",
            "http://localhost:8080",
        ];
        assert!(resolve(&local).is_ok());
    }

    #[test]
    fn no_auth_is_refused_off_loopback() {
        let exposed = ["http", "--steam-id", USER, "--listen", "0.0.0.0:8080"];
        let error = resolve(&exposed).expect_err("refused");
        assert!(matches!(error, ConfigError::Exposure(_)));
        assert!(
            error.to_string().contains("--i-understand-no-auth"),
            "{error}"
        );

        let mut acknowledged = exposed.to_vec();
        acknowledged.push("--i-understand-no-auth");
        let settings = http(resolve(&acknowledged).expect("config"));
        assert!(settings.allow_unauthenticated_remote);
    }

    #[test]
    fn clap_rejects_malformed_values() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("mcp-server-steam").chain(args.iter().copied()))
        };
        assert!(parse(&["http", "--listen", "localhost"]).is_err());
        assert!(parse(&["http", "--auth", "oauth"]).is_ok());
        assert!(parse(&["http", "--auth", "saml"]).is_err());
        assert!(parse(&["http", "--allowed-steam-id", "gabe"]).is_err());
        assert!(parse(&["http", "--allowed-steam-id", "12345"]).is_err());
        assert!(parse(&["http", "--client-ip-header", "not a header"]).is_err());
        assert!(parse(&["http", "--max-connections", "0"]).is_err());
        assert!(parse(&["http", "--public-url", "steam.example.com"]).is_err());
        assert!(parse(&["http", "--allowed-origin", "https://claude.ai/chat"]).is_err());
        assert!(parse(&["http", "--request-timeout", "0"]).is_err());
        // Secrets are not options, so they cannot end up in `ps` output.
        assert!(parse(&["--steam-api-key", "x"]).is_err());
        assert!(parse(&["http", "--auth-tokens", "x"]).is_err());
    }

    // -- what people type ----------------------------------------------------

    #[test]
    fn log_levels_have_an_alias_and_a_fallback() {
        let level = |name: &str| resolve(&["--steam-id", USER, "--log-level", name]);
        for (name, expected) in [
            ("error", LogLevel::Error),
            ("warn", LogLevel::Warn),
            ("warning", LogLevel::Warn),
            ("WARNING", LogLevel::Warn),
            ("Info", LogLevel::Info),
            ("DEBUG", LogLevel::Debug),
            (" trace ", LogLevel::Trace),
        ] {
            let config = level(name).expect("config");
            assert_eq!(config.log_level, expected, "{name}");
            assert!(config.warnings.is_empty(), "{name}: {:?}", config.warnings);
        }
        // A typo is not worth a server that stays down.
        let config = level("verbose").expect("the server still starts");
        assert_eq!(config.log_level, LogLevel::Info);
        assert_eq!(
            config.warnings,
            [
                "LOG_LEVEL `verbose` is not a log level, logging at `info`. The levels are error, \
                 warn, info, debug and trace"
            ]
        );
    }

    #[test]
    fn older_id_forms_and_urls_without_a_scheme_are_understood() {
        // One account in every spelling: 76561197960265728 + 22202, and
        // 22202 is 11101 * 2 + 0.
        let gabe = UserRef::Id(id(USER));
        for spelling in [
            "STEAM_0:0:11101",
            "STEAM_1:0:11101",
            "steam_0:0:11101",
            "[U:1:22202]",
            " [U:1:22202] ",
            "steamcommunity.com/profiles/76561197960287930",
            "www.steamcommunity.com/profiles/76561197960287930/",
        ] {
            assert_eq!(spelling.parse::<UserRef>(), Ok(gabe.clone()), "{spelling}");
        }
        // The odd half of the pair, and the first account there is.
        assert_eq!(
            "STEAM_0:1:11101".parse::<UserRef>(),
            Ok(UserRef::Id(id("76561197960287931")))
        );
        assert_eq!(
            "[U:1:1]".parse::<UserRef>(),
            Ok(UserRef::Id(id("76561197960265729")))
        );
        assert_eq!(
            "STEAM_0:1:0".parse::<UserRef>(),
            Ok(UserRef::Id(id("76561197960265729")))
        );
        assert_eq!(
            "steamcommunity.com/id/gabelogannewell".parse::<UserRef>(),
            Ok(UserRef::Vanity("gabelogannewell".to_owned()))
        );
        // A name may start like an id; only the colons make it one.
        assert_eq!(
            "steam_fan".parse::<UserRef>(),
            Ok(UserRef::Vanity("steam_fan".to_owned()))
        );

        // Not an individual account, or not a number that exists.
        for bad in [
            "STEAM_0:2:11101",
            "STEAM_0:0:4294967295",
            "STEAM_0:0",
            "STEAM_0:0:1:1",
            "STEAM_x:0:1",
            "[g:1:4]",
            "[U:0:22202]",
            "[U:1:22202:1]",
            "[U:1:99999999999]",
            "[U:1:]",
        ] {
            let error = bad.parse::<UserRef>().expect_err(bad).to_string();
            assert!(
                error.contains("STEAM_0:0:11101 or [U:1:22202]"),
                "{bad}: {error}"
            );
        }
        assert!(
            "steamcommunity.com/groups/valve"
                .parse::<UserRef>()
                .is_err()
        );
        // Whatever else it is, the message names what is accepted.
        let error = "gabe newell".parse::<UserRef>().expect_err("a space");
        let message = error.to_string();
        for needle in [
            "STEAM_ID `gabe newell` is not usable",
            "17-digit steamid64",
            "STEAM_0:0:11101",
            "[U:1:22202]",
            "profile URL",
            "vanity name",
        ] {
            assert!(message.contains(needle), "{message}");
        }
    }

    #[test]
    fn a_vanity_name_needs_the_api_key_to_be_looked_up() {
        for args in [
            ["--steam-id", "gabelogannewell"].as_slice(),
            &[
                "http",
                "--steam-id",
                "steamcommunity.com/id/gabelogannewell",
            ],
        ] {
            let error = resolve(args).expect_err("no key");
            assert_eq!(
                error,
                ConfigError::VanityNeedsApiKey {
                    name: "gabelogannewell".to_owned()
                }
            );
            let message = error.to_string();
            for needle in [
                "STEAM_ID `gabelogannewell` is a vanity name",
                "Set STEAM_API_KEY",
                "or set STEAM_ID to the 17-digit steamid64",
            ] {
                assert!(message.contains(needle), "{message}");
            }
            assert!(
                Config::resolve(cli(args), &with_api_key).is_ok(),
                "{args:?}"
            );
        }
        // The number needs no key.
        assert!(resolve(&["--steam-id", USER]).is_ok());
    }

    #[test]
    fn region_mistakes_get_a_suggestion() {
        for country in ["UK", "uk"] {
            let error =
                resolve(&["--steam-id", USER, "--country", country]).expect_err("not a code");
            assert_eq!(
                error.to_string(),
                format!(
                    "STEAM_COUNTRY `{country}` is not an ISO 3166-1 country code; did you mean \
                     GB?"
                )
            );
        }
        assert!(resolve(&["--steam-id", USER, "--country", "GB"]).is_ok());

        for (code, name) in LANGUAGE_CODES {
            let error =
                resolve(&["--steam-id", USER, "--language", code]).expect_err("a language code");
            assert_eq!(
                error,
                ConfigError::LanguageCode {
                    value: code.to_owned(),
                    suggestion: name
                }
            );
            assert!(
                error
                    .to_string()
                    .ends_with(&format!("did you mean {name}?")),
                "{error}"
            );
        }
        let error = resolve(&["--steam-id", USER, "--language", "EN"]).expect_err("a code");
        assert!(
            error.to_string().contains("did you mean english?"),
            "{error}"
        );
        let codes: Vec<&str> = LANGUAGE_CODES.iter().map(|(code, _)| *code).collect();
        assert_eq!(
            codes,
            [
                "en", "de", "fr", "es", "it", "ja", "ko", "pt", "ru", "zh", "pl", "tr"
            ]
        );
        // Steam has more languages than this server knows; other values
        // pass as they are, two letters or more.
        for language in ["english", "koreana", "latam", "schinese", "xx"] {
            let config = resolve(&["--steam-id", USER, "--language", language]).expect(language);
            assert_eq!(config.region.language, language);
        }
    }

    #[test]
    fn an_allow_list_takes_spaces_and_empty_entries() {
        let spaced = format!("{USER}, {OTHER}");
        let trailing = format!(" {USER} ,, {OTHER}, ");
        for list in [spaced.as_str(), trailing.as_str()] {
            let config =
                oauth(&["--public-url", PUBLIC_URL, "--allowed-steam-id", list]).expect(list);
            assert_eq!(
                login(config),
                LoginSetting::AllowList(vec![id(USER), id(OTHER)]),
                "{list:?}"
            );
        }
        // A list of nothing allows nobody, like no list.
        for empty in ["", " ", ", ,"] {
            assert_eq!(
                oauth(&["--public-url", PUBLIC_URL, "--allowed-steam-id", empty]).err(),
                Some(ConfigError::OAuthNeedsLoginPolicy),
                "{empty:?}"
            );
            assert!(
                resolve(&["http", "--steam-id", USER, "--allowed-steam-id", empty]).is_ok(),
                "{empty:?}: nothing was asked for"
            );
        }
        // What is not empty is still a 17-digit steamid64, or refused.
        let parsed = Cli::try_parse_from([
            "mcp-server-steam",
            "http",
            "--allowed-steam-id",
            &format!("{USER}, gabe"),
        ]);
        let error = parsed.expect_err("a name").to_string();
        assert!(error.contains("not a valid 17-digit steamid64"), "{error}");
    }

    #[test]
    fn an_allow_list_without_oauth_is_named_before_a_missing_steam_id() {
        // Who sets an allow-list means the oauth mode, where STEAM_ID is
        // optional. Asking for STEAM_ID would send them the wrong way.
        for (args, option, auth) in [
            (
                [
                    "http",
                    "--public-url",
                    PUBLIC_URL,
                    "--allowed-steam-id",
                    USER,
                ]
                .as_slice(),
                "STEAM_ALLOWED_IDS (--allowed-steam-id)",
                "none",
            ),
            (
                &["http", "--oauth-public"],
                "--oauth-public (MCP_OAUTH_PUBLIC)",
                "none",
            ),
            (
                &["http", "--auth", "token", "--allowed-steam-id", USER],
                "STEAM_ALLOWED_IDS (--allowed-steam-id)",
                "token",
            ),
        ] {
            let error = Config::resolve(cli(args), &with_api_key).expect_err("refused");
            assert_eq!(
                error,
                ConfigError::OAuthOptionWithoutOAuth { option, auth },
                "{args:?}"
            );
            let message = error.to_string();
            assert!(
                message.contains("only has an effect with --auth oauth"),
                "{message}"
            );
            assert!(
                message.contains("Pass --auth oauth (or MCP_AUTH=oauth)"),
                "{message}"
            );
        }
        // Without such an option, the missing account is still the news.
        assert_eq!(resolve(&["http"]).err(), Some(ConfigError::MissingSteamId));
    }

    #[test]
    fn listen_takes_an_address_or_a_host_name_with_a_port() {
        let listen =
            |value: &str| Cli::try_parse_from(["mcp-server-steam", "http", "--listen", value]);
        let address = |value: &str| match listen(value).expect(value).command {
            Some(Command::Http(args)) => args.listen,
            other => panic!("expected http, got {other:?}"),
        };
        assert_eq!(address("0.0.0.0:9000"), "0.0.0.0:9000".parse().expect("ok"));
        assert_eq!(address("[::1]:9000"), "[::1]:9000".parse().expect("ok"));
        // The name every machine has, as IPv4 like the default.
        assert_eq!(
            address("localhost:8080"),
            "127.0.0.1:8080".parse().expect("ok")
        );
        // What is no address says what one looks like.
        for bad in ["localhost", "8080", ":8080", "localhost:http", "0.0.0.0"] {
            let error = listen(bad).expect_err(bad).to_string();
            assert!(
                error.contains("use an IP address and a port, such as 127.0.0.1:8080"),
                "{bad}: {error}"
            );
        }
        let error = listen("no-such-host.invalid:8080")
            .expect_err("a name nobody has")
            .to_string();
        assert!(
            error.contains("cannot look up the host name `no-such-host.invalid`"),
            "{error}"
        );
        assert!(error.contains("such as 127.0.0.1:8080"), "{error}");
    }

    #[test]
    fn stdio_says_which_http_settings_it_ignores() {
        let env = |name: &str| match name {
            "MCP_AUTH" => Some("token".to_owned()),
            "MCP_LISTEN" => Some("0.0.0.0:8080".to_owned()),
            "MCP_PUBLIC_URL" => Some("  ".to_owned()),
            AUTH_TOKENS_VAR => Some(TOKEN.to_owned()),
            _ => None,
        };
        for args in [
            ["--steam-id", USER].as_slice(),
            &["stdio", "--steam-id", USER],
        ] {
            let config = Config::resolve(cli(args), &env).expect("stdio starts");
            assert!(matches!(config.transport, Transport::Stdio));
            let [warning] = config.warnings.as_slice() else {
                panic!("one warning, got {:?}", config.warnings);
            };
            assert_eq!(
                warning,
                "set but ignored: MCP_LISTEN, MCP_AUTH, MCP_AUTH_TOKENS. These variables only \
                 apply to `mcp-server-steam http`, and this process serves a single client on \
                 stdin and stdout. To serve HTTP, add the `http` argument (with docker: after \
                 the image name)"
            );
            assert!(!warning.contains(TOKEN), "names only");
        }
        // Each of the variables the report names is noticed by itself.
        for variable in [
            "MCP_AUTH",
            "MCP_LISTEN",
            "MCP_PUBLIC_URL",
            "STEAM_ALLOWED_IDS",
            "MCP_AUTH_TOKENS",
        ] {
            let env = |name: &str| (name == variable).then(|| "x".to_owned());
            let config = Config::resolve(cli(&["--steam-id", USER]), &env).expect("stdio starts");
            assert_eq!(config.warnings.len(), 1, "{variable}");
            assert!(config.warnings[0].contains(variable), "{variable}");
        }
        // Nothing to say without them, or where they apply.
        assert!(
            resolve(&["--steam-id", USER])
                .expect("ok")
                .warnings
                .is_empty()
        );
        let token_mode = ["http", "--steam-id", USER, "--auth", "token"];
        let http = Config::resolve(cli(&token_mode), &env).expect("http starts");
        assert!(http.warnings.is_empty(), "{:?}", http.warnings);
    }

    #[test]
    fn the_examples_in_the_help_are_configurations_that_start() {
        use clap::CommandFactory;
        let command = Cli::command();
        // The option a variable stands for: STEAM_ID is --steam-id.
        let option_for = |variable: &str| {
            let http = command.find_subcommand("http").expect("the http command");
            command
                .get_arguments()
                .chain(http.get_arguments())
                .find(|arg| arg.get_env().is_some_and(|name| name == variable))
                .and_then(|arg| arg.get_long())
                .map(|long| format!("--{long}"))
        };
        let examples = SECRETS_HELP
            .split_once("Examples:\n")
            .expect("the examples")
            .1
            .replace("\\\n", " ");
        let mut started = 0;
        for example in examples.lines() {
            let words: Vec<&str> = example.split_whitespace().collect();
            let Some(binary) = words.iter().position(|word| *word == "mcp-server-steam") else {
                panic!("an example that does not run the server: {example}");
            };
            if words[0] == "docker" {
                continue;
            }
            // `...` stands for a secret of the reader's own.
            let mut secrets = Vec::new();
            let mut args: Vec<String> = words[binary..]
                .iter()
                .map(|word| (*word).to_owned())
                .collect();
            for assignment in &words[..binary] {
                let (name, value) = assignment.split_once('=').expect("NAME=value");
                match name {
                    STEAM_API_KEY_VAR | ITAD_API_KEY_VAR => {
                        secrets.push((name, "STEAMKEY0123456789".to_owned()));
                    }
                    AUTH_TOKENS_VAR => secrets.push((name, TOKEN.to_owned())),
                    _ => {
                        args.push(option_for(name).unwrap_or_else(|| panic!("{name}?")));
                        args.push(value.to_owned());
                    }
                }
            }
            let env = |name: &str| {
                secrets
                    .iter()
                    .find(|(secret, _)| *secret == name)
                    .map(|(_, value)| value.clone())
            };
            let cli =
                Cli::try_parse_from(&args).unwrap_or_else(|error| panic!("{example}: {error}"));
            let config =
                Config::resolve(cli, &env).unwrap_or_else(|error| panic!("{example}: {error}"));
            assert!(
                config.warnings.is_empty(),
                "{example}: {:?}",
                config.warnings
            );
            started += 1;
        }
        assert_eq!(started, 3, "every example was tried:\n{examples}");
    }

    #[test]
    fn help_documents_the_environment() {
        use clap::CommandFactory;
        let mut command = Cli::command();
        let help = command.render_long_help().to_string();
        for needle in [
            "STEAM_ID",
            "STEAM_API_KEY",
            "ITAD_API_KEY",
            "STEAM_COUNTRY",
            "STEAM_LANGUAGE",
            "STEAM_MCP_DATA_DIR",
            "LOG_LEVEL",
            "MCP_STRICT_PROTOCOL",
            "--strict-protocol",
            "TOOL_PREFIX",
            "--tool-prefix",
            "MCP_AUTH_TOKENS",
            "stdio",
            "http",
        ] {
            assert!(help.contains(needle), "help lacks {needle}:\n{help}");
        }
        command.build();
        let http = command
            .find_subcommand_mut("http")
            .expect("http subcommand")
            .render_long_help()
            .to_string();
        for needle in [
            "--listen",
            "--public-url",
            "--auth",
            "--allowed-origin",
            "--i-understand-no-auth",
            "MCP_AUTH_TOKENS",
            "/healthz",
            "oauth",
            "--allowed-steam-id",
            "STEAM_ALLOWED_IDS",
            "--oauth-public",
            "MCP_OAUTH_PUBLIC",
            "--client-ip-header",
            "MCP_CLIENT_IP_HEADER",
            "--max-connections",
            "reverse proxy that terminates TLS",
            "/authorize",
        ] {
            assert!(http.contains(needle), "http help lacks {needle}:\n{http}");
        }
    }
}
