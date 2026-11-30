//! Integration tests against a local mock server.
//!
//! Steam is not reachable from CI, and most Web API shapes were never
//! observed live, so these tests pin the crate's behaviour against the
//! fixtures in `tests/fixtures` (see the README there for which of them are
//! real captures and which are hand-built).

#![allow(clippy::unwrap_used)]

mod builder;
mod cached;
mod itad;
mod openid;
mod store;
mod support;
mod web_api;
