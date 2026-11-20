//! Block-signal classification: does a response look like an anti-bot challenge or block page?
//! Used by `proxy: auto` to escalate to the enhanced proxy tier.

use http::StatusCode;

/// Markers of challenge or block pages, matched case-insensitively in the first 16 KiB.
const MARKERS: &[(&str, &str)] = &[
    ("cf-chl-", "cloudflare-challenge"),
    ("challenge-platform", "cloudflare-challenge"),
    ("just a moment...", "interstitial"),
    ("attention required! | cloudflare", "cloudflare-block"),
    ("px-captcha", "perimeterx"),
    ("captcha-delivery.com", "datadome"),
    ("_incapsula_resource", "incapsula"),
    ("access denied</title>", "access-denied"),
    ("g-recaptcha", "captcha"),
    ("h-captcha", "captcha"),
    ("are you a robot", "captcha"),
    ("unusual traffic from your computer", "captcha"),
];

/// Classify a response. Returns a short reason when it looks blocked.
#[must_use]
pub fn block_signal(status: StatusCode, server: Option<&str>, body: &[u8]) -> Option<&'static str> {
    let head = &body[..body.len().min(16 * 1024)];
    let text = String::from_utf8_lossy(head).to_ascii_lowercase();
    let marker = MARKERS
        .iter()
        .find(|(m, _)| text.contains(m))
        .map(|(_, why)| *why);
    match status.as_u16() {
        429 => Some(marker.unwrap_or("rate-limited")),
        403 | 503 => marker.or_else(|| {
            server
                .filter(|s| {
                    let s = s.to_ascii_lowercase();
                    s.contains("cloudflare") || s.contains("akamai") || s.contains("ddos-guard")
                })
                .map(|_| "edge-block")
        }),
        // A 200 challenge page (JS interstitial) only counts with a strong marker.
        200..=299 => marker.filter(|m| *m != "access-denied"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_challenges_and_blocks() {
        assert_eq!(
            block_signal(StatusCode::TOO_MANY_REQUESTS, None, b""),
            Some("rate-limited")
        );
        assert_eq!(
            block_signal(
                StatusCode::FORBIDDEN,
                Some("cloudflare"),
                b"<title>Just a moment...</title>"
            ),
            Some("interstitial")
        );
        assert_eq!(
            block_signal(StatusCode::FORBIDDEN, Some("cloudflare"), b"nope"),
            Some("edge-block")
        );
        assert_eq!(
            block_signal(StatusCode::OK, None, b"<div class=\"g-recaptcha\">"),
            Some("captcha")
        );
    }

    #[test]
    fn ordinary_responses_are_not_blocks() {
        assert_eq!(block_signal(StatusCode::OK, None, b"<h1>Hello</h1>"), None);
        assert_eq!(block_signal(StatusCode::NOT_FOUND, None, b"captcha"), None);
        assert_eq!(
            block_signal(StatusCode::FORBIDDEN, Some("nginx"), b"forbidden"),
            None
        );
    }
}
