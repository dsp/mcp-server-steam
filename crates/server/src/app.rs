//! The process: logging, signals, and running the configured transport.

use std::time::Duration;

use anyhow::Context;
use tokio_util::sync::CancellationToken;
use tracing::Level;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::bootstrap::{self, Backend, ConfiguredUser};
use crate::config::{Config, ConfigError, HttpSettings, LogLevel, Transport};
use crate::http::auth::AuthMode;
use crate::http::{self, HttpConfig};
use crate::identity::Identity;
use crate::maintenance;
use crate::server::{Services, SteamMcpServer};
use crate::stdio;
use crate::tool_prefix::ToolPrefix;

/// Log target prefix of the MCP library.
const MCP_LIBRARY: &str = "rmcp";

/// What is logged at `level`.
///
/// The MCP library is kept one step quieter than everything else. At
/// `info` it would write three lines for every request; at `debug` it
/// writes whole messages, which contain tool arguments and results: the
/// memories and libraries of users. Those only appear when the operator
/// asks for `trace`.
fn log_filter(level: LogLevel) -> Targets {
    let targets = Targets::new().with_default(Level::from(level));
    match level {
        LogLevel::Info => targets.with_target(MCP_LIBRARY, Level::WARN),
        LogLevel::Debug => targets.with_target(MCP_LIBRARY, Level::INFO),
        _ => targets,
    }
}

/// The logger: `level` and above, one line per event, written to `writer`.
///
/// A failed write is dropped silently. The default is to report it on
/// stderr, which panics when stderr itself is what failed (a closed pipe),
/// and a panic in the middle of whatever was being logged is worse than a
/// lost line.
fn subscriber<W>(level: LogLevel, writer: W) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    tracing_subscriber::registry().with(log_filter(level)).with(
        tracing_subscriber::fmt::layer()
            .with_writer(writer)
            .log_internal_errors(false),
    )
}

/// Sends logs to stderr. stdout is never written to: on the stdio
/// transport it carries the protocol.
///
/// Returns an error when a global subscriber is already installed.
pub fn init_logging(level: LogLevel) -> anyhow::Result<()> {
    subscriber(level, std::io::stderr)
        .try_init()
        .map_err(|error| anyhow::anyhow!("cannot install the logger: {error}"))
}

/// Starts the shutdown, then says why. In this order: the log line is a
/// courtesy and must never stand between a signal and the shutdown, which
/// it would if writing it blocked or panicked.
fn begin_shutdown(trigger: &CancellationToken, reason: &str) {
    trigger.cancel();
    tracing::info!("{reason}, shutting down");
}

/// A token that is cancelled on SIGINT (Ctrl-C) or SIGTERM, which is what
/// `docker stop` and process managers send.
///
/// Must be called inside a Tokio runtime.
pub fn shutdown_on_signals() -> anyhow::Result<CancellationToken> {
    let token = CancellationToken::new();
    let trigger = token.clone();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).context("cannot listen for SIGTERM")?;
        let mut interrupt = signal(SignalKind::interrupt()).context("cannot listen for SIGINT")?;
        tokio::spawn(async move {
            let reason = tokio::select! {
                _ = terminate.recv() => "received SIGTERM",
                _ = interrupt.recv() => "received SIGINT",
            };
            begin_shutdown(&trigger, reason);
        });
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        let reason = match tokio::signal::ctrl_c().await {
            Ok(()) => "received Ctrl-C",
            Err(_) => "cannot listen for Ctrl-C",
        };
        begin_shutdown(&trigger, reason);
    });
    Ok(token)
}

/// Builds the backend and serves the configured transport until the client
/// leaves (stdio) or a shutdown signal arrives.
pub async fn run(config: Config) -> anyhow::Result<()> {
    // First, before anything can fail or the client can leave: a setting
    // that was ignored is often why the rest does not do what was meant.
    for warning in &config.warnings {
        tracing::warn!("{warning}");
    }
    if config.steam_api_key.is_none() {
        tracing::warn!(
            "STEAM_API_KEY is not set: library, play history and wishlist tools will report \
             that they are not configured"
        );
    }
    #[cfg(not(feature = "interop"))]
    let backend = bootstrap::build_services(&config).await?;
    // The test build for `tests/interop` may be pointed at stand-ins for
    // Steam; see `crate::interop`.
    #[cfg(feature = "interop")]
    let backend = bootstrap::build_services_with(
        &config,
        crate::interop::overrides(&crate::config::process_env)?,
    )
    .await?;
    let shutdown = shutdown_on_signals()?;
    serve(config, &backend, shutdown).await
}

