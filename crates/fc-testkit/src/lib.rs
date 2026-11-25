//! Test fixtures for ferrocrawl: contract validation, fixture web servers, mocks.
//!
//! This crate is only ever a dev-dependency. Its assertion helpers fail tests by panicking.
#![expect(
    clippy::panic,
    reason = "test-support crate: assertion helpers fail tests by panicking"
)]

pub mod contract;
pub mod server;

pub use contract::{Contract, assert_conforms, assert_conforms_local};
pub use server::{FixtureServer, as_client, test_config, write_test_config};
