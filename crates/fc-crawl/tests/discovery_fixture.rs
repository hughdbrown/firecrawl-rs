//! Sitemap discovery and map against fixture sites served over real HTTP.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use common::{OTHER, Reply, Routes, SITE, SUB, World, html};
use fc_core::jobs::{MapRequest, SitemapMode};
use fc_core::{ErrorCode, FcResult, PrincipalId, SystemClock};
use fc_crawl::map::{
    InMemoryPastUrls, InMemorySitemapCache, MapLink, MapOutcome, MapSupplement, Mapper,
    PastUrlStore, SITEMAP_CACHE_TTL,
};
use fc_crawl::sitemap::{SitemapBudget, SitemapFetcher, SitemapReport, SitemapRequest};
use tokio_util::sync::CancellationToken;
use url::Url;

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn xml(body: String) -> Reply {
    Reply::Bytes("application/xml", body.into_bytes())
}

fn urlset(locs: &[String]) -> String {
    let entries: String = locs
        .iter()
        .map(|l| format!("<url><loc>{l}</loc></url>"))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">{entries}</urlset>"
    )
}

fn index(locs: &[String]) -> String {
    let entries: String = locs
        .iter()
        .map(|l| format!("<sitemap><loc>{l}</loc></sitemap>"))
        .collect();
    format!(
        "<sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">{entries}</sitemapindex>"
    )
}

fn robots(routes: &mut Routes, body: String) {
    routes.add(
        SITE,
        "/robots.txt",
        Reply::Bytes("text/plain", body.into_bytes()),
    );
}

