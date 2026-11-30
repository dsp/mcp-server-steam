//! Domain model, ports and advisor logic for `mcp-server-steam`.
//!
//! This crate has no I/O. Everything that touches the network or disk is
//! behind a trait in [`ports`], so the logic here can be tested with fakes
//! and reused by both the stdio and the HTTP server.
//!
//! Layout:
//! - [`ids`], [`model`], [`memory`]: plain data.
//! - [`ports`]: traits implemented by `steam-mcp-client` and `steam-mcp-storage`.
//! - [`output`]: the shapes returned to MCP clients as structured content.
//! - logic modules ([`library`], [`traits`], [`taste`], [`constraints`],
//!   [`quality`], [`sales`], [`recommend`], [`advice`], [`deals`]): pure
//!   functions over plain data, with "now" as a parameter.
//! - [`advisor`]: the application service trait the MCP layer talks to.
//! - [`service`]: [`SteamAdvisor`], the implementation that composes
//!   ports and logic.

pub mod advice;
pub mod advisor;
pub mod constraints;
pub mod deals;
pub mod error;
pub mod ids;
pub mod library;
pub mod memory;
pub mod model;
pub mod output;
pub mod ports;
pub mod quality;
pub mod recommend;
pub mod sales;
pub mod service;
pub mod taste;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod text;
pub mod traits;

pub use error::{Error, Result};
pub use ids::{AppId, SteamId};
pub use service::{AdvisorConfig, SteamAdvisor};
