//! Egress policy, threat protection, robots policy and security profiles.
//!
//! Everything here is pure decision logic: callers (`fc-net`, `fc-egress`, the browser) feed in
//! URLs, resolved IP addresses, headers and robots.txt bytes and act on the verdicts. The rules
//! follow `PROMPT.md` §1.6 and the OWASP SSRF Prevention Cheat Sheet.

pub mod egress;
pub mod own;
pub mod profile;
pub mod robots;
pub mod threat;

pub use egress::{EGRESS_REFUSAL_HEADER, EgressPolicy, PolicyViolation, same_origin};
pub use profile::check_scrape_profile;
pub use robots::{RobotsRules, RobotsVerdict};
pub use threat::{ThreatPolicy, ThreatVerdict};
