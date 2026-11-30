//! The MCP protocol layer of `mcp-server-steam`.
//!
//! This crate turns the domain service
//! ([`Advisor`](steam_mcp_core::advisor::Advisor)) into an MCP server for
//! protocol revision 2026-07-28 and serves it over stdio or stateless HTTP.
//! It contains no Steam logic: every tool, resource and prompt is a thin
//! adapter, which is why the whole surface can be tested against a stub.
//!
//! Layout:
//! - [`server`]: [`SteamMcpServer`], the `ServerHandler` implementation.
//! - `tools`, `resources`, `prompts`: the surface, as adapters.
//! - [`params`], [`render`], [`errors`]: tool inputs, the text rendering of
//!   outputs, and error results a model can act on.
//! - [`identity`]: which Steam user a request acts as.
//! - [`tool_prefix`]: an optional prefix in front of every tool name.
//! - [`capabilities`]: what the client of a request declared.
//! - `skills`, `tasks`, `ui`: the three optional extensions (Skills, Tasks,
//!   MCP Apps). Each improves on the core surface for clients that support
//!   it and changes nothing for clients that do not.
//! - [`http`] and [`stdio`]: the transports.
//! - [`config`], [`bootstrap`], [`app`]: the binary's configuration,
//!   composition root and main loop.
//! - [`maintenance`]: the periodic removal of expired rows.
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use mcp_server_steam::{Identity, Services, SteamMcpServer, serve_stdio};
//! # async fn example(
//! #     advisor: Arc<dyn steam_mcp_core::advisor::Advisor>,
//! #     user: steam_mcp_core::SteamId,
//! # ) -> anyhow::Result<()> {
//! let server = SteamMcpServer::new(Services {
//!     advisor,
//!     identity: Identity::single_user(user),
//!     clock: Arc::new(steam_mcp_core::ports::SystemClock),
//! });
//! serve_stdio(server, tokio_util::sync::CancellationToken::new()).await
//! # }
//! ```

pub mod app;
pub mod bootstrap;
pub mod capabilities;
pub mod config;
pub mod errors;
pub mod http;
pub mod identity;
#[cfg(feature = "interop")]
pub mod interop;
mod limits;
pub mod maintenance;
pub mod params;
mod progress;
mod prompts;
pub mod render;
mod resources;
mod schema;
pub mod secret;
pub mod server;
mod skills;
pub mod stdio;
mod tasks;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod tool_prefix;
mod tools;
mod ui;

pub use app::run;
pub use config::{Cli, Config};
pub use identity::{AuthedUser, Identity, NoUser, PendingUser};
pub use limits::Limits;
pub use secret::Secret;
pub use server::{Services, SteamMcpServer};
pub use stdio::serve_stdio;
pub use tasks::TaskLimits;
pub use tool_prefix::ToolPrefix;
pub use tools::AnalysisBudget;
