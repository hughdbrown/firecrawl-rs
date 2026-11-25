//! A real local HTTP server for tests (`PROMPT.md` §7): binds `127.0.0.1:0`, serves an axum
//! router, and counts hits per path. Tests exercise the real HTTP stack against it.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::http::header::{CONTENT_TYPE, HOST};
use axum::middleware::{self, Next};
use axum::response::Response;
use fc_core::config::Config;
use tokio::task::JoinHandle;
use url::Url;

/// A running fixture server. Dropping it stops the server.
#[derive(Debug)]
pub struct FixtureServer {
    addr: SocketAddr,
    hits: Arc<Mutex<HashMap<String, usize>>>,
    handle: JoinHandle<()>,
}

impl FixtureServer {
    /// Serve `router` on an ephemeral loopback port.
    ///
    /// # Panics
    /// If the port cannot be bound (a test-environment failure).
    pub async fn start(router: Router) -> Self {
        let hits: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
        let counter = hits.clone();
        let router = router.layer(middleware::from_fn(move |req: Request, next: Next| {
            let counter = counter.clone();
            async move {
                if let Ok(mut map) = counter.lock() {
                    *map.entry(req.uri().path().to_string()).or_default() += 1;
                }
                let response: Response = next.run(req).await;
                response
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|e| panic!("fixture server bind failed: {e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("fixture server has no address: {e}"));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self { addr, hits, handle }
    }

    /// The bound address.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The bound port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// `http://127.0.0.1:<port><path>`.
    ///
    /// # Panics
    /// If `path` does not form a valid URL.
    #[must_use]
    pub fn url(&self, path: &str) -> Url {
        Url::parse(&format!("http://{}{path}", self.addr))
            .unwrap_or_else(|e| panic!("bad fixture path {path}: {e}"))
    }

    /// The same path on a virtual host name (resolve it to 127.0.0.1 with a static resolver).
    ///
    /// # Panics
    /// If the URL is invalid.
    #[must_use]
    pub fn url_on(&self, host: &str, path: &str) -> Url {
        Url::parse(&format!("http://{host}:{}{path}", self.addr.port()))
            .unwrap_or_else(|e| panic!("bad fixture url {host}{path}: {e}"))
    }

    /// Number of requests seen for `path`.
    #[must_use]
    pub fn hits(&self, path: &str) -> usize {
        self.hits
            .lock()
            .map(|m| m.get(path).copied().unwrap_or(0))
            .unwrap_or(0)
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// A configuration for tests: the defaults, plus `127.0.0.1/32` on the target allowlist and the
/// fixture ports added to `fetch.allowed_ports`. The shipped default config is never changed.
#[must_use]
pub fn test_config(fixture_ports: &[u16]) -> Config {
    let mut config = Config::default();
    // Tests never search the live web; those that need search point it at a local mock.
    config.search.provider = "none".into();
    config.search.fallback = "none".into();
    // Nor the public index and tool APIs: every source is off until a test points it at a mock.
    let blank = |table: toml::Table| -> toml::Table {
        let off = |(key, _)| (key, toml::Value::String(String::new()));
        table.into_iter().map(off).collect()
    };
    let off = "turning the index and tool sources off";
    config.indexes.base_urls = toml::Table::try_from(&config.indexes.base_urls)
        .map(blank)
        .unwrap_or_else(|e| panic!("{off}: {e}"))
        .try_into()
        .unwrap_or_else(|e| panic!("{off}: {e}"));
    config.tools.base_urls = toml::Table::try_from(&config.tools.base_urls)
        .map(blank)
        .unwrap_or_else(|e| panic!("{off}: {e}"))
        .try_into()
        .unwrap_or_else(|e| panic!("{off}: {e}"));
    config
        .security
        .target_allowlist_cidrs
        .push("127.0.0.1/32".into());
    for port in fixture_ports {
        if !config.fetch.allowed_ports.contains(port) {
            config.fetch.allowed_ports.push(*port);
        }
    }
    config
}

/// `router` as a program on this machine calls it: a request gets the headers that every HTTP
/// client sends (`Host`, and a content type with a body), unless the test set them.
pub fn as_client(router: Router) -> Router {
    router.layer(middleware::from_fn(async |mut req: Request, next: Next| {
        let body = !axum::body::HttpBody::is_end_stream(req.body());
        let headers = req.headers_mut();
        let mut add = |name, value| {
            headers
                .entry(name)
                .or_insert(HeaderValue::from_static(value));
        };
        add(HOST, "localhost");
        if body {
            add(CONTENT_TYPE, "application/json");
        }
        next.run(req).await
    }))
}

/// Write [`test_config`] as TOML into `dir/ferrocrawl.toml` (for CLI tests) and return its path.
///
/// # Panics
/// If serialization or the write fails.
#[must_use]
pub fn write_test_config(dir: &Path, fixture_ports: &[u16]) -> PathBuf {
    let path = dir.join("ferrocrawl.toml");
    let mut config = test_config(fixture_ports);
    // A test leaves nothing in the source tree.
    config.storage.database_url = format!("sqlite://{}/ferrocrawl.db", dir.display());
    config.storage.blob_dir = dir.join("blobs").display().to_string();
    config.browser.profiles_dir = dir.join("profiles").display().to_string();
    let text = toml::to_string(&config).unwrap_or_else(|e| panic!("serializing test config: {e}"));
    std::fs::write(&path, text).unwrap_or_else(|e| panic!("writing {}: {e}", path.display()));
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;

    #[tokio::test]
    async fn serves_and_counts_hits() {
        let server =
            FixtureServer::start(Router::new().route("/a", get(|| async { "hello" }))).await;
        let url = server.url("/a");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        // A raw HTTP/1.1 request avoids depending on an HTTP client in the testkit itself.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(server.addr()).await.unwrap();
        stream
            .write_all(b"GET /a HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut buf = String::new();
        stream.read_to_string(&mut buf).await.unwrap();
        assert!(buf.ends_with("hello"));
        assert_eq!(server.hits("/a"), 1);
    }

    #[test]
    fn test_config_allowlists_loopback_and_ports_without_changing_defaults() {
        let cfg = test_config(&[41234]);
        assert!(
            cfg.security
                .target_allowlist_cidrs
                .contains(&"127.0.0.1/32".to_string())
        );
        assert!(cfg.fetch.allowed_ports.contains(&41234));
        assert!(Config::default().security.target_allowlist_cidrs.is_empty());
        assert!(!Config::default().fetch.allowed_ports.contains(&41234));
        let dir = tempfile::tempdir().unwrap();
        let path = write_test_config(dir.path(), &[41234]);
        let parsed: Config = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(
            parsed
                .storage
                .database_url
                .contains(&dir.path().display().to_string())
        );
        let (storage, browser) = (cfg.storage.clone(), cfg.browser.clone());
        let same = Config {
            storage,
            browser,
            ..parsed
        };
        assert_eq!(same, cfg, "only where data goes differs");
    }
}
