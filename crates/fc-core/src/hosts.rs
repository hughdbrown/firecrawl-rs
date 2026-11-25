//! Host allowlists.

/// Whether `host` is one of `allowed` or a subdomain of one. Case and a trailing dot don't
/// matter; an IP address only matches itself.
#[must_use]
pub fn host_allowed(allowed: &[String], host: &str) -> bool {
    let normalize = |s: &str| s.trim_end_matches('.').to_ascii_lowercase();
    let host = normalize(host);
    allowed.iter().map(|a| normalize(a)).any(|entry| {
        !entry.is_empty()
            && (host == entry
                || (entry.parse::<std::net::IpAddr>().is_err()
                    && host
                        .strip_suffix(&entry)
                        .is_some_and(|prefix| prefix.ends_with('.') && prefix.len() > 1)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_names_and_subdomains_match_and_lookalikes_do_not() {
        let allowed = ["Example.com".to_string(), "10.0.0.1".into(), String::new()];
        for host in [
            "example.com",
            "WWW.example.com",
            "a.b.example.com.",
            "10.0.0.1",
        ] {
            assert!(host_allowed(&allowed, host), "{host}");
        }
        for host in [
            "notexample.com",
            "example.com.evil.test",
            ".example.com",
            "110.0.0.1",
            "a.10.0.0.1",
            "",
            "com",
        ] {
            assert!(!host_allowed(&allowed, host), "{host}");
        }
        assert!(!host_allowed(&[], "example.com"));
    }
}
