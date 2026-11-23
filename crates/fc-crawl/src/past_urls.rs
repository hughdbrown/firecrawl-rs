//! SQLite adapter for map's principal-scoped URL inventory.

use std::sync::Arc;
use std::time::Duration;

use fc_core::{Clock, FcError, FcResult, PrincipalId};
use fc_store::{KnownUrl, Store};
use url::Url;

use crate::identity::{fetch_url, is_http, strip_www};
use crate::map::{MapLink, PastUrlStore};

/// Durable URL metadata, with its own retention and per-principal capacity.
#[derive(Debug, Clone)]
pub struct StoredPastUrls {
    store: Store,
    clock: Arc<dyn Clock>,
    ttl: Duration,
    max_entries: usize,
}

impl StoredPastUrls {
    #[must_use]
    pub fn new(store: Store, clock: Arc<dyn Clock>, ttl: Duration, max_entries: usize) -> Self {
        Self {
            store,
            clock,
            ttl,
            max_entries,
        }
    }
}

fn error(_: fc_store::StoreError) -> FcError {
    // Database diagnostics can contain URL content. Do not expose them through the API.
    FcError::internal("Could not access URL history")
}

#[async_trait::async_trait]
impl PastUrlStore for StoredPastUrls {
    async fn past_urls(
        &self,
        principal: &PrincipalId,
        site: &Url,
        limit: usize,
    ) -> FcResult<Vec<MapLink>> {
        let host = strip_www(site.host_str().unwrap_or_default());
        let domain = psl::domain_str(host).unwrap_or(host);
        let links = self
            .store
            .known_urls(
                principal,
                domain,
                site.port().unwrap_or(0),
                self.clock.now_utc(),
                limit.min(self.max_entries),
            )
            .await
            .map_err(error)?;
        Ok(links
            .into_iter()
            .map(|link| MapLink {
                url: link.url,
                title: link.title,
                description: link.description,
            })
            .collect())
    }

    async fn record(&self, principal: &PrincipalId, links: &[MapLink]) -> FcResult<()> {
        let links: Vec<_> = links
            .iter()
            .filter_map(|link| {
                let url = fetch_url(&Url::parse(&link.url).ok()?);
                if !is_http(&url) || !url.username().is_empty() || url.password().is_some() {
                    return None;
                }
                Some(KnownUrl {
                    host: url.host_str()?.into(),
                    port: url.port().unwrap_or(0),
                    url: url.into(),
                    title: link.title.clone(),
                    description: link.description.clone(),
                })
            })
            .collect();
        let now = self.clock.now_utc();
        let ttl = time::Duration::try_from(self.ttl).unwrap_or(time::Duration::MAX);
        self.store
            .remember_urls(
                principal,
                &links,
                now,
                now.saturating_add(ttl),
                self.max_entries,
            )
            .await
            .map_err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};
    use time::OffsetDateTime;

    #[derive(Debug)]
    struct TestClock(AtomicI64);
    #[async_trait::async_trait]
    impl Clock for TestClock {
        fn now_utc(&self) -> OffsetDateTime {
            OffsetDateTime::from_unix_timestamp(self.0.load(Ordering::SeqCst)).unwrap()
        }
        fn instant(&self) -> tokio::time::Instant {
            tokio::time::Instant::now()
        }
        async fn sleep(&self, _: Duration) {
            panic!("history must not sleep")
        }
    }

    #[tokio::test]
    async fn history_survives_restart_isolates_owners_and_expires_on_the_clock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let clock = Arc::new(TestClock(AtomicI64::new(100)));
        let alice = PrincipalId::new("alice");
        let site = Url::parse("https://example.com/").unwrap();
        {
            let history = StoredPastUrls::new(
                Store::open_path(&path).await.unwrap(),
                clock.clone(),
                Duration::from_secs(10),
                100,
            );
            history
                .record(
                    &alice,
                    &[
                        MapLink::new("https://example.com/1#fragment"),
                        MapLink::new("https://sub.example.com/2"),
                        MapLink::new("https://notexample.com/3"),
                        MapLink::new("https://example.com:8443/4"),
                        MapLink::new("https://u:secret@example.com/private"),
                    ],
                )
                .await
                .unwrap();
        }
        let store = Store::open_path(&path).await.unwrap();
        let history =
            StoredPastUrls::new(store.clone(), clock.clone(), Duration::from_secs(10), 100);
        let links = history.past_urls(&alice, &site, 100).await.unwrap();
        assert_eq!(
            links.iter().map(|l| l.url.as_str()).collect::<Vec<_>>(),
            ["https://example.com/1", "https://sub.example.com/2"]
        );
        assert!(
            history
                .past_urls(&PrincipalId::new("bob"), &site, 100)
                .await
                .unwrap()
                .is_empty()
        );
        clock.0.store(109, Ordering::SeqCst);
        assert_eq!(history.past_urls(&alice, &site, 1).await.unwrap().len(), 1);
        clock.0.store(110, Ordering::SeqCst);
        assert!(
            history
                .past_urls(&alice, &site, 100)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.purge_expired_urls(clock.now_utc()).await.unwrap(), 4);
    }

    #[tokio::test]
    async fn history_is_bounded_updates_metadata_and_treats_sql_wildcards_literally() {
        let store = Store::in_memory().await.unwrap();
        let clock = Arc::new(TestClock(AtomicI64::new(100)));
        let history = StoredPastUrls::new(store, clock, Duration::from_secs(10), 2);
        let alice = PrincipalId::new("alice");
        let bob = PrincipalId::new("bob");
        let site = Url::parse("https://a_b.example/").unwrap();
        history
            .record(&alice, &[MapLink::new("https://axb.example/not-a-match")])
            .await
            .unwrap();
        assert!(
            history
                .past_urls(&alice, &site, 10)
                .await
                .unwrap()
                .is_empty()
        );
        history
            .record(&bob, &[MapLink::new("https://a_b.example/bob")])
            .await
            .unwrap();
        history
            .record(
                &alice,
                &[
                    MapLink::new("https://a_b.example/1"),
                    MapLink::new("https://a_b.example/2"),
                ],
            )
            .await
            .unwrap();
        history
            .record(
                &alice,
                &[MapLink {
                    url: "https://a_b.example/2".into(),
                    title: Some("Two".into()),
                    description: None,
                }],
            )
            .await
            .unwrap();
        let links = history.past_urls(&alice, &site, 100).await.unwrap();
        assert_eq!(links.len(), 2);
        assert!(links[0].url.ends_with("/1"));
        assert_eq!(links[1].title.as_deref(), Some("Two"));
        assert_eq!(history.past_urls(&bob, &site, 10).await.unwrap().len(), 1);
    }
}
