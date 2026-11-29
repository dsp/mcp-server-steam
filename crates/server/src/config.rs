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
use std::time::Duration;

use clap::builder::FalseyValueParser;
use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use steam_mcp_core::SteamId;
use steam_mcp_core::model::Region;

use crate::http::auth::{AuthMode, TokenError, TokenSet};
use crate::http::origin::{Origin, PublicUrl};
use crate::http::{self, HttpConfig, UnauthenticatedExposure};
use crate::secret::Secret;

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
                   search, game details and deals work without it.
  ITAD_API_KEY     IsThereAnyDeal API key. Optional: adds price history to buy
                   advice and deals.
  MCP_AUTH_TOKENS  Bearer tokens for `http --auth token`: comma separated, at
                   least 32 characters each (e.g. `openssl rand -hex 32`).

Examples:
  STEAM_ID=76561197960287930 STEAM_API_KEY=... mcp-server-steam
  docker run -i -e STEAM_ID -e STEAM_API_KEY mcp-server-steam
  MCP_AUTH_TOKENS=... mcp-server-steam http --listen 0.0.0.0:8080 --auth token \\
      --public-url https://steam.example.com";

const HTTP_HELP: &str = "\
Endpoints: POST /mcp (MCP, stateless, JSON responses) and GET /healthz.

With `--auth token`, set MCP_AUTH_TOKENS in the environment: one or more
comma-separated bearer tokens of at least 32 characters. Clients send
`Authorization: Bearer <token>`; every token acts as the configured STEAM_ID.

Requests are checked before they reach a tool: the Host header must be
localhost, the listen address or the --public-url host; an Origin header, when
present, must be the --public-url or an --allowed-origin; bodies are limited
to 1 MiB.";

/// The command line, as clap parsed it.
#[derive(Debug, Parser)]
#[command(
    name = "mcp-server-steam",
    version,
    about = "Steam advisor MCP server: play history, buy advice and recommendations.",
    long_about = "Steam advisor MCP server: play history, buy advice and recommendations \
                  steered by the user's saved preferences.\n\nSpeaks MCP revision 2026-07-28 \
                  over stdio (the default, one client per process) or stateless HTTP. Every \
                  option can also be set through the environment variable shown next to it.",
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
    /// Steam account to act as: a 17-digit steamid64, a custom URL name
    /// (vanity) or a profile URL. Required.
    #[arg(
        long,
        env = "STEAM_ID",
        hide_env_values = true,
        global = true,
        value_name = "ID"
    )]
    pub steam_id: Option<String>,

    /// Store region for prices and availability: a two-letter country code.
    #[arg(
        long,
        env = "STEAM_COUNTRY",
        hide_env_values = true,
        global = true,
        value_name = "CC",
        default_value = "US"
    )]
    pub country: String,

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

    /// How much to log, to stderr.
    #[arg(
        long,
        env = "LOG_LEVEL",
        hide_env_values = true,
        global = true,
        value_enum,
        ignore_case = true,
        value_name = "LEVEL",
        default_value = "info"
    )]
    pub log_level: LogLevel,

    /// Also accept MCP revisions before 2026-07-28 (clients that still send
    /// `initialize`). Off by default; the server stays stateless either way.
    #[arg(
        long,
        env = "MCP_LEGACY_PROTOCOL",
        hide_env_values = true,
        global = true,
        action = ArgAction::SetTrue,
        value_parser = FalseyValueParser::new()
    )]
    pub legacy_protocol: bool,
}

/// Options of the `http` transport.
// The doc comments below are `--help` text, where `<...>` would be noise.
#[allow(rustdoc::bare_urls)]
#[derive(Debug, Args)]
pub struct HttpArgs {
    /// Address and port to listen on.
    #[arg(
        long,
        env = "MCP_LISTEN",
        hide_env_values = true,
        value_name = "ADDR",
        default_value = "127.0.0.1:8080"
    )]
    pub listen: SocketAddr,

    /// URL clients use to reach this server, e.g. https://steam.example.com
    /// (scheme, host and optional port; the endpoint is always /mcp). Set
    /// it behind a reverse proxy or tunnel so its host name is accepted.
    #[arg(
        long,
        env = "MCP_PUBLIC_URL",
        hide_env_values = true,
        value_name = "URL"
    )]
    pub public_url: Option<PublicUrl>,

    /// How clients authenticate. `none` is refused on non-loopback
    /// addresses unless --i-understand-no-auth is given.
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
}

