//! Shared harness: a virtual-hosted fixture site on one `FixtureServer`, and a simple local
//! crawl loop over the in-memory frontier (the stand-in for the durable job runner).

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::Response;
use fc_core::config::Config;
use fc_core::jobs::{CrawlRequest, SitemapMode};
use fc_core::scrape::ScrapeOptions;
use fc_crawl::discover::document_links;
use fc_crawl::frontier::{Frontier, FrontierSnapshot, InMemoryFrontier};
use fc_crawl::plan::{CrawlPlan, RobotsGate, seed};
use fc_crawl::sitemap::{SitemapBudget, SitemapFetcher};
use fc_crawl::step::{
    FetchedPage, PageVerdict, apply_failure, apply_page, classify_failure, plan_page,
    robots_blocked,
};
use fc_net::{FetchRequest, RobotsCache, StaticLookup, TargetFetcher};
use fc_testkit::{FixtureServer, test_config};
use tokio_util::sync::CancellationToken;
use url::Url;

/// A canned response.
#[derive(Debug, Clone)]
pub enum Reply {
    /// 200 `text/html`.
    Html(String),
    /// A response with this status and an HTML body.
    Status(u16, String),
    /// 302 to this location.
    Redirect(String),
    /// 200 after sleeping.
    Slow(Duration, String),
    /// 200 with an explicit content type.
    Bytes(&'static str, Vec<u8>),
}

/// (host, path) → reply. Unknown routes are 404.
#[derive(Debug, Default)]
pub struct Routes(HashMap<(String, String), Reply>);

impl Routes {
    pub fn add(&mut self, host: &str, path: &str, reply: Reply) -> &mut Self {
        self.0.insert((host.to_string(), path.to_string()), reply);
        self
    }

    /// An HTML page titled after its path with one `<a>` per link.
    pub fn page(&mut self, host: &str, path: &str, links: &[String]) -> &mut Self {
        self.add(host, path, Reply::Html(html(path, links)))
    }
}

pub fn html(title: &str, links: &[String]) -> String {
    let anchors: String = links
        .iter()
        .map(|l| format!("<a href=\"{l}\">{l}</a>\n"))
        .collect();
    format!(
        "<!doctype html><html><head><title>Page {title}</title>\
         <meta name=\"description\" content=\"About {title}\">\
         <script src=\"/app.js\"></script></head>\
         <body><img src=\"/logo.png\">\n{anchors}</body></html>"
    )
}

async fn respond(routes: Arc<OnceLock<Routes>>, request: Request) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(|h| h.split(':').next().unwrap_or(h).to_string())
        .unwrap_or_default();
    let path = request.uri().path().to_string();
    let reply = routes.get().and_then(|r| r.0.get(&(host, path))).cloned();
    let build = |status: u16, content_type: &str, body: Vec<u8>| {
        Response::builder()
            .status(StatusCode::from_u16(status).unwrap())
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap()
    };
    const HTML: &str = "text/html; charset=utf-8";
    match reply {
        None => build(404, HTML, b"<html><body>not found</body></html>".to_vec()),
        Some(Reply::Html(body)) => build(200, HTML, body.into_bytes()),
        Some(Reply::Status(status, body)) => build(status, HTML, body.into_bytes()),
        Some(Reply::Redirect(location)) => Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, location)
            .body(Body::empty())
            .unwrap(),
        Some(Reply::Slow(delay, body)) => {
            tokio::time::sleep(delay).await;
            build(200, HTML, body.into_bytes())
        }
        Some(Reply::Bytes(content_type, body)) => build(200, content_type, body),
    }
}

pub const SITE: &str = "site.test";
pub const SUB: &str = "sub.site.test";
pub const OTHER: &str = "other.test";

/// The running fixture plus the real network stack pointed at it.
pub struct World {
    pub server: FixtureServer,
    pub config: Config,
    pub fetcher: TargetFetcher,
    pub robots: RobotsCache,
}

impl World {
    /// Start a server, then build its routes (which may need the port for absolute URLs).
    pub async fn start(build: impl FnOnce(&dyn Fn(&str, &str) -> String, &mut Routes)) -> Self {
        let routes: Arc<OnceLock<Routes>> = Arc::default();
        let shared = routes.clone();
        let router =
            Router::new().fallback(move |request: Request| respond(shared.clone(), request));
        let server = FixtureServer::start(router).await;
        let port = server.port();
        let mut table = Routes::default();
        build(
            &|host, path| format!("http://{host}:{port}{path}"),
            &mut table,
        );
        routes.set(table).unwrap();

        let mut config = test_config(&[port]);
        // The local default profile already allows it; be explicit for the robots tests.
        config.security.allow_ignore_robots = Some(true);
        config.fetch.per_host_concurrency = 4;
        let loopback = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        let lookup = StaticLookup::new()
            .with(SITE, &loopback)
            .with(&format!("www.{SITE}"), &loopback)
            .with(SUB, &loopback)
            .with(OTHER, &loopback);
        let fetcher = TargetFetcher::new(&config, Arc::new(lookup)).unwrap();
        let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(3600));
        Self {
            server,
            config,
            fetcher,
            robots,
        }
    }

    pub fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.server.port())
    }

    /// `http://host:PORT/path` → `host/path`, for readable assertions.
    pub fn short(&self, url: &str) -> String {
        url.trim_start_matches("http://")
            .replacen(&format!(":{}", self.server.port()), "", 1)
    }

    pub fn request(&self, host: &str, path: &str) -> CrawlRequest {
        CrawlRequest {
            url: Url::parse(&self.url(host, path)).unwrap(),
            prompt: None,
            include_paths: vec![],
            exclude_paths: vec![],
            max_discovery_depth: None,
            sitemap: SitemapMode::Include,
            ignore_query_parameters: false,
            regex_on_full_url: false,
            limit: 10_000,
            crawl_entire_domain: false,
            allow_external_links: false,
            allow_subdomains: false,
            ignore_robots_txt: false,
            robots_user_agent: None,
            delay: None,
            max_concurrency: None,
            webhook: None,
            scrape_options: ScrapeOptions::default(),
            zero_data_retention: false,
        }
    }

    pub fn sitemaps(&self) -> SitemapFetcher {
        SitemapFetcher::new(
            self.fetcher.clone(),
            SitemapBudget::from_config(&self.config),
        )
    }
}

