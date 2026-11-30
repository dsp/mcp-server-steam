//! Integration tests of the storage crate through its public API.
//!
//! The `*_contract` modules hold scenarios written against the port traits
//! and run each one against the SQLite store and against an in-memory
//! reference store, so the two cannot drift apart.

mod auth_contract;
mod cache_contract;
mod concurrency;
mod database;
mod memory_contract;
mod memory_differential;
mod reference_memory;
mod support;