/// Log verbosity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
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
        // Profile URLs are what people have at hand; take the last segment.
        let text = ["https://", "http://"]
            .iter()
            .find_map(|scheme| text.strip_prefix(scheme))
            .map(|rest| rest.strip_prefix("www.").unwrap_or(rest))
            .map_or(Ok(text), |rest| {
                rest.strip_prefix("steamcommunity.com/profiles/")
                    .or_else(|| rest.strip_prefix("steamcommunity.com/id/"))
                    .ok_or_else(|| {
                        invalid("the URL is not a steamcommunity.com/profiles/ or /id/ profile URL")
                    })
            })?;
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
                "a vanity name is 2 to 32 letters, digits, `_` or `-`",
            ));
        }
        Ok(UserRef::Vanity(text.to_owned()))
    }
}

/// Which transport to serve, with its settings.
#[derive(Debug, Clone)]
pub enum Transport {
    Stdio,
    Http(HttpSettings),
}

/// Validated settings of the HTTP transport.
///
/// One step short of [`HttpConfig`]: the token mode needs the configured
/// user as a [`SteamId`], which is only known once a vanity name has been
/// resolved. [`HttpSettings::into_http_config`] takes that last step.
#[derive(Debug, Clone)]
pub struct HttpSettings {
    pub listen: SocketAddr,
    pub public_url: Option<PublicUrl>,
    pub auth: AuthSetting,
    pub allowed_origins: Vec<Origin>,
    pub allow_unauthenticated_remote: bool,
    pub request_timeout: Duration,
}

/// The authentication mode with its validated credentials.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum AuthSetting {
    None,
    Token(TokenSet),
}

impl HttpSettings {
    /// The runtime configuration, with `user` as the configured account.
    pub fn into_http_config(self, user: SteamId) -> HttpConfig {
        let auth = match self.auth {
            AuthSetting::None => AuthMode::None,
            AuthSetting::Token(tokens) => AuthMode::Token { tokens, user },
        };
        HttpConfig {
            public_url: self.public_url,
            allowed_origins: self.allowed_origins,
            allow_unauthenticated_remote: self.allow_unauthenticated_remote,
            request_timeout: self.request_timeout,
            ..HttpConfig::new(self.listen, auth)
        }
    }
}

/// Everything the process needs to start, validated.
#[derive(Debug, Clone)]
pub struct Config {
    /// The Steam account stdio requests, unauthenticated HTTP requests and
    /// bearer tokens act as.
    pub user: UserRef,
    /// Absent: tools that need the Steam Web API report "not configured".
    pub steam_api_key: Option<Secret>,
    /// Absent: no price history.
    pub itad_api_key: Option<Secret>,
    pub region: Region,
    pub data_dir: PathBuf,
    pub log_level: LogLevel,
    /// Also accept MCP revisions before 2026-07-28.
    pub legacy_protocol: bool,
    pub transport: Transport,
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
    #[error("STEAM_COUNTRY `{0}` is not a two-letter ISO 3166-1 country code such as US, DE or JP")]
    InvalidCountry(String),
    #[error(
        "STEAM_LANGUAGE `{0}` is not a Steam language name such as english, german or schinese"
    )]
    InvalidLanguage(String),
    #[error(
        "cannot determine a data directory on this platform; set STEAM_MCP_DATA_DIR (or pass \
         --data-dir) to a writable directory"
    )]
    NoDataDir,
    #[error(
        "--auth token needs MCP_AUTH_TOKENS in the environment: one or more comma-separated \
         bearer tokens of at least 32 characters each (e.g. `openssl rand -hex 32`)"
    )]
    MissingTokens,
    #[error("MCP_AUTH_TOKENS is not usable: {0}")]
    Tokens(#[from] TokenError),
    #[error(
        "MCP_AUTH_TOKENS is set but --auth is `none`, so the tokens would not be checked. Pass \
         --auth token (or MCP_AUTH=token) to require them, or unset MCP_AUTH_TOKENS"
    )]
    UnusedTokens,
    #[error(transparent)]
    Exposure(#[from] UnauthenticatedExposure),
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

fn region(country: &str, language: &str) -> Result<Region, ConfigError> {
    let country = country.trim();
    if country.len() != 2 || !country.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(ConfigError::InvalidCountry(country.to_owned()));
    }
    let language = language.trim();
    if !(2..=20).contains(&language.len()) || !language.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(ConfigError::InvalidLanguage(language.to_owned()));
    }
    Ok(Region {
        country: country.to_ascii_uppercase(),
        language: language.to_ascii_lowercase(),
    })
}