/// What a crawl produced, with URLs shortened by [`World::short`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Results {
    /// Requested URLs of accepted pages.
    pub pages: BTreeSet<String>,
    /// `(url, code)` of every reported error.
    pub errors: BTreeSet<(String, String)>,
}

/// Page deadline in the local loop; the fixture's slow page sleeps much longer.
pub const PAGE_DEADLINE: Duration = Duration::from_millis(300);
pub const MAX_ATTEMPTS: u32 = 2;

/// The local crawl loop: one page at a time, in frontier order.
pub struct Driver<'w> {
    pub world: &'w World,
    pub plan: CrawlPlan,
    pub frontier: InMemoryFrontier,
    pub gate: RobotsGate,
    pub results: Results,
    /// The URL the start page redirected to, as a durable runner would persist it.
    pub rebased_to: Option<Url>,
}

impl<'w> Driver<'w> {
    /// Compile the request and seed the frontier (start URL, then sitemap URLs).
    pub async fn start(world: &'w World, request: &CrawlRequest) -> Self {
        let plan = CrawlPlan::new(request, &world.config).unwrap();
        let gate = RobotsGate::new(
            world.robots.clone(),
            &plan.robots,
            world.fetcher.user_agent(),
        );
        let mut frontier = InMemoryFrontier::new(plan.budget);
        seed(
            &plan,
            &gate,
            &world.sitemaps(),
            &mut frontier,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        Self {
            world,
            plan,
            frontier,
            gate,
            results: Results::default(),
            rebased_to: None,
        }
    }

    /// Rebuild a driver from persisted state, as after a process restart: the plan is
    /// recompiled from the request, and leases held by the dead process are requeued.
    pub async fn resume(
        world: &'w World,
        request: &CrawlRequest,
        snapshot: FrontierSnapshot,
        rebased_to: Option<Url>,
        results: Results,
    ) -> Self {
        let mut plan = CrawlPlan::new(request, &world.config).unwrap();
        if let Some(url) = &rebased_to {
            plan = plan.rebased(url);
        }
        let gate = RobotsGate::new(
            world.robots.clone(),
            &plan.robots,
            world.fetcher.user_agent(),
        );
        let mut frontier = InMemoryFrontier::restore(plan.budget, snapshot).unwrap();
        frontier.requeue_leased().await.unwrap();
        Self {
            world,
            plan,
            frontier,
            gate,
            results,
            rebased_to,
        }
    }

    /// Process one frontier entry. Returns false when nothing is pending.
    pub async fn step(&mut self) -> bool {
        let Some(entry) = self.frontier.lease().await.unwrap() else {
            return false;
        };
        let url = entry.identity.fetch_url.clone();
        let check = self.gate.check(&url).await;
        let failure = if check.allowed {
            let mut fetch = FetchRequest::get(url.clone());
            fetch.deadline = PAGE_DEADLINE;
            fetch.host_delay = self.plan.pacing.host_delay(check.crawl_delay);
            match self
                .world
                .fetcher
                .fetch(&fetch, &CancellationToken::new())
                .await
            {
                Ok(response) => {
                    let body = fc_extract::decode_html(&response.body, response.content_type());
                    let found = document_links(&body, &response.url);
                    let step = plan_page(
                        &self.plan,
                        &FetchedPage {
                            entry: &entry,
                            final_url: &response.url,
                            redirects: &response.redirects,
                            status: response.status,
                            links: &found.links,
                            canonical: found.canonical.as_deref(),
                        },
                    );
                    let outcome = apply_page(&mut self.frontier, &entry, step).await.unwrap();
                    if matches!(outcome.verdict, PageVerdict::Accepted { .. }) {
                        self.results.pages.insert(self.world.short(url.as_str()));
                    }
                    for error in outcome.errors {
                        self.results
                            .errors
                            .insert((self.world.short(&error.url), error.code));
                    }
                    if let Some(rebase) = outcome.rebase {
                        self.plan = self.plan.rebased(&rebase);
                        self.rebased_to = Some(rebase);
                    }
                    return true;
                }
                Err(error) => classify_failure(&entry, &error, MAX_ATTEMPTS),
            }
        } else {
            robots_blocked(&entry)
        };
        if let Some(record) = apply_failure(&mut self.frontier, &entry, failure)
            .await
            .unwrap()
        {
            self.results
                .errors
                .insert((self.world.short(&record.url), record.code));
        }
        true
    }

    pub async fn finish(mut self) -> Results {
        while self.step().await {}
        assert!(self.frontier.counts().await.unwrap().is_drained());
        self.results
    }
}

/// Crawl to completion with the local loop.
pub async fn crawl(world: &World, request: &CrawlRequest) -> Results {
    Driver::start(world, request).await.finish().await
}

pub fn set<const N: usize>(items: [&str; N]) -> BTreeSet<String> {
    items.into_iter().map(str::to_string).collect()
}

pub fn errors<const N: usize>(items: [(&str, &str); N]) -> BTreeSet<(String, String)> {
    items
        .into_iter()
        .map(|(u, c)| (u.to_string(), c.to_string()))
        .collect()
}
