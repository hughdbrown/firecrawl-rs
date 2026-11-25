//! MCP server mirroring the official Firecrawl MCP tools (`PROMPT.md` §2.13).
//!
//! Tool names and schemas come from the pinned `firecrawl-mcp` package. Each call becomes pinned
//! REST operations sent through an [`api::ApiBackend`], which the binary implements over HTTP and
//! over its in-process router, so this crate knows neither. Transports: [`stdio`] and
//! [`http`] (streamable HTTP).
//!
//! The protocol layer is written out rather than taken from an SDK because the requirements are
//! about the edges: stdout that carries only protocol lines whatever arrives on stdin, bounded
//! messages, calls that can be cancelled, and Origin/Host/key checks in front of every request.

pub mod api;
pub mod http;
pub mod rpc;
pub mod server;
pub mod stdio;
pub mod tools;

pub use server::{McpServer, McpSettings, PROTOCOL_VERSIONS, Session};
pub use tools::ToolSettings;

/// The upload MIME type for a file extension.
#[must_use]
pub fn content_type(extension: &str) -> &'static str {
    match extension {
        "html" | "htm" => "text/html",
        "xhtml" => "application/xhtml+xml",
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "doc" => "application/msword",
        "odt" => "application/vnd.oasis.opendocument.text",
        "rtf" => "application/rtf",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "xls" => "application/vnd.ms-excel",
        _ => "application/octet-stream",
    }
}

/// Read a local document for upload: a regular file of at most 50 MB.
///
/// # Errors
/// A message for the user when the path can't be used.
pub async fn read_document(path: &std::path::Path) -> Result<Vec<u8>, String> {
    tools::read_document(path).await
}
