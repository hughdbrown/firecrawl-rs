//! The whole service, assembled once for `serve`, `mcp` and the in-process CLI.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use fc_adblock::AdBlocker;
use fc_browser::{AutoBackend, BrowserBackend as _};
use fc_core::config::Config;
use fc_interact::sandbox::ContainerSandbox;
use fc_interact::{InteractParts, InteractService};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher, WebhookClient};
use fc_scrape::Scraper;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::{config, interact};

/// The service without any listener.
pub struct Engine {
    pub config: Arc<Config>,
    pub state: fc_server::AppState,
    browser: Arc<AutoBackend>,
    interact: InteractService,
}

impl Engine {
    /// Open the database and wire up every component.
    ///
    /// Anything a new feature needs is constructed here, so that it works in `serve`, `mcp` and
    /// the CLI alike. `serves_urls`: a listener answers the URLs of browser sessions.
    pub async fn build(config: Config, serves_urls: bool) -> Result<Self> {
        let fetcher =
            TargetFetcher::new(&config, Arc::new(SystemLookup)).map_err(anyhow::Error::from)?;
        let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(24 * 3600));
        let adblock = load_adblock(&config);
        let store = open_store(&config).await?;
        let config = Arc::new(config);
        let browser = Arc::new(AutoBackend::new(config.clone(), adblock.clone()));
        let llm = fc_server::load_llm(&config, &store).await?;
        let interact = InteractService::new(InteractParts {
            config: config.clone(),
            store: store.clone(),
            clock: Arc::new(fc_core::SystemClock),
            browser: browser.clone(),
            sandbox: Arc::new(ContainerSandbox::new(&config)),
            egress: Arc::new(interact::Egress::new(&config).map_err(anyhow::Error::from)?),
            llm: llm.clone(),
            replay_secret: interact::replay_secret(&config, data_dir(&config)),
            serves_urls,
        })
        .map_err(anyhow::Error::from)?;
        let mut scraper = crate::media_docs::wire(
            Scraper::new(config.clone(), fetcher, robots, adblock)
                .with_browser(interact.backend())
                .with_retention(interact.retention()),
            &config,
        )?;
        if let Some(llm) = llm {
            scraper = scraper.with_llm(llm);
        }
        let state = fc_server::AppState::new(
            config.clone(),
            scraper,
            store,
            Arc::new(fc_core::SystemClock),
        );
        let search = fc_search::SearchEngine::from_config(
            &config,
            &state.scraper.fetcher(),
            Arc::new(fc_core::SystemClock),
        )
        .map_err(anyhow::Error::from)?;
        let state = state.with_search(search).with_interact(interact.clone());
        Ok(Self {
            config,
            state,
            browser,
            interact,
        })
    }

    /// Cancelled when the service should stop.
    pub fn shutdown(&self) -> CancellationToken {
        self.state.shutdown.clone()
    }

    /// Keep browser sessions and their retention in order until [`Engine::shutdown`] is
    /// cancelled, then end them. Await this before [`Engine::stop_browser`].
    pub fn spawn_interact(&self) -> JoinHandle<()> {
        let (interact, shutdown) = (self.interact.clone(), self.shutdown());
        tokio::spawn(async move { interact.run_until(shutdown).await })
    }

    /// Delete expired data now and then every hour.
    pub fn spawn_sweeper(&self) -> JoinHandle<()> {
        let sweeper = self.shutdown();
        let artifacts = self.state.artifacts.clone();
        let store = self.state.store.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3600));
            loop {
                tokio::select! {
                    () = sweeper.cancelled() => break,
                    _ = tick.tick() => {
                        if let Err(e) = store.purge_expired(fc_core::Clock::now_utc(&fc_core::SystemClock)).await {
                            tracing::warn!(error = %e, "retention sweep failed");
                        }
                        if store.purge_expired_urls(fc_core::Clock::now_utc(&fc_core::SystemClock)).await.is_err() {
                            tracing::warn!("URL history retention sweep failed");
                        }
                        if store.purge_expired_cache(fc_core::Clock::now_utc(&fc_core::SystemClock)).await.is_err() {
                            tracing::warn!("source cache retention sweep failed");
                        }
                        if store.purge_expired_search(fc_core::Clock::now_utc(&fc_core::SystemClock)).await.is_err() {
                            tracing::warn!("search retention sweep failed");
                        }
                        if store.purge_expired_tool_requests(fc_core::Clock::now_utc(&fc_core::SystemClock)).await.is_err() {
                            tracing::warn!("request ID retention sweep failed");
                        }
                        if store.purge_expired_jobs(fc_core::Clock::now_utc(&fc_core::SystemClock)).await.is_err() {
                            tracing::warn!("job retention sweep failed");
                        }
                        artifacts.purge_expired().await;
                    }
                }
            }
        })
    }

    /// Run crawl and batch jobs and deliver webhooks until [`Engine::shutdown`] is cancelled.
    ///
    /// Any other work a running service does in the background starts here too.
    pub fn spawn_jobs(&self) -> Result<JoinHandle<()>> {
        let webhooks = WebhookClient::new(&self.config, Arc::new(SystemLookup))
            .map_err(anyhow::Error::from)?;
        let (jobs, shutdown) = (self.state.jobs.clone(), self.shutdown());
        Ok(tokio::spawn(async move {
            jobs.run(webhooks, shutdown).await;
        }))
    }

    /// Stop the browser. Call after the jobs have stopped.
    pub async fn stop_browser(&self) {
        self.browser.shutdown().await;
    }
}