impl Config {
    /// Validates the command line and reads the secrets through `env`
    /// (pass [`process_env`]; tests pass a closure).
    pub fn resolve(cli: Cli, env: &dyn Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let global = cli.global;
        let user = global
            .steam_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or(ConfigError::MissingSteamId)?
            .parse::<UserRef>()?;
        let region = region(&global.country, &global.language)?;
        let data_dir = global
            .data_dir
            .filter(|dir| !dir.as_os_str().is_empty())
            .or_else(|| dirs::data_dir().map(|dir| dir.join("mcp-server-steam")))
            .ok_or(ConfigError::NoDataDir)?;
        let transport = match cli.command.unwrap_or(Command::Stdio) {
            Command::Stdio => Transport::Stdio,
            Command::Http(args) => Transport::Http(http_settings(args, env)?),
        };
        Ok(Config {
            user,
            steam_api_key: secret(env, STEAM_API_KEY_VAR),
            itad_api_key: secret(env, ITAD_API_KEY_VAR),
            region,
            data_dir,
            log_level: global.log_level,
            legacy_protocol: global.legacy_protocol,
            transport,
        })
    }
}

fn http_settings(
    args: HttpArgs,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<HttpSettings, ConfigError> {
    let tokens = secret(env, AUTH_TOKENS_VAR);
    let auth = match (args.auth, tokens) {
        (AuthKind::None, None) => AuthSetting::None,
        (AuthKind::None, Some(_)) => return Err(ConfigError::UnusedTokens),
        (AuthKind::Token, None) => return Err(ConfigError::MissingTokens),
        (AuthKind::Token, Some(tokens)) => AuthSetting::Token(TokenSet::parse(&tokens)?),
    };
    http::check_exposure(
        args.listen,
        !matches!(auth, AuthSetting::None),
        args.allow_unauthenticated_remote,
    )?;
    Ok(HttpSettings {
        listen: args.listen,
        public_url: args.public_url,
        auth,
        allowed_origins: args.allowed_origins,
        allow_unauthenticated_remote: args.allow_unauthenticated_remote,
        request_timeout: Duration::from_secs(args.request_timeout),
    })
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
        assert_eq!(config.user, UserRef::Id(USER.parse().expect("id")));
        assert_eq!(config.region, Region::default());
        assert_eq!(config.data_dir, PathBuf::from("/tmp/steam"));
        assert_eq!(config.log_level, LogLevel::Info);
        assert!(!config.legacy_protocol);
        assert!(config.steam_api_key.is_none());

        let explicit =
            resolve(&["stdio", "--steam-id", USER, "--legacy-protocol"]).expect("config");
        assert!(matches!(explicit.transport, Transport::Stdio));
        assert!(explicit.legacy_protocol);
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
        let config = settings.into_http_config(USER.parse().expect("id"));
        assert!(!config.auth.authenticates());
        assert_eq!(config.max_body_bytes, http::DEFAULT_MAX_BODY_BYTES);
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
        ];
        let settings = http(Config::resolve(cli(&args), &env).expect("config"));
        assert_eq!(settings.allowed_origins.len(), 3);
        assert_eq!(settings.request_timeout, Duration::from_secs(30));
        assert_eq!(
            settings.public_url.as_ref().map(ToString::to_string),
            Some("https://steam.example.com".to_owned())
        );
        let user: SteamId = USER.parse().expect("id");
        let config = settings.into_http_config(user);
        assert!(matches!(
            config.auth,
            AuthMode::Token { ref tokens, user: acting } if tokens.len() == 2 && acting == user
        ));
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
            Some(ConfigError::UnusedTokens)
        );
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
        assert!(parse(&["http", "--auth", "oauth"]).is_err());
        assert!(parse(&["http", "--public-url", "steam.example.com"]).is_err());
        assert!(parse(&["http", "--allowed-origin", "https://claude.ai/chat"]).is_err());
        assert!(parse(&["http", "--request-timeout", "0"]).is_err());
        assert!(parse(&["--log-level", "loud"]).is_err());
        assert!(parse(&["--log-level", "DEBUG"]).is_ok());
        // Secrets are not options, so they cannot end up in `ps` output.
        assert!(parse(&["--steam-api-key", "x"]).is_err());
        assert!(parse(&["http", "--auth-tokens", "x"]).is_err());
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
            "MCP_LEGACY_PROTOCOL",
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
        ] {
            assert!(http.contains(needle), "http help lacks {needle}:\n{http}");
        }
    }
}
