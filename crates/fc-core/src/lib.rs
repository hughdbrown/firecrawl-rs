//! Internal domain types, error taxonomy and configuration structs for ferrocrawl.
//!
//! This crate performs no I/O: no file, environment or network access. Configuration *loading*
//! lives in the `ferrocrawl` binary; this crate defines the structs and validates them.

pub mod artifacts;
pub mod callers;
pub mod clock;
pub mod config;
pub mod config_indexes;
pub mod dirs;
pub mod effects;
pub mod error;
pub mod hosts;
pub mod ids;
pub mod index;
pub mod job;
pub mod jobs;
pub mod sandbox;
pub mod scrape;
pub mod search;
pub mod tools;
pub mod web_search;

pub use artifacts::{ArtifactSink, InlineArtifacts};
pub use clock::{Clock, SystemClock};
pub use effects::EffectMarker;
pub use error::{ErrorCode, FcError, FcResult};
pub use ids::{JobId, PrincipalId};
pub use job::{ClaimedJob, Job, JobKind, JobState, JobStatus, Lease};
pub use web_search::WebSearch;
