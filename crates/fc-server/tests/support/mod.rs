//! A server with a scripted model, for the LLM-backed route tests.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers; each test binary uses a part"
)]

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use fc_browser::BrowserBackend;
use fc_core::config::{ApiKeyConfig, Config};
use fc_core::{Clock, SystemClock};
use fc_llm::{
    ApprovalLedger, ChatRequest, ChatResponse, LlmClient, LlmError, LlmRuntime, ZdrApprovals,
};
use fc_net::{DnsLookup, RobotsCache, SystemLookup, TargetFetcher, WebhookClient};
use fc_scrape::Scraper;
use fc_search::SearchEngine;
use fc_server::{AppState, router};
use fc_store::Store;
use fc_testkit::as_client;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

/// How a test server is put together.
pub struct Setup {
    pub config: Config,
    pub store: Option<Store>,
    pub llm: Option<Arc<dyn LlmClient>>,
    pub browser: Option<Arc<dyn BrowserBackend>>,
    pub clock: Arc<dyn Clock>,
    pub dns: Arc<dyn DnsLookup>,
}

impl Setup {
    /// LLM features on, backed by `llm`.
    pub fn new(mut config: Config, llm: Arc<dyn LlmClient>) -> Self {
        config.llm.enabled = true;
        config.llm.model = "m".into();
        Self {
            config,
            store: None,
            llm: Some(llm),
            browser: None,
            clock: Arc::new(SystemClock),
            dns: Arc::new(SystemLookup),
        }
    }

    pub fn without_llm(config: Config) -> Self {
        Self {
            config,
            store: None,
            llm: None,
            browser: None,
            clock: Arc::new(SystemClock),
            dns: Arc::new(SystemLookup),
        }
    }

    pub fn store(mut self, store: Store) -> Self {
        self.store = Some(store);
        self
    }

    pub async fn start(mut self) -> App {
        // A test leaves nothing in the source tree.
        let blobs = tempfile::tempdir().unwrap();
        self.config.storage.blob_dir = blobs.path().display().to_string();
        let store = match self.store {
            Some(store) => store,
            None => Store::in_memory().await.unwrap(),
        };
        let fetcher = TargetFetcher::new(&self.config, self.dns).unwrap();
        let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
        let webhooks = WebhookClient::new(&self.config, Arc::new(SystemLookup)).unwrap();
        let config = Arc::new(self.config);
        let mut scraper = Scraper::new(config.clone(), fetcher, robots, None);
        if let Some(browser) = self.browser {
            scraper = scraper.with_browser(browser);
        }
        if let Some(llm) = self.llm {
            let approvals = ZdrApprovals::load(&config.llm, &ApprovalLedger::default()).approvals;
            scraper = scraper.with_llm(LlmRuntime::with_client(&config, approvals, llm));
        }
        // As the real engine does (`ferrocrawl::engine`).
        let search = SearchEngine::from_config(&config, &scraper.fetcher(), self.clock.clone());
        let state = AppState::new(config, scraper, store, self.clock).with_search(search.unwrap());
        let stop = state.shutdown.clone();
        let (jobs, token) = (state.jobs.clone(), stop.clone());
        let task = tokio::spawn(async move { jobs.run(webhooks, token).await });
        App {
            router: as_client(router(state.clone())),
            state,
            stop,
            task,
            _blobs: blobs,
        }
    }
}

pub struct App {
    _blobs: tempfile::TempDir,
    pub router: Router,
    pub state: AppState,
    pub stop: CancellationToken,
    pub task: tokio::task::JoinHandle<()>,
}

impl App {
    pub async fn send(
        &self,
        verb: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(verb).uri(path);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
        let response = self
            .router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    pub async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.send("POST", path, &[], Some(&body)).await
    }

    pub async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.send("GET", path, &[], None).await
    }

    /// Poll until the job leaves its running status.
    pub async fn wait(&self, path: &str) -> Value {
        for _ in 0..800 {
            let (status, body) = self.get(path).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if body["status"] != "scraping" && body["status"] != "processing" {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the job did not finish");
    }

    /// Submit a job and wait for it.
    pub async fn run(&self, path: &str, body: Value) -> Value {
        let (status, started) = self.post(path, body).await;
        assert_eq!(status, StatusCode::OK, "{started}");
        let id = started["id"].as_str().unwrap();
        self.wait(&format!("{path}/{id}")).await
    }

    pub async fn shut_down(self) {
        self.stop.cancel();
        self.task.await.unwrap();
    }

    /// Stop without any cleanup, as a crash would.
    pub async fn kill(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Counts model calls; each waits until `release` is set, then answers with `reply`.
#[derive(Debug)]
pub struct Gate {
    pub started: AtomicUsize,
    pub active: AtomicUsize,
    pub open: tokio::sync::watch::Sender<bool>,
    pub reply: String,
}

impl Gate {
    pub fn closed(reply: &str) -> Arc<Self> {
        Arc::new(Self {
            started: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            open: tokio::sync::watch::Sender::new(false),
            reply: reply.into(),
        })
    }

    pub fn active(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    /// Wait until a call is in flight.
    pub async fn entered(&self) {
        while self.active() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl LlmClient for Gate {
    async fn chat(&self, _: ChatRequest) -> Result<ChatResponse, LlmError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        self.active.fetch_add(1, Ordering::SeqCst);
        let _guard = InFlight(&self.active);
        let _ = self.open.subscribe().wait_for(|open| *open).await;
        Ok(ChatResponse {
            content: self.reply.clone(),
            ..ChatResponse::default()
        })
    }
    fn model(&self) -> &str {
        "gate"
    }
}

pub fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// Give each name its own API key `<name>-key`.
pub fn with_keys(config: &mut Config, names: &[&str]) {
    for name in names {
        config.server.api_keys.push(ApiKeyConfig {
            principal: (*name).into(),
            key_sha256: sha256_hex(&format!("{name}-key")),
        });
    }
}
