//! `ServiceClient`: HTTP to operator-configured services (SearXNG, LLM endpoints, index APIs,
//! filter-list mirrors). These may live on private networks, so the target egress policy does not
//! apply — instead, base URLs come only from configuration and callers can never override them.

use std::time::Duration;

use fc_core::{FcError, FcResult};
use url::Url;

const MAX_REDIRECTS: usize = 5;

/// Whether a redirect stays on the same service: same origin, or an `http` → `https` upgrade of
/// the same host on default ports.
fn same_service(from: &Url, to: &Url) -> bool {
    from.origin() == to.origin()
        || (from.host_str() == to.host_str()
            && (from.scheme(), from.port()) == ("http", None)
            && (to.scheme(), to.port()) == ("https", None))
}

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
            // A redirect may carry the request body (307/308), and the operator approved this
            // service only: never follow one to another host or port.
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let followable = attempt.previous().len() <= MAX_REDIRECTS
                    && attempt
                        .previous()
                        .last()
                        .is_some_and(|from| same_service(from, attempt.url()));
                if followable {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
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
    fn redirects_stay_on_the_service() {
        let same =
            |a: &str, b: &str| same_service(&Url::parse(a).unwrap(), &Url::parse(b).unwrap());
        assert!(same("http://llm:11434/v1/", "http://llm:11434/v2/"));
        assert!(same("http://llm.example/v1", "https://llm.example/v1"));
        assert!(!same("https://llm.example/v1", "http://llm.example/v1"));
        assert!(!same("http://llm:11434/v1", "http://llm:8080/v1"));
        assert!(!same("https://llm.example/v1", "https://evil.example/v1"));
    }

    #[tokio::test]
    async fn a_request_body_is_never_resent_to_another_origin() {
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let elsewhere = target.local_addr().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer).await;
            let reply = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{elsewhere}/\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        let svc =
            ServiceClient::new(&format!("http://{addr}/"), "ua", Duration::from_secs(5)).unwrap();
        let response = svc
            .http()
            .post(svc.endpoint("chat").unwrap())
            .body("page content")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 307);
        let visited = tokio::time::timeout(Duration::from_millis(200), target.accept()).await;
        assert!(visited.is_err(), "the redirect target was contacted");
    }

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