/// Open the database, waiting out another process that is creating it at the same moment.
async fn open_store(config: &Config) -> Result<fc_store::Store> {
    let url = &config.storage.database_url;
    private_parent(url);
    let mut attempt = 0;
    loop {
        match fc_store::Store::open(url).await {
            Ok(store) => return Ok(store),
            Err(e) if attempt < 5 && e.to_string().contains("locked") => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(100 * attempt)).await;
            }
            Err(e) => return Err(e).with_context(|| format!("opening database {url}")),
        }
    }
}

/// Create the per-user data directory readable by its owner only: it holds scraped content.
fn private_parent(database_url: &str) {
    let env: Vec<(String, String)> = std::env::vars().collect();
    let Some(dir) = config::user_data_dir(&env) else {
        return;
    };
    let encoded = dir.display().to_string();
    if !database_url.contains(&encoded) || dir.exists() {
        return;
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    if let Err(e) = builder.create(&dir) {
        tracing::warn!("creating {}: {e}", dir.display());
    }
}

/// Where this configuration keeps its data.
fn data_dir(config: &Config) -> &Path {
    Path::new(&config.storage.blob_dir)
        .parent()
        .unwrap_or(Path::new("."))
}

pub fn adblock_dir(config: &Config) -> PathBuf {
    data_dir(config).join("adblock")
}

/// The filter lists downloaded by `adblock-update`, from this configuration's data directory or
/// the per-user one.
fn load_adblock(config: &Config) -> Option<Arc<AdBlocker>> {
    let env: Vec<(String, String)> = std::env::vars().collect();
    let shared = config::user_data_dir(&env).map(|dir| dir.join("adblock"));
    for dir in std::iter::once(adblock_dir(config)).chain(shared) {
        let lists: Vec<String> = config
            .adblock
            .lists
            .iter()
            .filter_map(|name| {
                std::fs::read_to_string(dir.join(format!("{}.txt", list_file(name)))).ok()
            })
            .collect();
        if !lists.is_empty() {
            return Some(Arc::new(AdBlocker::from_lists(&lists)));
        }
    }
    tracing::debug!("no cached filter lists; run `ferrocrawl adblock-update`");
    None
}

/// The file name for a filter list.
pub fn list_file(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}
