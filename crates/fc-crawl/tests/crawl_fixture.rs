//! End-to-end crawl behavior against a fixture site served over real HTTP: cycles, robots
//! rules, redirects, a 500, a slow page, external links, and subdomains via the `Host`
//! header. A simple local loop drives the in-memory frontier; every test asserts the exact
//! set of pages and errors for one option combination.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::io::Write;
use std::time::Duration;

use common::{Driver, OTHER, Reply, Results, SITE, SUB, World, crawl, errors, html, set};
use fc_core::ErrorCode;
use fc_core::jobs::SitemapMode;
use fc_crawl::frontier::Frontier;
use fc_crawl::identity::DedupPolicy;
use fc_crawl::plan::CrawlPlan;

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

/// The fixture site.
///
/// ```text
/// site.test
///   /robots.txt            * : Disallow /docs/private/      specialbot : Disallow /docs/a
///                          Sitemap: /sitemap-index.xml
///   /sitemap-index.xml     → /sitemap-docs.xml.gz, /sitemap-index.xml (cycle)
///   /sitemap-docs.xml.gz   /docs/sitemap-only, /docs/a, /blog/from-sitemap,
///                          other.test/from-sitemap, /docs/private/in-sitemap
///   /docs/                 a, b, a (again), #frag, /blog/, private/secret, sub.site.test page,
///                          other.test page, other.test homepage, redirect-in, redirect-out,
///                          redirect-ext-home, broken, slow, list?page=1, list?page=2,
///                          /documentation
///   /docs/a                /docs/ (cycle), b, a/deep
///   /docs/b                a (cycle), c, dir
///   /docs/c                a/deep
///   /docs/a/deep           a/deep/deeper
///   /docs/a/deep/deeper    dir/                 (the redirect target of /docs/dir)
///   /docs/dir              302 → /docs/dir/
///   /docs/redirect-in      302 → /docs/c
///   /docs/redirect-out     302 → /blog/
///   /docs/redirect-ext-home 302 → other.test/
///   /docs/broken           500
///   /docs/slow             200 after 3 s (the loop's page deadline is 300 ms)
///   /old-docs              302 → /docs/
///   /blog/                 /blog/post, /docs/a
/// sub.site.test
///   /docs/sub-page         /docs/sub-two
/// other.test
///   /ext-page              /ext-deeper, site.test/docs/from-ext
/// ```
async fn world() -> World {
    World::start(|url, routes| {
        let site = |path: &str| url(SITE, path);
        routes.add(
            SITE,
            "/robots.txt",
            Reply::Bytes(
                "text/plain",
                format!(
                    "User-agent: *\nDisallow: /docs/private/\n\n\
                     User-agent: specialbot\nDisallow: /docs/a\n\n\
                     Sitemap: {}\n",
                    site("/sitemap-index.xml")
                )
                .into_bytes(),
            ),
        );
        routes.add(
            SITE,
            "/sitemap-index.xml",
            Reply::Bytes(
                "application/xml",
                format!(
                    "<?xml version=\"1.0\"?><sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\
                     <sitemap><loc>{}</loc></sitemap><sitemap><loc>{}</loc></sitemap></sitemapindex>",
                    site("/sitemap-docs.xml.gz"),
                    site("/sitemap-index.xml"),
                )
                .into_bytes(),
            ),
        );
        let locs: String = [
            site("/docs/sitemap-only"),
            site("/docs/a"),
            site("/blog/from-sitemap"),
            url(OTHER, "/from-sitemap"),
            site("/docs/private/in-sitemap"),
        ]
        .iter()
        .map(|loc| format!("<url><loc>{loc}</loc></url>"))
        .collect();
        routes.add(
            SITE,
            "/sitemap-docs.xml.gz",
            Reply::Bytes(
                "application/gzip",
                gzip(format!("<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">{locs}</urlset>").as_bytes()),
            ),
        );
        routes.page(
            SITE,
            "/docs/",
            &[
                "a".into(),
                "/docs/b".into(),
                site("/docs/a"),
                "/docs/#frag".into(),
                "/blog/".into(),
                "private/secret".into(),
                url(SUB, "/docs/sub-page"),
                url(OTHER, "/ext-page"),
                url(OTHER, "/"),
                "redirect-in".into(),
                "redirect-out".into(),
                "redirect-ext-home".into(),
                "broken".into(),
                "slow".into(),
                "list?page=1".into(),
                "list?page=2".into(),
                "/documentation".into(),
            ],
        );
        routes.page(SITE, "/docs/a", &["/docs/".into(), "/docs/b".into(), "/docs/a/deep".into()]);
        routes.page(SITE, "/docs/b", &["/docs/a".into(), "/docs/c".into(), "/docs/dir".into()]);
        routes.page(SITE, "/docs/c", &["/docs/a/deep".into()]);
        routes.page(SITE, "/docs/a/deep", &["/docs/a/deep/deeper".into()]);
        routes.page(SITE, "/docs/a/deep/deeper", &["/docs/dir/".into()]);
        routes.add(SITE, "/docs/dir", Reply::Redirect("/docs/dir/".into()));
        routes.page(SITE, "/docs/dir/", &[]);
        routes.add(SITE, "/docs/redirect-in", Reply::Redirect("/docs/c".into()));
        routes.add(SITE, "/docs/redirect-out", Reply::Redirect("/blog/".into()));
        routes.add(SITE, "/docs/redirect-ext-home", Reply::Redirect(url(OTHER, "/")));
        routes.add(SITE, "/docs/broken", Reply::Status(500, html("broken", &[])));
        routes.add(SITE, "/docs/slow", Reply::Slow(Duration::from_secs(3), html("slow", &[])));
        routes.page(SITE, "/docs/list", &[]);
        routes.page(SITE, "/docs/sitemap-only", &[]);
        routes.page(SITE, "/docs/private/secret", &[]);
        routes.page(SITE, "/docs/private/in-sitemap", &[]);
        routes.add(SITE, "/old-docs", Reply::Redirect("/docs/".into()));
        routes.page(SITE, "/blog/", &["/blog/post".into(), "/docs/a".into()]);
        routes.page(SITE, "/blog/post", &[]);
        routes.page(SITE, "/blog/from-sitemap", &[]);
        routes.page(SITE, "/documentation", &[]);
        routes.page(SUB, "/docs/sub-page", &["/docs/sub-two".into()]);
        routes.page(SUB, "/docs/sub-two", &[]);
        routes.page(OTHER, "/", &["/ext-page".into()]);
        routes.page(OTHER, "/ext-page", &["/ext-deeper".into(), site("/docs/from-ext")]);
        routes.page(OTHER, "/ext-deeper", &[]);
        routes.page(OTHER, "/from-sitemap", &[]);
    })
    .await
}

/// Pages of the default crawl of `site.test/docs/`.
const DEFAULT_PAGES: [&str; 11] = [
    "site.test/docs/",
    "site.test/docs/sitemap-only",
    "site.test/docs/a",
    "site.test/docs/b",
    "site.test/docs/broken",
    "site.test/docs/list?page=1",
    "site.test/docs/list?page=2",
    "site.test/docs/a/deep",
    "site.test/docs/c",
    "site.test/docs/dir",
    "site.test/docs/a/deep/deeper",
];

const ROBOTS: &str = "ROBOTS_BLOCKED";
const TIMEOUT: &str = "SCRAPE_TIMEOUT";
const EXTERNAL_LINK: &str = "EXTERNAL_LINK";

fn default_errors() -> std::collections::BTreeSet<(String, String)> {
    errors([
        ("site.test/docs/private/in-sitemap", ROBOTS),
        ("site.test/docs/private/secret", ROBOTS),
        ("site.test/docs/slow", TIMEOUT),
    ])
}

fn with<const N: usize>(extra: [&str; N]) -> std::collections::BTreeSet<String> {
    let mut pages = set(DEFAULT_PAGES);
    pages.extend(extra.into_iter().map(str::to_string));
    pages
}

fn without<const N: usize>(removed: [&str; N]) -> std::collections::BTreeSet<String> {
    let mut pages = set(DEFAULT_PAGES);
    for url in removed {
        assert!(pages.remove(url), "{url} is not a default page");
    }
    pages
}

#[tokio::test]
async fn default_scope_is_children_of_the_start_path() {
    let world = world().await;
    let results = crawl(&world, &world.request(SITE, "/docs/")).await;
    // `/docs/redirect-in` → `/docs/c` and `/docs/redirect-out` → `/blog/` are not results:
    // the first lands on a page the crawl already has, the second leaves scope. The 500 page
    // is a result (the site answered); the slow page and the robots-blocked pages are errors.
    assert_eq!(results.pages, set(DEFAULT_PAGES));
    assert_eq!(results.errors, default_errors());
    // Cycles (`a` ↔ `b`, `a` → `/docs/`) never cause a refetch, robots-disallowed pages are
    // never requested, and out-of-scope links are never requested.
    for (path, hits) in [
        ("/docs/", 1),
        ("/docs/a", 1),
        ("/docs/b", 1),
        ("/docs/c", 2),    // once directly, once as the target of `/docs/redirect-in`
        ("/docs/dir/", 1), // only as the redirect target of `/docs/dir`
        ("/docs/private/secret", 0),
        ("/docs/private/in-sitemap", 0),
        ("/documentation", 0),
        ("/blog/post", 0),
        ("/blog/from-sitemap", 0),
        ("/docs/sub-page", 0),
        ("/ext-page", 0),
        ("/app.js", 0),
        ("/logo.png", 0),
        ("/docs/slow", 2), // retried once, then failed
        ("/robots.txt", 1),
        ("/sitemap-index.xml", 1), // the index lists itself; it is read once
        ("/sitemap-docs.xml.gz", 1),
    ] {
        assert_eq!(world.server.hits(path), hits, "{path}");
    }
}

#[tokio::test]
async fn sitemap_skip_uses_links_only() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.sitemap = SitemapMode::Skip;
    let results = crawl(&world, &request).await;
    assert_eq!(results.pages, without(["site.test/docs/sitemap-only"]));
    assert_eq!(
        results.errors,
        errors([
            ("site.test/docs/private/secret", ROBOTS),
            ("site.test/docs/slow", TIMEOUT)
        ])
    );
    assert_eq!(world.server.hits("/sitemap-index.xml"), 0);
    assert_eq!(world.server.hits("/sitemap.xml"), 0);
}

#[tokio::test]
async fn sitemap_only_crawls_the_start_url_and_sitemap_urls_without_following_links() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.sitemap = SitemapMode::Only;
    let results = crawl(&world, &request).await;
    assert_eq!(
        results.pages,
        set([
            "site.test/docs/",
            "site.test/docs/sitemap-only",
            "site.test/docs/a"
        ])
    );
    assert_eq!(
        results.errors,
        errors([("site.test/docs/private/in-sitemap", ROBOTS)])
    );
    assert_eq!(world.server.hits("/docs/b"), 0);
}

