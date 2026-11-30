//! The `oauth` authentication mode, end to end.
//!
//! Every test starts the server through the real composition root
//! (`bootstrap::build_services_with` and `app::http_app`) on a loopback
//! socket, with SQLite in a temporary directory, a stand-in for Steam, and
//! a clock the test moves. A "browser" with a cookie jar walks the sign-in
//! pages; a separate client registers, redeems codes and calls `/mcp`.
//!
//! - `flow`: discovery and the happy paths, in public and private mode,
//!   with registered clients and with client metadata documents.
//! - `authorize`: everything `/authorize` refuses, and how.
//! - `signin`: the return from Steam, the consent page and the decision.
//! - `tokens`: `/token`, `/revoke` and the bearer check on `/mcp`.
//! - `limits`: rate limits, caps and sizes.

#[path = "../common/mod.rs"]
mod common;
mod support;

mod authorize;
mod flow;
mod limits;
mod signin;
mod tokens;
