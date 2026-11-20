//! Firecrawl v2/v1 wire DTOs and translation to ferrocrawl domain types.
//!
//! Requests are deserialized leniently (unknown fields ignored), then validated and translated
//! into `fc-core` types with precise error messages. Responses are built with exact upstream
//! field names (acronyms such as `sourceURL` are spelled explicitly, never derived).

pub mod document;
pub mod error;
pub mod scrape;

pub use document::{document_to_wire, scrape_response};
pub use error::error_body;
pub use scrape::{WireScrapeOptions, WireScrapeRequest, parse_scrape_request};