#[tokio::test]
async fn crawl_entire_domain_follows_siblings_and_parents() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.crawl_entire_domain = true;
    let results = crawl(&world, &request).await;
    // `/docs/redirect-out` → `/blog/` is still not a result: `/blog/` is already one.
    assert_eq!(
        results.pages,
        with([
            "site.test/blog/",
            "site.test/blog/post",
            "site.test/blog/from-sitemap",
            "site.test/documentation",
        ])
    );
    assert_eq!(results.errors, default_errors());
    assert_eq!(world.server.hits("/docs/sub-page"), 0);
    assert_eq!(world.server.hits("/ext-page"), 0);
}

#[tokio::test]
async fn allow_subdomains_follows_subdomain_links() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.allow_subdomains = true;
    let results = crawl(&world, &request).await;
    assert_eq!(
        results.pages,
        with(["sub.site.test/docs/sub-page", "sub.site.test/docs/sub-two"])
    );
    assert_eq!(results.errors, default_errors());
    assert_eq!(world.server.hits("/ext-page"), 0);
}

#[tokio::test]
async fn allow_external_links_follows_one_hop_and_reports_external_homepages() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.allow_external_links = true;
    let results = crawl(&world, &request).await;
    // The subdomain page and the external page are fetched; nothing they link to is, not
    // even a link back into the start site.
    assert_eq!(
        results.pages,
        with(["sub.site.test/docs/sub-page", "other.test/ext-page"])
    );
    let mut expected = default_errors();
    // Reported for the link to the homepage and for the redirect that lands on it.
    expected.insert(("other.test/".into(), EXTERNAL_LINK.into()));
    assert_eq!(results.errors, expected);
    assert_eq!(world.server.hits("/docs/sub-two"), 0);
    assert_eq!(world.server.hits("/ext-deeper"), 0);
    assert_eq!(world.server.hits("/docs/from-ext"), 0);
    assert_eq!(world.server.hits("/from-sitemap"), 0);
}

