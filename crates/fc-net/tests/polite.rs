//! `PoliteClient` against a local mock service.
#![allow(clippy::unwrap_used, reason = "tests fail on setup errors")]

use std::time::{Duration, Instant};

use fc_core::PrincipalId;
use fc_net::{PoliteClient, PoliteSettings, UpstreamError};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn settings() -> PoliteSettings {
    PoliteSettings {
        timeout: Duration::from_secs(2),
        interval: Duration::ZERO,
        concurrency: 4,
        max_bytes: 1024,
        cache_ttl: Duration::from_secs(60),
        cache_entries: 2,
    }
}

fn client(server: &MockServer, s: PoliteSettings) -> PoliteClient {
    PoliteClient::new(&server.uri(), "test/1", s).unwrap()
}

fn p(name: &str) -> PrincipalId {
    PrincipalId::new(name.to_string())
}

#[tokio::test]
async fn responses_are_cached_per_principal() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{\"a\":1}"))
        .expect(2)
        .mount(&server)
        .await;
    let c = client(&server, settings());
    let url = c.url(&["x"]).unwrap();
    for who in ["alice", "alice", "bob"] {
        let r = c.get(&p(who), url.clone()).await.unwrap();
        assert_eq!(r.json().unwrap()["a"], 1);
    }
}

#[tokio::test]
async fn the_cache_is_bounded() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(4)
        .mount(&server)
        .await;
    let c = client(&server, settings());
    for s in ["a", "b", "c", "a"] {
        c.get(&p("x"), c.url(&[s]).unwrap()).await.unwrap();
    }
}

#[tokio::test]
async fn a_rate_limited_service_is_left_alone() {
    let server = MockServer::start().await;
    Mock::given(path("/limited"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
        .expect(1)
        .mount(&server)
        .await;
    let c = client(&server, settings());
    for _ in 0..3 {
        let e = c
            .get(&p("x"), c.url(&["limited"]).unwrap())
            .await
            .unwrap_err();
        assert_eq!(e, UpstreamError::RateLimited);
    }
}

#[tokio::test]
async fn an_exhausted_github_quota_is_a_rate_limit_and_a_plain_403_is_not() {
    let server = MockServer::start().await;
    Mock::given(path("/plain"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    Mock::given(path("/quota"))
        .respond_with(ResponseTemplate::new(403).insert_header("x-ratelimit-remaining", "0"))
        .mount(&server)
        .await;
    let c = client(&server, settings());
    let e = c
        .get(&p("x"), c.url(&["plain"]).unwrap())
        .await
        .unwrap_err();
    assert_eq!(e, UpstreamError::Unauthorized);
    let e = c
        .get(&p("x"), c.url(&["quota"]).unwrap())
        .await
        .unwrap_err();
    assert_eq!(e, UpstreamError::RateLimited);
}

#[tokio::test]
async fn bodies_times_and_failures_are_bounded_and_classified() {
    let server = MockServer::start().await;
    Mock::given(path("/big"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; 4096]))
        .mount(&server)
        .await;
    Mock::given(path("/slow"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(20)))
        .mount(&server)
        .await;
    Mock::given(path("/broken"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let mut s = settings();
    s.timeout = Duration::from_millis(300);
    let c = client(&server, s);
    for (seg, want) in [
        ("big", UpstreamError::TooLarge),
        ("slow", UpstreamError::Timeout),
        ("broken", UpstreamError::Status(500)),
        ("missing", UpstreamError::NotFound),
    ] {
        let e = c.get(&p("x"), c.url(&[seg]).unwrap()).await.unwrap_err();
        assert_eq!(e, want, "{seg}");
    }
    let gone = PoliteClient::new("http://127.0.0.1:1", "t", settings()).unwrap();
    let e = gone
        .get(&p("x"), gone.url(&["x"]).unwrap())
        .await
        .unwrap_err();
    assert_eq!(e, UpstreamError::Unreachable);
}

#[tokio::test]
async fn requests_are_paced() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let mut s = settings();
    s.interval = Duration::from_millis(150);
    let c = client(&server, s);
    let start = Instant::now();
    for seg in ["a", "b", "c"] {
        c.get(&p("x"), c.url(&[seg]).unwrap()).await.unwrap();
    }
    assert!(start.elapsed() >= Duration::from_millis(300));
}

#[tokio::test]
async fn caller_text_stays_in_its_path_segment() {
    let c = PoliteClient::new("http://api.example/base", "t", settings()).unwrap();
    let url = c.url(&["works", "a/../b?x=1#y"]).unwrap();
    assert_eq!(
        url.as_str(),
        "http://api.example/base/works/a%2F..%2Fb%3Fx=1%23y"
    );
    assert!(c.url(&[".."]).is_err());
    assert!(c.url(&[""]).is_err());
    // A request that would leave the configured origin is refused before it is sent.
    let e = c
        .get(&p("x"), "http://169.254.169.254/".parse().unwrap())
        .await
        .unwrap_err();
    assert_eq!(e, UpstreamError::Invalid);
}

#[tokio::test]
async fn redirects_are_followed_only_within_the_configured_origin() {
    let (server, other) = (MockServer::start().await, MockServer::start().await);
    Mock::given(path("/in"))
        .respond_with(ResponseTemplate::new(301).insert_header("location", "/final"))
        .mount(&server)
        .await;
    Mock::given(path("/final"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(path("/out"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/x", other.uri())),
        )
        .mount(&server)
        .await;
    let c = client(&server, settings());
    assert!(c.get(&p("x"), c.url(&["in"]).unwrap()).await.is_ok());
    let e = c.get(&p("x"), c.url(&["out"]).unwrap()).await.unwrap_err();
    assert_eq!(e, UpstreamError::Status(302));
    assert!(other.received_requests().await.unwrap().is_empty());
}
