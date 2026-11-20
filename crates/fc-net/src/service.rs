//! `ServiceClient`: HTTP to operator-configured services (SearXNG, LLM endpoints, index APIs,
//! filter-list mirrors). These may live on private networks, so the target egress policy does not
//! apply — instead, base URLs come only from configuration and callers can never override them.

use std::time::Duration;

use fc_core::{FcError, FcResult};
use url::Url;

/// Client for one operator-configured service base URL.
#[derive(Debug, Clone)]
pub struct ServiceClient {
    base: Url,
    client: reqwest::Client,
}

impl ServiceClient {
    /// Build for `base_url` (from configuration only).
    ///
    /// # Errors
    /// Invalid base URL or client construction failure.
    pub fn new(base_url: &str, user_agent: &str, timeout: Duration) -> FcResult<Self> {
        let mut base = Url::parse(base_url)
            .map_err(|e| FcError::internal(format!("invalid service URL `{base_url}`: {e}")))?;
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::limited(5))
            .connect_timeout(Duration::from_secs(10))
            .timeout(timeout)
            .user_agent(user_agent.to_string())
            .build()
            .map_err(|e| FcError::internal(format!("service client: {e}")))?;
        Ok(Self { base, client })
    }

    /// Resolve `path` (relative, never absolute) against the configured base URL.
    ///
    /// # Errors
    /// If `path` is absolute or escapes the base origin.
    pub fn endpoint(&self, path: &str) -> FcResult<Url> {
        let url = self
            .base
            .join(path.trim_start_matches('/'))
            .map_err(|e| FcError::internal(format!("bad service path `{path}`: {e}")))?;
        if url.origin() != self.base.origin() {
            return Err(FcError::internal(format!(
                "service path `{path}` leaves the configured origin"
            )));
        }
        Ok(url)
    }

    /// The underlying HTTP client.
    #[must_use]
    pub fn http(&self) -> &reqwest::Client {
        &self.client
    }

    /// The configured base URL.
    #[must_use]
    pub fn base(&self) -> &Url {
        &self.base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_stay_on_the_configured_origin() {
        let svc = ServiceClient::new("http://localhost:8080/searx", "ua", Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            svc.endpoint("search").unwrap().as_str(),
            "http://localhost:8080/searx/search"
        );
        assert_eq!(
            svc.endpoint("/search").unwrap().as_str(),
            "http://localhost:8080/searx/search"
        );
        assert!(svc.endpoint("http://169.254.169.254/").is_err());
        // Protocol-relative input is treated as a path under the base, never a new host.
        assert_eq!(
            svc.endpoint("//evil.example/x").unwrap().host_str(),
            Some("localhost")
        );
    }
}