/// Serves the transport of `config` on `backend` until the client leaves
/// (stdio) or `shutdown` is cancelled.
pub async fn serve(
    config: Config,
    backend: &Backend,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let options = McpOptions::of(&config);
    match config.transport {
        Transport::Stdio => {
            // Nothing to authenticate on a pipe: the configured account acts.
            let identity = unauthenticated_identity(&backend.user)?;
            let server = mcp_server(backend, identity, &options);
            // A stdio server lives as long as one client session, so the
            // clean-up runs once, beside the session rather than before it.
            let maintenance = backend.maintenance();
            tokio::spawn(async move { maintenance.run_once().await });
            stdio::serve_stdio(server, shutdown).await
        }
        Transport::Http(settings) => {
            let (server, http_config) = http_app(settings, &options, backend)?;
            let janitor = backend
                .maintenance()
                .spawn(maintenance::INTERVAL, shutdown.clone());
            let outcome = http::serve(server, http_config, shutdown.clone()).await;
            // Also when serving ended by itself (the address was taken).
            shutdown.cancel();
            let _ = janitor.await;
            outcome
        }
    }
}

/// What the configuration says about the MCP surface itself, whatever the
/// transport.
#[derive(Debug, Clone)]
pub struct McpOptions {
    /// Also accept MCP revisions before 2026-07-28.
    pub legacy_protocol: bool,
    /// What every tool name starts with.
    pub tool_prefix: ToolPrefix,
}

impl McpOptions {
    pub fn of(config: &Config) -> Self {
        McpOptions {
            legacy_protocol: config.legacy_protocol,
            tool_prefix: config.tool_prefix.clone(),
        }
    }
}

/// The MCP server and the transport configuration for `settings`, ready
/// for [`http::serve`] or [`http::serve_on`].
pub fn http_app(
    settings: HttpSettings,
    options: &McpOptions,
    backend: &Backend,
) -> anyhow::Result<(SteamMcpServer, HttpConfig)> {
    // With a proxy that reports callers, limits and caps count per caller.
    let callers_are_told_apart = settings.client_ip_header.is_some();
    let http_config = settings.into_http_config(backend.user.known(), |public_url, policy| {
        tracing::info!(
            public = policy.is_public(),
            allowed_accounts = policy.allowed_accounts(),
            "sign-in through Steam is enabled"
        );
        backend.oauth_server(public_url, policy, callers_are_told_apart)
    })?;
    let identity = match &http_config.auth {
        AuthMode::None => unauthenticated_identity(&backend.user)?,
        // Never a fallback account: a request that reaches a tool without
        // an authenticated user fails.
        authenticating => authenticating.identity(None)?,
    };
    let server = mcp_server(backend, identity, options)
        .tool_timeout(tool_timeout_within(http_config.request_timeout));
    Ok((server, http_config))
}

/// How much sooner than the request around it a tool call gives up.
const TOOL_TIMEOUT_MARGIN: Duration = Duration::from_secs(5);

/// The time limit for a tool call inside a request that may take
/// `request_timeout`.
///
/// A tool that runs out of time answers with an error the model can read
/// and act on. The transport's own deadline answers with a bare JSON-RPC
/// error and cancels the work. So the tool has to give up first: five
/// seconds earlier, or a tenth of the request's time where that is less.
fn tool_timeout_within(request_timeout: Duration) -> Duration {
    request_timeout - TOOL_TIMEOUT_MARGIN.min(request_timeout / 10)
}

/// Who acts where nothing is authenticated: the configured account, or
/// nobody until its name has been resolved.
fn unauthenticated_identity(user: &ConfiguredUser) -> Result<Identity, ConfigError> {
    match user {
        ConfiguredUser::Known(user) => Ok(Identity::single_user(*user)),
        ConfiguredUser::Pending(pending) => Ok(Identity::single_user_once_known(pending.clone())),
        ConfiguredUser::Absent => Err(ConfigError::MissingSteamId),
    }
}