#[tokio::test]
async fn all_scope_options_together() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.crawl_entire_domain = true;
    request.allow_subdomains = true;
    request.allow_external_links = true;
    let results = crawl(&world, &request).await;
    assert_eq!(
        results.pages,
        with([
            "site.test/blog/",
            "site.test/blog/post",
            "site.test/blog/from-sitemap",
            "site.test/documentation",
            "sub.site.test/docs/sub-page",
            "sub.site.test/docs/sub-two",
            "other.test/ext-page",
        ])
    );
    let mut expected = default_errors();
    expected.insert(("other.test/".into(), EXTERNAL_LINK.into()));
    assert_eq!(results.errors, expected);
}

#[tokio::test]
async fn max_discovery_depth_fetches_the_boundary_but_not_beyond() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.sitemap = SitemapMode::Skip;
    request.max_discovery_depth = Some(1);
    let results = crawl(&world, &request).await;
    // `/docs/c` is depth 2, so here `/docs/redirect-in` (depth 1) is the page that holds it.
    assert_eq!(
        results.pages,
        set([
            "site.test/docs/",
            "site.test/docs/a",
            "site.test/docs/b",
            "site.test/docs/redirect-in",
            "site.test/docs/broken",
            "site.test/docs/list?page=1",
            "site.test/docs/list?page=2",
        ])
    );
    assert_eq!(
        results.errors,
        errors([
            ("site.test/docs/private/secret", ROBOTS),
            ("site.test/docs/slow", TIMEOUT)
        ])
    );
    assert_eq!(world.server.hits("/docs/a/deep"), 0);

    // Depth 0: the start page only. Sitemap URLs are depth 0 too.
    let world = self::world().await;
    let mut request = world.request(SITE, "/docs/");
    request.max_discovery_depth = Some(0);
    let results = crawl(&world, &request).await;
    assert_eq!(
        results.pages,
        set([
            "site.test/docs/",
            "site.test/docs/sitemap-only",
            "site.test/docs/a"
        ])
    );
}

