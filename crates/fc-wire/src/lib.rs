//! Firecrawl v2/v1 wire DTOs and translation to ferrocrawl domain types.
//!
//! Requests are deserialized leniently (unknown fields ignored), then validated and translated
//! into `fc-core` types with precise error messages. Responses are built with exact upstream
//! field names (acronyms such as `sourceURL` are spelled explicitly, never derived).

pub mod document;
pub mod error;
pub mod feedback;
pub mod index;
pub mod interact;
pub mod jobs;
pub mod parse;
pub mod scrape;
pub mod tools;

pub use document::{document_to_wire, scrape_response};
pub use error::{error_body, success_data};
pub use feedback::{SearchFeedback, parse_search_feedback};
pub use interact::{
    InteractRequest, InteractWork, SessionRequest, parse_execute_request, parse_interact_request,
    parse_session_request,
};
pub use jobs::{
    parse_batch_scrape_request, parse_crawl_preview_request, parse_crawl_request,
    parse_extract_request, parse_map_request, parse_search_request,
};
pub use parse::parse_parse_options;
pub use scrape::{WireScrapeOptions, WireScrapeRequest, parse_scrape_request};
pub use tools::{ToolRequest, parse_tool_request, take_domain_tools};
