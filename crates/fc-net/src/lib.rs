//! Outbound HTTP for ferrocrawl, split into three clients with separate policies
//! (`PROMPT.md` §1.6):
//!
//! - [`TargetFetcher`]: user-controlled URLs. Connection-bound egress validation (every address a
//!   connection uses is validated by [`GuardedResolver`]; IP literals are validated per hop),
//!   manual redirects with per-hop checks and credential stripping, byte caps, split timeouts,
//!   proxy tiers and block-signal escalation.
//! - [`ServiceClient`]: operator-configured endpoints only (SearXNG, LLM, index APIs).
//! - [`WebhookClient`]: user-controlled webhook destinations, public only, no redirects, signed.

pub mod block;
pub mod fetch;
pub mod limiter;
pub mod polite;
pub mod resolver;
pub mod robots;
pub mod service;
pub mod webhook;

/// This machine's own networks, for crates that start a gateway.
pub use fc_policy::own;

pub use block::block_signal;
pub use fc_policy::RobotsVerdict;
pub use fetch::{FetchRequest, FetchedResponse, TargetFetcher};
pub use http::Method;
pub use limiter::HostLimiter;
pub use polite::{PoliteClient, PoliteSettings, UpstreamBody, UpstreamError, UpstreamRequest};
pub use resolver::{DnsLookup, GuardedResolver, StaticLookup, SystemLookup};
pub use robots::RobotsCache;
pub use service::ServiceClient;
pub use webhook::{WebhookClient, sign_payload};