#[tokio::test]
async fn limit_caps_the_urls_admitted() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.sitemap = SitemapMode::Skip;
    request.limit = 4;
    let results = crawl(&world, &request).await;
    // Admitted in discovery order: /docs/, a, b, private/secret (which robots then blocks).
    assert_eq!(
        results.pages,
        set(["site.test/docs/", "site.test/docs/a", "site.test/docs/b"])
    );
    assert_eq!(
        results.errors,
        errors([("site.test/docs/private/secret", ROBOTS)])
    );
    assert_eq!(world.server.hits("/docs/redirect-in"), 0);

    // The operator's `max_crawl_limit` clamps a larger request limit.
    let mut world = self::world().await;
    world.config.budgets.max_crawl_limit = 2;
    request = world.request(SITE, "/docs/");
    request.sitemap = SitemapMode::Skip;
    let results = crawl(&world, &request).await;
    assert_eq!(results.pages, set(["site.test/docs/", "site.test/docs/a"]));

    // `max_frontier_urls` bounds everything the frontier remembers.
    let mut world = self::world().await;
    world.config.budgets.max_frontier_urls = 3;
    request = world.request(SITE, "/docs/");
    request.sitemap = SitemapMode::Skip;
    let results = crawl(&world, &request).await;
    assert_eq!(
        results.pages,
        set(["site.test/docs/", "site.test/docs/a", "site.test/docs/b"])
    );
    assert!(results.errors.is_empty());
}