async fn discover(
    world: &World,
    budget: SitemapBudget,
    start: &str,
    declared: &[String],
) -> SitemapReport {
    SitemapFetcher::new(world.fetcher.clone(), budget)
        .discover(
            &Url::parse(&world.url(SITE, start)).unwrap(),
            &SitemapRequest {
                declared: declared.to_vec(),
                ..SitemapRequest::default()
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap()
}

fn short(world: &World, report: &SitemapReport) -> Vec<String> {
    report
        .urls
        .iter()
        .map(|u| world.short(u.as_str()))
        .collect()
}

fn budget(world: &World) -> SitemapBudget {
    SitemapBudget::from_config(&world.config)
}

#[tokio::test]
async fn well_known_locations_gzip_text_redirects_and_failures() {
    let world = World::start(|url, routes| {
        let site = |p: &str| url(SITE, p);
        // Origin sitemap: gzip served as a file, with entries for several hosts.
        routes.add(
            SITE,
            "/sitemap.xml",
            Reply::Bytes(
                "application/x-gzip",
                gzip(
                    urlset(&[
                        site("/a"),
                        site("/a#dup"),
                        url(SUB, "/on-sub"),
                        url(OTHER, "/elsewhere"),
                        "ftp://site.test/file".into(),
                        "not a url".into(),
                        site("/b?x=1&amp;y=2"),
                    ])
                    .as_bytes(),
                ),
            ),
        );
        // Next to the start path: a plain-text sitemap.
        routes.add(
            SITE,
            "/docs/sitemap.xml",
            Reply::Bytes(
                "text/plain",
                format!("{}\n{}\n", site("/docs/t1"), site("/a")).into_bytes(),
            ),
        );
        // Declared ones: a redirect, a 500, a soft-404 HTML page, an unknown host.
        routes.add(SITE, "/moved.xml", Reply::Redirect("/real.xml".into()));
        routes.add(SITE, "/real.xml", xml(urlset(&[site("/from-redirect")])));
        routes.add(SITE, "/broken.xml", Reply::Status(500, "oops".into()));
        routes.add(
            SITE,
            "/soft404.xml",
            Reply::Html(html("nope", &[site("/not-a-sitemap-entry")])),
        );
        // Never reached: /sitemap_index.xml is only a fallback.
        routes.add(
            SITE,
            "/sitemap_index.xml",
            xml(index(&[site("/unused.xml")])),
        );
    })
    .await;
    let declared = [
        world.url(SITE, "/moved.xml"),
        world.url(SITE, "/broken.xml"),
        world.url(SITE, "/soft404.xml"),
        "http://unresolvable.test/sitemap.xml".to_string(),
        "::not a url::".to_string(),
        world.url(SITE, "/moved.xml"),
    ];
    let report = discover(&world, budget(&world), "/docs/start", &declared).await;
    assert_eq!(
        short(&world, &report),
        [
            "site.test/from-redirect",
            "site.test/a",
            "sub.site.test/on-sub",
            "site.test/b?x=1&y=2",
            "site.test/docs/t1",
        ]
    );
    assert_eq!(
        report
            .fetched
            .iter()
            .map(|u| world.short(u))
            .collect::<Vec<_>>(),
        [
            "site.test/moved.xml",
            "site.test/soft404.xml",
            "site.test/sitemap.xml",
            "site.test/docs/sitemap.xml"
        ]
    );
    assert!(!report.truncated);
    assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
    assert!(report.warnings[0].contains("::not a url::"));
    assert!(report.warnings[1].contains("unresolvable.test"));
    assert_eq!(world.server.hits("/moved.xml"), 1);
    assert_eq!(world.server.hits("/sitemap_index.xml"), 0);
}

#[tokio::test]
async fn sitemap_index_fallback_is_used_when_nothing_else_exists() {
    let world = World::start(|url, routes| {
        routes.add(
            SITE,
            "/sitemap_index.xml",
            xml(index(&[url(SITE, "/pages.xml")])),
        );
        routes.add(SITE, "/pages.xml", xml(urlset(&[url(SITE, "/only")])));
    })
    .await;
    let report = discover(&world, budget(&world), "/", &[]).await;
    assert_eq!(short(&world, &report), ["site.test/only"]);
    assert_eq!(world.server.hits("/sitemap.xml"), 1);
}

#[tokio::test]
async fn index_recursion_depth_cycles_and_cross_site_children_are_bounded() {
    let world = World::start(|url, routes| {
        let site = |p: &str| url(SITE, p);
        // i0 → (u0, i1, i0, other.test child), i1 → (u1, i2), i2 → (u2, i3), i3 → (u3)
        routes.add(
            SITE,
            "/i0.xml",
            xml(index(&[
                site("/u0.xml"),
                site("/i1.xml"),
                site("/i0.xml"),
                url(OTHER, "/foreign.xml"),
            ])),
        );
        for n in 1..=3 {
            routes.add(
                SITE,
                &format!("/i{n}.xml"),
                xml(index(&[
                    site(&format!("/u{n}.xml")),
                    site(&format!("/i{}.xml", n + 1)),
                ])),
            );
        }
        for n in 0..=3 {
            routes.add(
                SITE,
                &format!("/u{n}.xml"),
                xml(urlset(&[site(&format!("/p{n}"))])),
            );
        }
        routes.add(
            OTHER,
            "/foreign.xml",
            xml(urlset(&[url(SITE, "/smuggled")])),
        );
        routes.add(
            OTHER,
            "/declared.xml",
            xml(urlset(&[url(SITE, "/via-declared"), url(OTHER, "/theirs")])),
        );
    })
    .await;
    let mut limits = budget(&world);
    limits.max_depth = 2;
    let report = discover(&world, limits, "/", &[world.url(SITE, "/i0.xml")]).await;
    // Depth 0: i0. Depth 1: u0, i1. Depth 2: u1, i2. Depth 3 (u2, i3) is not followed.
    assert_eq!(short(&world, &report), ["site.test/p0", "site.test/p1"]);
    assert!(report.truncated);
    assert_eq!(world.server.hits("/i0.xml"), 1);
    assert_eq!(world.server.hits("/i2.xml"), 1);
    assert_eq!(world.server.hits("/u2.xml"), 0);
    assert_eq!(world.server.hits("/i3.xml"), 0);
    // An index cannot delegate to an unrelated host.
    assert_eq!(world.server.hits("/foreign.xml"), 0);

    // With enough depth the whole tree is read and nothing is truncated.
    limits.max_depth = 4;
    let report = discover(&world, limits, "/", &[world.url(SITE, "/i0.xml")]).await;
    assert_eq!(
        short(&world, &report),
        [
            "site.test/p0",
            "site.test/p1",
            "site.test/p2",
            "site.test/p3"
        ]
    );
    assert!(!report.truncated, "{:?}", report.warnings);

    // robots.txt itself may declare a sitemap on another host; only this site's entries count.
    let report = discover(&world, limits, "/", &[world.url(OTHER, "/declared.xml")]).await;
    assert_eq!(short(&world, &report), ["site.test/via-declared"]);
}

#[tokio::test]
async fn url_count_and_decompression_budgets_truncate() {
    let world = World::start(|url, routes| {
        let locs = |prefix: &str, n: usize| -> Vec<String> {
            (0..n)
                .map(|i| url(SITE, &format!("/{prefix}/{i}")))
                .collect()
        };
        routes.add(SITE, "/first.xml", xml(urlset(&locs("first", 8))));
        routes.add(SITE, "/second.xml", xml(urlset(&locs("second", 8))));
        routes.add(SITE, "/third.xml", xml(urlset(&locs("third", 8))));
        routes.add(
            SITE,
            "/big.xml.gz",
            Reply::Bytes(
                "application/gzip",
                gzip(urlset(&locs("big", 5000)).as_bytes()),
            ),
        );
    })
    .await;
    let declared: Vec<String> = ["/first.xml", "/second.xml", "/third.xml"]
        .iter()
        .map(|p| world.url(SITE, p))
        .collect();
    let mut limits = budget(&world);
    limits.max_urls = 10;
    let report = discover(&world, limits, "/", &declared).await;
    assert_eq!(report.urls.len(), 10);
    assert_eq!(world.short(report.urls[9].as_str()), "site.test/second/1");
    assert!(report.truncated);
    // The budget also bounds fetches: nothing is requested once it is spent.
    assert_eq!(world.server.hits("/third.xml"), 0);
    assert_eq!(world.server.hits("/sitemap.xml"), 0);

    // ~200 KiB of XML in a few KiB of gzip, against a 16 KiB document cap.
    let mut limits = budget(&world);
    limits.max_bytes = 16 * 1024;
    let report = discover(&world, limits, "/", &[world.url(SITE, "/big.xml.gz")]).await;
    assert!(report.truncated);
    assert!(
        !report.urls.is_empty() && report.urls.len() < 600,
        "{}",
        report.urls.len()
    );
    assert_eq!(world.short(report.urls[0].as_str()), "site.test/big/0");
}

#[tokio::test]
async fn discovery_stops_on_cancellation() {
    let world = World::start(|url, routes| {
        routes.add(SITE, "/sitemap.xml", xml(urlset(&[url(SITE, "/a")])));
    })
    .await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = SitemapFetcher::new(world.fetcher.clone(), budget(&world))
        .discover(
            &Url::parse(&world.url(SITE, "/")).unwrap(),
            &SitemapRequest::default(),
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert_eq!(world.server.hits("/sitemap.xml"), 0);
}

// ---------------------------------------------------------------------------------------
// Map
// ---------------------------------------------------------------------------------------

/// ```text
/// site.test
///   /robots.txt   Disallow: /private/     Sitemap: /sm.xml
///   /sm.xml       /docs/in-sitemap, /blog/hello?ref=sm, sub.site.test/sub-in-sitemap,
///                 other.test/x, /docs/
///   /             "Home": /docs/, /blog/, /blog/?page=2, sub.site.test/landing,
///                 other.test/ext, /docs/#frag, http://www.site.test/docs/
///   /private/     links to /private/inner
///   /slow         answers after 3 s
/// ```
async fn map_world() -> World {
    World::start(|url, routes| {
        let site = |p: &str| url(SITE, p);
        robots(
            routes,
            format!(
                "User-agent: *\nDisallow: /private/\nSitemap: {}\n",
                site("/sm.xml")
            ),
        );
        routes.add(
            SITE,
            "/sm.xml",
            xml(urlset(&[
                site("/docs/in-sitemap"),
                site("/blog/hello?ref=sm"),
                url(SUB, "/sub-in-sitemap"),
                url(OTHER, "/x"),
                site("/docs/"),
            ])),
        );
        routes.page(
            SITE,
            "/",
            &[
                "/docs/".into(),
                "/blog/".into(),
                "/blog/?page=2".into(),
                url(SUB, "/landing"),
                url(OTHER, "/ext"),
                "/docs/#frag".into(),
                url("www.site.test", "/docs/"),
                "mailto:hello@site.test".into(),
            ],
        );
        routes.page(SITE, "/private/", &["/private/inner".into()]);
        routes.add(
            SITE,
            "/slow",
            Reply::Slow(Duration::from_secs(3), html("slow", &[])),
        );
    })
    .await
}

fn map_request(world: &World, path: &str) -> MapRequest {
    MapRequest {
        url: Url::parse(&world.url(SITE, path)).unwrap(),
        search: None,
        sitemap: SitemapMode::Include,
        include_subdomains: true,
        ignore_query_parameters: true,
        ignore_cache: false,
        limit: 5000,
        timeout: None,
        location: None,
    }
}

fn mapper(world: &World) -> Mapper {
    Mapper::new(world.fetcher.clone(), world.robots.clone(), &world.config)
}

async fn run(mapper: &Mapper, principal: &str, request: &MapRequest) -> FcResult<MapOutcome> {
    mapper
        .map(
            &PrincipalId::new(principal),
            request,
            &CancellationToken::new(),
        )
        .await
}

fn listed(world: &World, outcome: &MapOutcome) -> Vec<String> {
    outcome.links.iter().map(|l| world.short(&l.url)).collect()
}

#[tokio::test]
async fn map_combines_the_start_page_and_the_sitemap() {
    let world = map_world().await;
    let outcome = run(&mapper(&world), "alice", &map_request(&world, "/"))
        .await
        .unwrap();
    assert_eq!(
        listed(&world, &outcome),
        [
            "site.test/",
            "site.test/docs/",
            "site.test/blog/",
            "sub.site.test/landing",
            "site.test/docs/in-sitemap",
            "site.test/blog/hello",
            "sub.site.test/sub-in-sitemap",
        ]
    );
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    // The response item shape: `url` always, `title` / `description` when known.
    assert_eq!(
        outcome.links[0].to_json(),
        serde_json::json!({
            "url": world.url(SITE, "/"),
            "title": "Page /",
            "description": "About /",
        })
    );
    assert_eq!(
        outcome.links[1].to_json(),
        serde_json::json!({ "url": world.url(SITE, "/docs/") })
    );
}

#[tokio::test]
async fn map_options_select_sources_and_shape_results() {
    let world = map_world().await;
    let mapper = mapper(&world);
    let base = map_request(&world, "/");

    let mut request = base.clone();
    request.sitemap = SitemapMode::Skip;
    assert_eq!(
        listed(&world, &run(&mapper, "alice", &request).await.unwrap()),
        [
            "site.test/",
            "site.test/docs/",
            "site.test/blog/",
            "sub.site.test/landing"
        ]
    );
    assert_eq!(world.server.hits("/sm.xml"), 0);

    // `only`: exactly the sitemap's URLs; the start page is not even fetched.
    let before = world.server.hits("/");
    request.sitemap = SitemapMode::Only;
    assert_eq!(
        listed(&world, &run(&mapper, "alice", &request).await.unwrap()),
        [
            "site.test/docs/in-sitemap",
            "site.test/blog/hello",
            "sub.site.test/sub-in-sitemap",
            "site.test/docs/",
        ]
    );
    assert_eq!(world.server.hits("/"), before);

    let mut request = base.clone();
    request.include_subdomains = false;
    request.ignore_query_parameters = false;
    assert_eq!(
        listed(&world, &run(&mapper, "alice", &request).await.unwrap()),
        [
            "site.test/",
            "site.test/docs/",
            "site.test/blog/",
            "site.test/blog/?page=2",
            "site.test/docs/in-sitemap",
            "site.test/blog/hello?ref=sm",
        ]
    );

    let mut request = base.clone();
    request.limit = 3;
    assert_eq!(
        listed(&world, &run(&mapper, "alice", &request).await.unwrap()),
        ["site.test/", "site.test/docs/", "site.test/blog/"]
    );

    let mut request = base.clone();
    request.search = Some("blog".into());
    assert_eq!(
        listed(&world, &run(&mapper, "alice", &request).await.unwrap()),
        ["site.test/blog/", "site.test/blog/hello"]
    );
    request.search = Some("sitemap docs".into());
    assert_eq!(
        listed(&world, &run(&mapper, "alice", &request).await.unwrap()),
        [
            "site.test/docs/in-sitemap",
            "site.test/docs/",
            "sub.site.test/sub-in-sitemap"
        ]
    );
    request.limit = 1;
    assert_eq!(
        listed(&world, &run(&mapper, "alice", &request).await.unwrap()),
        ["site.test/docs/in-sitemap"]
    );
}

#[tokio::test]
async fn map_respects_robots_for_the_start_page_and_survives_fetch_failures() {
    let world = map_world().await;
    let mapper = mapper(&world);
    let outcome = run(&mapper, "alice", &map_request(&world, "/private/"))
        .await
        .unwrap();
    assert_eq!(world.server.hits("/private/"), 0);
    assert_eq!(
        listed(&world, &outcome),
        [
            "site.test/private/",
            "site.test/docs/in-sitemap",
            "site.test/blog/hello",
            "sub.site.test/sub-in-sitemap",
            "site.test/docs/",
        ]
    );
    assert_eq!(outcome.warnings.len(), 1);
    assert!(
        outcome.warnings[0].contains("robots.txt"),
        "{:?}",
        outcome.warnings
    );

    // A missing start page is a warning, not a failure.
    let outcome = run(&mapper, "alice", &map_request(&world, "/missing"))
        .await
        .unwrap();
    assert_eq!(listed(&world, &outcome)[0], "site.test/missing");
    assert_eq!(outcome.links.len(), 5);
    assert!(
        outcome.warnings[0].contains("404"),
        "{:?}",
        outcome.warnings
    );

    // `timeout` bounds the whole operation.
    let mut request = map_request(&world, "/slow");
    request.timeout = Some(Duration::from_millis(200));
    let started = std::time::Instant::now();
    let error = run(&mapper, "alice", &request).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestTimeout);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn map_uses_past_urls_per_principal() {
    let world = map_world().await;
    let past = Arc::new(InMemoryPastUrls::new(100));
    let alice = PrincipalId::new("alice");
    past.record(
        &alice,
        &[
            MapLink {
                url: world.url(SITE, "/docs/crawled-before"),
                title: Some("Crawled before".into()),
                description: None,
            },
            MapLink {
                url: world.url(SITE, "/docs/"),
                title: Some("Docs home".into()),
                description: Some("From an earlier crawl".into()),
            },
            MapLink::new(world.url(OTHER, "/unrelated")),
        ],
    )
    .await
    .unwrap();
    let mapper = mapper(&world).with_past_urls(past);
    let mut request = map_request(&world, "/");
    request.sitemap = SitemapMode::Skip;

    let outcome = run(&mapper, "alice", &request).await.unwrap();
    assert_eq!(
        listed(&world, &outcome),
        [
            "site.test/",
            "site.test/docs/",
            "site.test/blog/",
            "sub.site.test/landing",
            "site.test/docs/crawled-before",
        ]
    );
    // History fills in metadata for URLs found by other sources.
    assert_eq!(outcome.links[1].title.as_deref(), Some("Docs home"));
    assert_eq!(outcome.links[4].title.as_deref(), Some("Crawled before"));

    // Another principal sees none of it.
    let outcome = run(&mapper, "bob", &request).await.unwrap();
    assert_eq!(outcome.links.len(), 4);
    assert_eq!(outcome.links[1].title, None);

    // `sitemap: only` excludes history as well.
    request.sitemap = SitemapMode::Only;
    let outcome = run(&mapper, "alice", &request).await.unwrap();
    assert!(!listed(&world, &outcome).contains(&"site.test/docs/crawled-before".to_string()));
}

#[tokio::test]
async fn map_sitemap_cache_and_ignore_cache() {
    let world = map_world().await;
    let cache = Arc::new(InMemorySitemapCache::new(
        Arc::new(SystemClock),
        SITEMAP_CACHE_TTL,
        16,
    ));
    let mapper = mapper(&world).with_sitemap_cache(cache);
    let mut request = map_request(&world, "/");
    let first = run(&mapper, "alice", &request).await.unwrap();
    let second = run(&mapper, "alice", &request).await.unwrap();
    assert_eq!(first, second);
    assert_eq!(world.server.hits("/sm.xml"), 1);
    // `ignoreCache` re-reads the sitemap.
    request.ignore_cache = true;
    assert_eq!(run(&mapper, "alice", &request).await.unwrap(), first);
    assert_eq!(world.server.hits("/sm.xml"), 2);
    // The cache is per principal.
    request.ignore_cache = false;
    assert_eq!(run(&mapper, "bob", &request).await.unwrap(), first);
    assert_eq!(world.server.hits("/sm.xml"), 3);
}

#[derive(Debug)]
struct FixedSupplement(Vec<MapLink>);

#[async_trait::async_trait]
impl MapSupplement for FixedSupplement {
    async fn supplement(
        &self,
        _principal: &PrincipalId,
        _request: &MapRequest,
        _cancel: &CancellationToken,
    ) -> FcResult<Vec<MapLink>> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn map_supplement_hook_is_filtered_like_any_source() {
    let world = map_world().await;
    let supplement = FixedSupplement(vec![
        MapLink {
            url: world.url(SITE, "/from-search"),
            title: Some("Found by search".into()),
            description: None,
        },
        MapLink::new(world.url(OTHER, "/off-site")),
    ]);
    let mapper = mapper(&world).with_supplement(Arc::new(supplement));
    let mut request = map_request(&world, "/");
    request.sitemap = SitemapMode::Skip;
    let outcome = run(&mapper, "alice", &request).await.unwrap();
    assert_eq!(
        listed(&world, &outcome).last().map(String::as_str),
        Some("site.test/from-search")
    );
    assert_eq!(outcome.links.len(), 5);
}

#[tokio::test]
async fn map_refuses_blocked_targets_and_cancellation_before_discovery() {
    let world = map_world().await;
    let mapper = mapper(&world);
    let mut request = map_request(&world, "/");
    request.sitemap = SitemapMode::Skip;
    request.url = Url::parse("http://169.254.169.254/latest/meta-data").unwrap();
    let err = run(&mapper, "alice", &request).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::UrlBlocked);

    request.url = Url::parse(&world.url(SITE, "/")).unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let err = mapper
        .map(&PrincipalId::new("alice"), &request, &cancel)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert_eq!(world.server.hits("/"), 0);
    assert_eq!(world.server.hits("/robots.txt"), 0);
}

#[tokio::test]
async fn map_cancellation_interrupts_an_in_progress_fetch() {
    let world = map_world().await;
    let mapper = mapper(&world);
    let request = map_request(&world, "/slow");
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    let err = mapper
        .map(&PrincipalId::new("alice"), &request, &cancel)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn map_sitemap_cache_separates_location_variants() {
    let world = map_world().await;
    let cache = Arc::new(InMemorySitemapCache::new(
        Arc::new(SystemClock),
        SITEMAP_CACHE_TTL,
        16,
    ));
    let mapper = mapper(&world).with_sitemap_cache(cache);
    let mut request = map_request(&world, "/");
    request.sitemap = SitemapMode::Only;
    run(&mapper, "alice", &request).await.unwrap();
    request.location = Some(fc_core::scrape::Location {
        country: "DE".into(),
        languages: vec!["de-DE".into()],
    });
    run(&mapper, "alice", &request).await.unwrap();
    assert_eq!(world.server.hits("/sm.xml"), 2);
    run(&mapper, "alice", &request).await.unwrap();
    assert_eq!(world.server.hits("/sm.xml"), 2);
    request.location.as_mut().unwrap().languages = vec!["en-US".into()];
    run(&mapper, "alice", &request).await.unwrap();
    assert_eq!(world.server.hits("/sm.xml"), 3);
}