fn mcp_server(backend: &Backend, identity: Identity, options: &McpOptions) -> SteamMcpServer {
    if !options.tool_prefix.is_empty() {
        tracing::info!(
            prefix = %options.tool_prefix,
            "every tool name starts with the configured prefix"
        );
    }
    SteamMcpServer::new(Services {
        advisor: backend.advisor.clone(),
        identity,
        clock: backend.clock.clone(),
    })
    .accept_legacy_protocol(options.legacy_protocol)
    .with_tool_prefix(options.tool_prefix.clone())
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use steam_mcp_core::SteamId;

    use super::*;
    use crate::identity::PendingUser;

    /// Collects what was logged.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Captured {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().expect("lock").clone()).expect("utf-8")
        }
    }

    impl io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A destination that is gone, like a closed stderr pipe.
    struct Broken;

    impl io::Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    /// A destination that takes the process down with it.
    struct Fatal;

    impl io::Write for Fatal {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            panic!("the log destination failed")
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_mcp_library_is_one_step_quieter_and_never_logs_payloads_by_accident() {
        let enabled = |level: LogLevel, target: &str, event: Level| {
            log_filter(level).would_enable(target, &event)
        };
        // Our own messages follow the level as given.
        assert!(enabled(
            LogLevel::Info,
            "mcp_server_steam::http",
            Level::INFO
        ));
        assert!(!enabled(
            LogLevel::Info,
            "mcp_server_steam::http",
            Level::DEBUG
        ));
        assert!(enabled(
            LogLevel::Debug,
            "mcp_server_steam::http",
            Level::DEBUG
        ));

        // The library: warnings by default, so no three lines per request.
        assert!(enabled(LogLevel::Info, "rmcp::service", Level::WARN));
        assert!(!enabled(LogLevel::Info, "rmcp::service", Level::INFO));
        // At debug its info lines appear, but not the messages themselves.
        assert!(enabled(LogLevel::Debug, "rmcp::service", Level::INFO));
        assert!(!enabled(LogLevel::Debug, "rmcp::service", Level::DEBUG));
        assert!(!enabled(LogLevel::Debug, "rmcp", Level::TRACE));
        // Only trace, asked for explicitly, shows everything.
        assert!(enabled(LogLevel::Trace, "rmcp::service", Level::DEBUG));
        assert!(enabled(LogLevel::Trace, "rmcp::transport", Level::TRACE));
        // Quieter levels are not made louder.
        assert!(!enabled(LogLevel::Warn, "rmcp::service", Level::INFO));
        assert!(!enabled(LogLevel::Error, "rmcp::service", Level::WARN));
    }

    #[test]
    fn the_logger_applies_the_filter() {
        let captured = Captured::default();
        let writer = captured.clone();
        tracing::subscriber::with_default(
            subscriber(LogLevel::Debug, move || writer.clone()),
            || {
                tracing::debug!("ours at debug");
                tracing::debug!(target: "rmcp::service", "library payload at debug");
                tracing::info!(target: "rmcp::service", "library at info");
            },
        );
        let text = captured.text();
        assert!(text.contains("ours at debug"), "{text}");
        assert!(text.contains("library at info"), "{text}");
        assert!(!text.contains("library payload"), "{text}");
    }

    #[test]
    fn a_broken_log_destination_does_not_disturb_the_program() {
        tracing::subscriber::with_default(subscriber(LogLevel::Info, || Broken), || {
            tracing::info!("nobody will read this");
            tracing::error!("or this");
        });
    }

    #[test]
    fn shutdown_starts_before_anything_is_logged_about_it() {
        let token = CancellationToken::new();
        let trigger = token.clone();
        // Even a logger that panics cannot keep the signal from arriving.
        let outcome = std::panic::catch_unwind(move || {
            tracing::subscriber::with_default(subscriber(LogLevel::Info, || Fatal), || {
                begin_shutdown(&trigger, "received SIGTERM");
            });
        });
        assert!(outcome.is_err(), "the test logger panics when written to");
        assert!(token.is_cancelled());
    }

    #[test]
    fn a_tool_call_gives_up_before_the_request_around_it() {
        let seconds = |seconds| tool_timeout_within(Duration::from_secs(seconds));
        assert_eq!(seconds(120), Duration::from_secs(115), "the default");
        assert_eq!(seconds(3_600), Duration::from_secs(3_595));
        assert_eq!(seconds(50), Duration::from_secs(45));
        // Short limits keep most of their time.
        assert_eq!(seconds(10), Duration::from_secs(9));
        assert_eq!(seconds(1), Duration::from_millis(900));
        for request in [1, 2, 30, 120, 3_600] {
            let request = Duration::from_secs(request);
            let tool = tool_timeout_within(request);
            assert!(tool < request && !tool.is_zero(), "{request:?}");
        }
        assert_eq!(tool_timeout_within(Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn without_authentication_the_configured_account_acts_or_nobody() {
        let user = SteamId::new(76_561_197_960_287_930).expect("id");
        assert_eq!(
            unauthenticated_identity(&ConfiguredUser::Known(user)),
            Ok(Identity::single_user(user))
        );
        let pending = PendingUser::new();
        assert_eq!(
            unauthenticated_identity(&ConfiguredUser::Pending(pending.clone())),
            Ok(Identity::single_user_once_known(pending))
        );
        assert_eq!(
            unauthenticated_identity(&ConfiguredUser::Absent),
            Err(ConfigError::MissingSteamId)
        );
    }
}
