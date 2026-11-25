//! `audio` / `video` through the API: signed URLs, ownership and ZDR (PROMPT.md M17).
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use fc_core::config::ApiKeyConfig;
use fc_core::{FcResult, SystemClock};
use fc_media::{MediaExtractor, MediaFile, MediaOutput, MediaRequest};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::Scraper;
use fc_server::{AppState, router};
use fc_store::Store;
use fc_testkit::{as_client, assert_conforms, test_config};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

#[derive(Debug)]
struct Scripted;

fn media_file(content_type: &'static str, bytes: &[u8]) -> MediaFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(bytes).unwrap();
    MediaFile {
        path: file.into_temp_path(),
        content_type,
        size: bytes.len() as u64,
    }
}

#[async_trait::async_trait]
impl MediaExtractor for Scripted {
    async fn extract(
        &self,
        request: &MediaRequest,
        _cancel: &CancellationToken,
    ) -> FcResult<MediaOutput> {
        Ok(MediaOutput {
            audio: request
                .audio
                .then(|| media_file("audio/mpeg", b"mp3 bytes")),
            video: request.video.then(|| media_file("video/mp4", b"mp4 bytes")),
            ..MediaOutput::default()
        })
    }

    async fn availability(&self) -> Result<String, String> {
        Ok("scripted".into())
    }
}

async fn app(blobs: &std::path::Path) -> Router {
    app_for(blobs, &[], None).await
}

/// The API with its job runner, allowed to reach local fixtures on `ports`.
async fn app_for(blobs: &std::path::Path, ports: &[u16], searxng: Option<String>) -> Router {
    let mut config = test_config(ports);
    if let Some(url) = searxng {
        config.search.provider = "searxng".into();
        config.search.searxng_url = url;
        config.search.max_pages = 1;
    }
    config.fetch.respect_robots_default = false;
    config.storage.blob_dir = blobs.to_string_lossy().into_owned();
    config.server.api_keys = ["alice", "bob"]
        .map(|p| ApiKeyConfig {
            principal: p.into(),
            key_sha256: Sha256::digest(format!("fc-{p}").as_bytes()).iter().fold(
                String::new(),
                |mut out, b| {
                    let _ = write!(out, "{b:02x}");
                    out
                },
            ),
        })
        .to_vec();
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
    let config = Arc::new(config);
    let search =
        fc_search::SearchEngine::from_config(&config, &fetcher, Arc::new(SystemClock)).unwrap();
    let webhooks = fc_net::WebhookClient::new(&config, Arc::new(SystemLookup)).unwrap();
    let scraper =
        Scraper::new(config.clone(), fetcher, robots, None).with_media(Arc::new(Scripted));
    let state = AppState::new(
        config,
        scraper,
        Store::in_memory().await.unwrap(),
        Arc::new(SystemClock),
    )
    .with_search(search);
    let (jobs, stop) = (state.jobs.clone(), state.shutdown.clone());
    tokio::spawn(async move { jobs.run(webhooks, stop).await });
    as_client(router(state))
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(key) = key {
        req = req.header("authorization", format!("Bearer {key}"));
    }
    let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
    let response = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, headers, bytes.to_vec())
}