#[tokio::test]
async fn include_paths_match_the_pathname_and_the_start_url() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.include_paths = vec!["^/docs/(a|list)".into(), "^/docs/$".into()];
    let results = crawl(&world, &request).await;
    assert_eq!(
        results.pages,
        set([
            "site.test/docs/",
            "site.test/docs/a",
            "site.test/docs/list?page=1",
            "site.test/docs/list?page=2",
            "site.test/docs/a/deep",
            "site.test/docs/a/deep/deeper",
        ])
    );
    assert!(results.errors.is_empty());

    // A start URL that does not match yields nothing at all (documented).
    request.include_paths = vec!["^/docs/a".into()];
    let results = crawl(&world, &request).await;
    assert_eq!(
        results.pages,
        set([
            "site.test/docs/a",
            "site.test/docs/a/deep",
            "site.test/docs/a/deep/deeper"
        ])
    );
    request.sitemap = SitemapMode::Skip;
    assert_eq!(crawl(&world, &request).await, Results::default());
}

#[tokio::test]
async fn regex_on_full_url_sees_the_query_string() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.include_paths = vec!["page=2$".into(), "/docs/$".into()];
    // Against the pathname, `page=2` can never match.
    let results = crawl(&world, &request).await;
    assert_eq!(results.pages, set(["site.test/docs/"]));
    request.regex_on_full_url = true;
    let results = crawl(&world, &request).await;
    assert_eq!(
        results.pages,
        set(["site.test/docs/", "site.test/docs/list?page=2"])
    );

    request.include_paths = vec![];
    request.exclude_paths = vec!["^http://site\\.test:\\d+/docs/[a-z]".into()];
    let results = crawl(&world, &request).await;
    assert_eq!(results.pages, set(["site.test/docs/"]));
    assert!(results.errors.is_empty());
}

#[tokio::test]
async fn exclude_paths_remove_matching_urls() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.exclude_paths = vec!["^/docs/a".into(), "slow".into(), "private".into()];
    let results = crawl(&world, &request).await;
    assert_eq!(
        results.pages,
        without([
            "site.test/docs/a",
            "site.test/docs/a/deep",
            "site.test/docs/a/deep/deeper"
        ])
    );
    assert!(results.errors.is_empty());
    for path in ["/docs/a", "/docs/a/deep", "/docs/slow"] {
        assert_eq!(world.server.hits(path), 0, "{path}");
    }
}

#[tokio::test]
async fn ignore_query_parameters_collapses_query_variants() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.ignore_query_parameters = true;
    let results = crawl(&world, &request).await;
    // The first variant discovered is the one fetched, with its query intact.
    assert_eq!(results.pages, without(["site.test/docs/list?page=2"]));
    assert_eq!(world.server.hits("/docs/list"), 1);
}

