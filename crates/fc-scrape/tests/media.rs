//! The `audio` and `video` formats in the scrape pipeline, with a scripted extractor
//! (`fc-media/tests/containers.rs` runs the real one).
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use fc_core::scrape::{Document, ScrapeRequest};
use fc_core::{ErrorCode, FcError, FcResult};
use fc_media::{MediaExtractor, MediaFile, MediaInfo, MediaOutput, MediaRequest};
use fc_net::{RobotsCache, SystemLookup, TargetFetcher};
use fc_scrape::{Scraper, StoredSourceCache};
use fc_store::Store;
use fc_testkit::{FixtureServer, test_config};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Default)]
struct Scripted {
    fail: Option<FcError>,
    seen: Mutex<Vec<MediaRequest>>,
}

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
        self.seen.lock().unwrap().push(request.clone());
        if let Some(e) = &self.fail {
            return Err(e.clone());
        }
        Ok(MediaOutput {
            audio: request.audio.then(|| media_file("audio/mpeg", b"mp3")),
            video: request.video.then(|| media_file("video/webm", b"webm")),
            info: MediaInfo {
                title: Some("Clip".into()),
                description: None,
            },
            warnings: vec!["careful".into()],
        })
    }

    async fn availability(&self) -> Result<String, String> {
        Ok("scripted".into())
    }
}

async fn site() -> FixtureServer {
    let page = "<html><head><title>Page</title></head><body><main><h1>Page</h1><p>Text.</p></main></body></html>";
    FixtureServer::start(Router::new().route(
        "/watch",
        get(move || async move { axum::response::Html(page) }),
    ))
    .await
}

fn scraper(site: &FixtureServer) -> Scraper {
    let config = test_config(&[site.port()]);
    let fetcher = TargetFetcher::new(&config, Arc::new(SystemLookup)).unwrap();
    let robots = RobotsCache::new(fetcher.clone(), Duration::from_secs(60));
    Scraper::new(Arc::new(config), fetcher, robots, None)
}

fn request(site: &FixtureServer, options: Value) -> ScrapeRequest {
    let mut body = options;
    body["url"] = json!(site.url("/watch").as_str());
    fc_wire::parse_scrape_request(&body).unwrap()
}

async fn scrape(scraper: &Scraper, req: &ScrapeRequest) -> FcResult<Document> {
    scraper.scrape(req, &CancellationToken::new()).await
}

#[tokio::test]
async fn media_alone_skips_the_page_and_media_with_formats_keeps_it() {
    let s = site().await;
    let media = Arc::new(Scripted::default());
    let scraper = scraper(&s).with_media(media.clone());
    let doc = scrape(
        &scraper,
        &request(&s, json!({"formats": ["audio", "video"]})),
    )
    .await
    .unwrap();
    // Without an artifact store (the CLI) files come back inline.
    assert_eq!(doc.audio.as_deref(), Some("data:audio/mpeg;base64,bXAz"));
    assert_eq!(
        doc.video.as_deref(),
        Some("data:video/webm;base64,d2VibQ==")
    );
    assert_eq!(doc.metadata.title.as_deref(), Some("Clip"));
    assert_eq!(doc.warnings, ["careful"]);
    assert_eq!(s.hits("/watch"), 0);

    let doc = scrape(
        &scraper,
        &request(
            &s,
            json!({"formats": ["markdown", {"type": "audio"}], "timeout": 5000}),
        ),
    )
    .await
    .unwrap();
    assert!(doc.markdown.unwrap().contains("# Page"));
    assert!(doc.audio.is_some() && doc.video.is_none());
    assert_eq!(doc.metadata.title.as_deref(), Some("Page"));
    assert_eq!(s.hits("/watch"), 1);
    let seen = media.seen.lock().unwrap();
    assert!(seen[0].audio && seen[0].video);
    assert!(seen[1].audio && !seen[1].video);
    // The request's timeout bounds the extraction.
    assert!(seen[1].deadline <= tokio::time::Instant::now() + Duration::from_secs(5));
}

#[tokio::test]
async fn extraction_errors_are_the_request_errors() {
    let s = site().await;
    for code in [
        ErrorCode::UrlBlocked,
        ErrorCode::UnsupportedSite,
        ErrorCode::PayloadTooLarge,
        ErrorCode::RequestTimeout,
        ErrorCode::BadGateway,
    ] {
        let scraper = scraper(&s).with_media(Arc::new(Scripted {
            fail: Some(FcError::new(code, "no")),
            ..Scripted::default()
        }));
        for formats in [json!(["audio"]), json!(["markdown", "video"])] {
            let err = scrape(&scraper, &request(&s, json!({"formats": formats})))
                .await
                .unwrap_err();
            assert_eq!(err.code, code);
        }
    }
    // With no extractor at all it is the documented isolation error.
    let err = scrape(&scraper(&s), &request(&s, json!({"formats": ["video"]})))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::BrowserEgressUnavailable);
}

#[tokio::test]
async fn zero_data_retention_and_cache_rules() {
    let s = site().await;
    let media = Arc::new(Scripted::default());
    let cache = Arc::new(StoredSourceCache::new(
        Store::in_memory().await.unwrap(),
        16,
        16,
    ));
    let scraper = scraper(&s)
        .with_media(media.clone())
        .with_source_cache(cache);
    for formats in [json!(["audio"]), json!(["markdown", "video"])] {
        let req = request(&s, json!({"formats": formats, "zeroDataRetention": true}));
        let err = scrape(&scraper, &req).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);
        assert!(err.message.contains("zeroDataRetention"));
    }
    assert!(media.seen.lock().unwrap().is_empty());
    assert_eq!(s.hits("/watch"), 0);
    // Signed URLs expire, so a media request is never answered from the cache.
    let req = request(&s, json!({"formats": ["markdown", "audio"]}));
    for _ in 0..2 {
        let doc = scrape(&scraper, &req).await.unwrap();
        assert_eq!(doc.metadata.cache_state, Some("miss"));
        assert!(doc.audio.is_some());
    }
    assert_eq!(s.hits("/watch"), 2);
    let lockdown = request(&s, json!({"formats": ["audio"], "lockdown": true}));
    let err = scrape(&scraper, &lockdown).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::LockdownCacheMiss);
    assert_eq!(media.seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn caller_headers_are_not_forwarded_and_that_is_said() {
    let s = site().await;
    let scraper = scraper(&s).with_media(Arc::new(Scripted::default()));
    let req = request(
        &s,
        json!({"formats": ["audio"], "headers": {"Cookie": "secret=1"}}),
    );
    let doc = scrape(&scraper, &req).await.unwrap();
    assert!(doc.warnings.iter().any(|w| w.contains("headers")));
}