#[tokio::test]
async fn media_is_stored_for_its_owner_and_served_through_urls_that_expire_in_an_hour() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    let before = time::OffsetDateTime::now_utc().unix_timestamp();
    let (status, _, body) = send(
        &app,
        "POST",
        "/v2/scrape",
        Some("fc-alice"),
        Some(json!({"url": "https://www.youtube.com/watch?v=x", "formats": ["audio", {"type": "video"}]})),
    )
    .await;
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_conforms("POST", "/scrape", 200, &body);
    for (field, content_type, bytes) in [
        ("audio", "audio/mpeg", &b"mp3 bytes"[..]),
        ("video", "video/mp4", b"mp4 bytes"),
    ] {
        let url = url::Url::parse(body["data"][field].as_str().unwrap()).unwrap();
        let expires: i64 = url
            .query_pairs()
            .find(|(k, _)| k == "expires")
            .unwrap()
            .1
            .parse()
            .unwrap();
        assert!((3600..3620).contains(&(expires - before)), "{expires}");
        let (path, query) = (url.path().to_owned(), url.query().unwrap().to_owned());
        // Anyone with the URL, or the owner's key; nobody else.
        let (status, headers, got) =
            send(&app, "GET", &format!("{path}?{query}"), None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(got, bytes);
        assert_eq!(headers["content-type"], content_type);
        assert_eq!(headers["content-length"], bytes.len().to_string());
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers["content-security-policy"], "sandbox");
        let (status, _, _) = send(&app, "GET", &path, Some("fc-alice"), None).await;
        assert_eq!(status, StatusCode::OK);
        for (path, key) in [
            (path.clone(), Some("fc-bob")),
            (path.clone(), None),
            (format!("{path}?expires={}&signature=00", expires), None),
            (
                format!("{path}?{}", query.replace("expires=", "expires=9")),
                None,
            ),
        ] {
            let (status, _, _) = send(&app, "GET", &path, key, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
    }
    // The staging copies are gone; exactly the two artifacts remain.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn media_links_are_kept_with_the_scrape() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    let request =
        json!({"url": "https://www.youtube.com/watch?v=x", "formats": ["audio", "video"]});
    let (status, _, body) = send(&app, "POST", "/v2/scrape", Some("fc-alice"), Some(request)).await;
    let scraped: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, StatusCode::OK, "{scraped}");
    let job = format!(
        "/v2/scrape/{}",
        scraped["data"]["metadata"]["scrapeId"].as_str().unwrap()
    );
    let (status, _, body) = send(&app, "GET", &job, Some("fc-alice"), None).await;
    let kept: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_conforms("GET", "/scrape/{jobId}", 200, &kept);
    for field in ["audio", "video"] {
        let link = kept["data"][field].as_str().unwrap();
        assert_eq!(link, scraped["data"][field].as_str().unwrap());
        // The kept link still opens the file.
        let url = url::Url::parse(link).unwrap();
        let path = format!("{}?{}", url.path(), url.query().unwrap());
        assert_eq!(send(&app, "GET", &path, None, None).await.0, StatusCode::OK);
    }
    let (status, _, _) = send(&app, "GET", &job, Some("fc-bob"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn media_formats_reach_search_results() {
    let dir = tempfile::tempdir().unwrap();
    let site = fc_testkit::FixtureServer::start(Router::new()).await;
    let page = site.url("/watch").to_string();
    let provider = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/search"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
            json!({"results": [{"url": page, "title": "A talk", "content": "Snippet."}]}),
        ))
        .mount(&provider)
        .await;
    let app = app_for(dir.path(), &[site.port()], Some(provider.uri())).await;
    let request = json!({"query": "q", "highlights": false,
        "scrapeOptions": {"formats": ["audio", {"type": "video"}]}});
    let (status, _, body) = send(&app, "POST", "/v2/search", Some("fc-alice"), Some(request)).await;
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_conforms("POST", "/search", 200, &body);
    let result = &body["data"]["web"][0];
    for (field, bytes) in [("audio", &b"mp3 bytes"[..]), ("video", b"mp4 bytes")] {
        let url = url::Url::parse(result[field].as_str().unwrap()).unwrap();
        // The files belong to whoever searched.
        let (status, _, got) = send(&app, "GET", url.path(), Some("fc-alice"), None).await;
        assert_eq!(
            (status, got.as_slice()),
            (StatusCode::OK, bytes),
            "{result}"
        );
        let (status, _, _) = send(&app, "GET", url.path(), Some("fc-bob"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    // Media alone never fetches the page.
    assert_eq!(site.hits("/watch"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_job_extracts_media_for_the_principal_that_started_it() {
    let dir = tempfile::tempdir().unwrap();
    let site = fc_testkit::FixtureServer::start(Router::new()).await;
    let app = app_for(dir.path(), &[site.port()], None).await;
    let page = site.url("/watch").to_string();
    let (status, _, body) = send(
        &app,
        "POST",
        "/v2/batch/scrape",
        Some("fc-alice"),
        Some(json!({"urls": [page], "formats": ["audio"]})),
    )
    .await;
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let job = format!("/v2/batch/scrape/{}", body["id"].as_str().unwrap());
    let mut done = Value::Null;
    for _ in 0..400 {
        let (_, _, body) = send(&app, "GET", &job, Some("fc-alice"), None).await;
        done = serde_json::from_slice(&body).unwrap();
        if done["status"] != "scraping" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(done["status"], "completed", "{done}");
    assert_conforms("GET", "/batch/scrape/{id}", 200, &done);
    let url = url::Url::parse(done["data"][0]["audio"].as_str().unwrap()).unwrap();
    assert!(done["data"][0].get("video").is_none());
    // Media alone never fetches the page.
    assert_eq!(site.hits("/watch"), 0);
    // The file belongs to the job's principal, not to whoever runs jobs.
    for (key, expected) in [
        (Some("fc-alice"), StatusCode::OK),
        (Some("fc-bob"), StatusCode::NOT_FOUND),
        (None, StatusCode::NOT_FOUND),
    ] {
        let (status, _, got) = send(&app, "GET", url.path(), key, None).await;
        assert_eq!(status, expected, "{key:?}");
        assert_eq!(got == b"mp3 bytes", expected == StatusCode::OK);
    }
}

#[tokio::test]
async fn zero_data_retention_refuses_media_before_any_work() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    let url = "https://www.youtube.com/watch?v=x";
    for (path, body) in [
        (
            "/v2/scrape",
            json!({"url": url, "formats": ["audio"], "zeroDataRetention": true}),
        ),
        (
            "/v2/batch/scrape",
            json!({"urls": [url], "formats": ["video"], "zeroDataRetention": true}),
        ),
        (
            "/v2/crawl",
            json!({"url": url, "scrapeOptions": {"formats": ["video"]}, "zeroDataRetention": true}),
        ),
    ] {
        let (status, _, body) = send(&app, "POST", path, Some("fc-alice"), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["code"], "BAD_REQUEST");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("zeroDataRetention")
        );
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