#[tokio::test]
async fn ignore_robots_txt_and_robots_user_agent() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.ignore_robots_txt = true;
    let results = crawl(&world, &request).await;
    assert_eq!(
        results.pages,
        with([
            "site.test/docs/private/secret",
            "site.test/docs/private/in-sitemap"
        ])
    );
    assert_eq!(results.errors, errors([("site.test/docs/slow", TIMEOUT)]));

    // `specialbot` has its own group: `/docs/a*` is disallowed, `/docs/private/` is not.
    let world = self::world().await;
    let mut request = world.request(SITE, "/docs/");
    request.robots_user_agent = Some("specialbot".into());
    let results = crawl(&world, &request).await;
    let mut pages = without([
        "site.test/docs/a",
        "site.test/docs/a/deep",
        "site.test/docs/a/deep/deeper",
    ]);
    pages.extend(set([
        "site.test/docs/private/secret",
        "site.test/docs/private/in-sitemap",
    ]));
    assert_eq!(results.pages, pages);
    assert_eq!(
        results.errors,
        errors([
            ("site.test/docs/a", ROBOTS),
            ("site.test/docs/a/deep", ROBOTS),
            ("site.test/docs/slow", TIMEOUT),
        ])
    );
    assert_eq!(world.server.hits("/docs/a"), 0);

    // On a profile that forbids it, both options are rejected before anything is fetched.
    let mut world = self::world().await;
    world.config.security.allow_ignore_robots = Some(false);
    for configure in [
        (|r| r.ignore_robots_txt = true) as fn(&mut fc_core::jobs::CrawlRequest),
        |r| r.robots_user_agent = Some("specialbot".into()),
    ] {
        let mut request = world.request(SITE, "/docs/");
        configure(&mut request);
        let error = CrawlPlan::new(&request, &world.config).unwrap_err();
        assert_eq!(error.code, ErrorCode::ProfileForbidden);
    }
    assert_eq!(world.server.hits("/robots.txt"), 0);
}

#[tokio::test]
async fn a_redirecting_start_url_rebases_the_crawl() {
    let world = world().await;
    let mut request = world.request(SITE, "/old-docs");
    request.sitemap = SitemapMode::Skip;
    let results = crawl(&world, &request).await;
    // Same crawl as starting at `/docs/`; the start page is recorded under the URL asked for.
    let mut pages = without(["site.test/docs/", "site.test/docs/sitemap-only"]);
    pages.insert("site.test/old-docs".into());
    assert_eq!(results.pages, pages);
    assert_eq!(world.server.hits("/docs/"), 1);
}

#[tokio::test]
async fn similar_url_dedup_is_opt_in() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.sitemap = SitemapMode::Skip;
    let mut driver = Driver::start(&world, &request).await;
    driver.plan = driver.plan.clone().with_dedup(DedupPolicy {
        similar_urls: true,
        ..DedupPolicy::default()
    });
    let results = driver.finish().await;
    assert_eq!(results.pages, without(["site.test/docs/sitemap-only"]));
    // Under this policy `/docs/dir/` is known before any redirect is observed.
    assert_eq!(world.server.hits("/docs/dir/"), 1);
}

#[tokio::test]
async fn delay_paces_requests_to_one_host() {
    let world = world().await;
    let mut request = world.request(SITE, "/docs/");
    request.sitemap = SitemapMode::Only;
    request.delay = Some(Duration::from_millis(120));
    request.max_concurrency = Some(8);
    let driver = Driver::start(&world, &request).await;
    assert_eq!(driver.plan.pacing.concurrency(8), 1);
    let started = std::time::Instant::now();
    let results = driver.finish().await;
    // Three pages on one host: at least two full delays between request starts.
    assert_eq!(results.pages.len(), 3);
    assert!(
        started.elapsed() >= Duration::from_millis(240),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_restart_mid_crawl_reaches_the_same_result() {
    let world = world().await;
    let request = world.request(SITE, "/old-docs");
    let uninterrupted = crawl(&world, &request).await;

    for crash_after in [0, 1, 3, 6, 9] {
        let mut driver = Driver::start(&world, &request).await;
        for _ in 0..crash_after {
            assert!(driver.step().await);
        }
        // The process dies holding a lease: the page it was fetching is never applied.
        let orphan = driver.frontier.lease().await.unwrap();
        assert!(orphan.is_some());
        let (snapshot, rebased_to, results) = (
            driver.frontier.snapshot(),
            driver.rebased_to.clone(),
            driver.results.clone(),
        );
        drop(driver);

        // Everything the new process needs is the request and the persisted state.
        let resumed = Driver::resume(&world, &request, snapshot, rebased_to, results).await;
        assert_eq!(
            resumed.finish().await,
            uninterrupted,
            "crash after {crash_after} steps"
        );
    }
}
