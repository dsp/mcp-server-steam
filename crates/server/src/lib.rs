//! The MCP protocol layer of `mcp-server-steam`.
//!
//! This crate turns the domain service
//! ([`Advisor`](steam_mcp_core::advisor::Advisor)) into an MCP server for
//! protocol revision 2026-07-28. It contains no Steam logic: every tool,
//! resource and prompt is a thin adapter, which is why the whole surface
//! can be tested against a stub.
//!
//! Layout:
//! - [`server`]: [`SteamMcpServer`], the `ServerHandler` implementation.
//! - `tools`, `resources`, `prompts`: the surface, as adapters.
//! - [`params`], [`render`], [`errors`]: tool inputs, the text rendering of
//!   outputs, and error results a model can act on.
//! - [`identity`]: which Steam user a request acts as.
//! - [`capabilities`]: what the client of a request declared.

pub mod capabilities;
pub mod errors;
pub mod identity;
pub mod params;
mod progress;
mod prompts;
pub mod render;
mod resources;
pub mod secret;
pub mod server;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod tools;

pub use identity::{AuthedUser, Identity, NoUser};
pub use secret::Secret;
pub use server::{Services, SteamMcpServer};
