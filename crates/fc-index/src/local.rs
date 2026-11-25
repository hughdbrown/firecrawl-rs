//! The local full-text index: pages of opted-in sites that a principal crawled.
//!
//! Every document belongs to the principal that crawled it and is only ever returned to that
//! principal. Documents expire; writes go through one background thread, which holds the
//! index's write lock only while it has pages to write, so several processes (a `serve` and an
//! `mcp` beside it) can share one directory.

use std::collections::HashSet;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fc_core::config_indexes::{LocalIndexConfig, LocalSourceConfig, LocalSourceKind};
use fc_core::index::IndexedPage;
use fc_core::{Clock, FcError, FcResult, PrincipalId};
use tantivy::collector::TopDocs;
use tantivy::directory::MmapDirectory;
use tantivy::query::{BooleanQuery, BoostQuery, Occur, Query, RangeQuery, TermQuery};
use tantivy::schema::{
    FAST, Field, INDEXED, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing,
    TextOptions, Value as _,
};
use tantivy::{Index, IndexReader, IndexWriter, TantivyDocument, Term, doc};
use url::Url;

use crate::rank::{prefix, tokens};

const WRITER_BYTES: usize = 20_000_000;
const QUEUE: usize = 256;
const COMMIT_AFTER: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy)]
struct Fields {
    key: Field,
    principal: Field,
    kind: Field,
    source: Field,
    host: Field,
    jurisdiction: Field,
    skill: Field,
    url: Field,
    title: Field,
    body: Field,
    crawled: Field,
}

enum Message {
    Page(Box<TantivyDocument>, Term),
    Flush(SyncSender<()>),
}

/// Handle to the local index. Cheap to clone.
#[derive(Clone)]
pub struct LocalIndex {
    inner: Arc<Inner>,
}

struct Inner {
    config: LocalIndexConfig,
    clock: Arc<dyn Clock>,
    fields: Fields,
    reader: IndexReader,
    queue: Mutex<Option<SyncSender<Message>>>,
    writer: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for LocalIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalIndex")
            .field("dir", &self.inner.config.dir)
            .finish_non_exhaustive()
    }
}

/// What to look for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalQuery<'a> {
    pub(crate) text: &'a str,
    pub(crate) kind: LocalSourceKind,
    pub(crate) sources: Option<&'a [String]>,
    pub(crate) host: Option<&'a str>,
    pub(crate) jurisdiction: Option<&'a str>,
    pub(crate) skills_only: bool,
    pub(crate) limit: usize,
}

/// A matching page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalHit {
    pub(crate) url: String,
    pub(crate) title: Option<String>,
    pub(crate) body: String,
    pub(crate) jurisdiction: Option<String>,
    /// Unix milliseconds.
    pub(crate) crawled_ms: i64,
}

fn kind_str(kind: LocalSourceKind) -> &'static str {
    match kind {
        LocalSourceKind::Developer => "developer",
        LocalSourceKind::Gov => "gov",
    }
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let text = TextOptions::default().set_stored().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("default")
            .set_index_option(IndexRecordOption::WithFreqs),
    );
    let fields = Fields {
        key: b.add_text_field("key", STRING),
        principal: b.add_text_field("principal", STRING),
        kind: b.add_text_field("kind", STRING),
        source: b.add_text_field("source", STRING),
        host: b.add_text_field("host", STRING),
        jurisdiction: b.add_text_field("jurisdiction", STRING | STORED),
        skill: b.add_text_field("skill", STRING),
        url: b.add_text_field("url", STRING | STORED),
        title: b.add_text_field("title", text.clone()),
        body: b.add_text_field("body", text),
        crawled: b.add_i64_field("crawled", INDEXED | FAST | STORED),
    };
    (b.build(), fields)
}

impl LocalIndex {
    /// Open the configured index, or `None` when there is none.
    ///
    /// # Errors
    /// The directory can't be created, opened or locked.
    pub fn open(config: &LocalIndexConfig, clock: Arc<dyn Clock>) -> FcResult<Option<Self>> {
        if config.dir.is_empty() {
            return Ok(None);
        }
        let fail = |what: &str, e: &dyn std::fmt::Display| {
            FcError::internal(format!("local index ({}): {what}: {e}", config.dir))
        };
        std::fs::create_dir_all(Path::new(&config.dir)).map_err(|e| fail("directory", &e))?;
        let (schema, fields) = schema();
        let directory = MmapDirectory::open(&config.dir).map_err(|e| fail("open", &e))?;
        let index = Index::open_or_create(directory, schema).map_err(|e| fail("open", &e))?;
        let reader = index.reader().map_err(|e| fail("reader", &e))?;
        let (tx, rx) = sync_channel(QUEUE);
        let retention = retention_ms(config);
        let (thread_clock, crawled) = (clock.clone(), fields.crawled);
        let handle = std::thread::Builder::new()
            .name("fc-index-writer".into())
            .spawn(move || write_loop(&index, &rx, &thread_clock, retention, crawled))
            .map_err(|e| fail("writer thread", &e))?;
        Ok(Some(Self {
            inner: Arc::new(Inner {
                config: config.clone(),
                clock,
                fields,
                reader,
                queue: Mutex::new(Some(tx)),
                writer: Mutex::new(Some(handle)),
            }),
        }))
    }

    fn source_of(&self, url: &Url) -> Option<&LocalSourceConfig> {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let host = url.host_str()?;
        self.inner.config.sources.iter().find(|s| {
            s.hosts.iter().any(|h| h.eq_ignore_ascii_case(host))
                && (s.path_prefixes.is_empty()
                    || s.path_prefixes.iter().any(|p| url.path().starts_with(p)))
        })
    }

    pub(crate) fn wants(&self, url: &str) -> bool {
        Url::parse(url).is_ok_and(|u| self.source_of(&u).is_some())
    }

    pub(crate) fn has_source(&self, id: &str, kind: LocalSourceKind) -> bool {
        self.inner
            .config
            .sources
            .iter()
            .any(|s| s.id == id && s.kind == kind)
    }

    /// Queue a page. A full queue drops it: indexing never slows a crawl down.
    pub(crate) fn offer(&self, p: &PrincipalId, page: IndexedPage<'_>) {
        let Ok(mut url) = Url::parse(page.url) else {
            return;
        };
        let Some(source) = self.source_of(&url) else {
            return;
        };
        if page.markdown.trim().is_empty() {
            return;
        }
        url.set_fragment(None);
        let f = self.inner.fields;
        let key = format!("{}\n{url}", p.as_str());
        let is_skill = url.path().ends_with("/SKILL.md");
        let document = doc!(
            f.key => key.clone(),
            f.principal => p.as_str(),
            f.kind => kind_str(source.kind),
            f.source => source.id.clone(),
            f.host => url.host_str().unwrap_or_default(),
            f.jurisdiction => source.jurisdiction.clone(),
            f.skill => if is_skill { "yes" } else { "no" },
            f.url => url.as_str(),
            f.title => page.title.unwrap_or_default(),
            f.body => prefix(page.markdown, self.inner.config.max_page_bytes),
            f.crawled => now_ms(&self.inner.clock),
        );
        let message = Message::Page(Box::new(document), Term::from_field_text(f.key, &key));
        if let Ok(queue) = self.inner.queue.lock()
            && let Some(tx) = queue.as_ref()
            && tx.try_send(message).is_err()
        {
            tracing::warn!("local index queue is full; a page was not indexed");
        }
    }

    /// Wait until everything queued so far is searchable.
    pub fn flush(&self) {
        let (tx, rx) = sync_channel(1);
        let sent = self.inner.queue.lock().is_ok_and(|q| {
            q.as_ref()
                .is_some_and(|q| q.send(Message::Flush(tx)).is_ok())
        });
        if sent {
            let _ = rx.recv_timeout(Duration::from_secs(30));
        }
        if let Err(e) = self.inner.reader.reload() {
            tracing::warn!(error = %e, "reloading the local index");
        }
    }

    pub(crate) fn search(&self, p: &PrincipalId, q: &LocalQuery<'_>) -> Vec<LocalHit> {
        match self.try_search(p, q) {
            Ok(hits) => hits,
            Err(e) => {
                tracing::warn!(error = %e, "local index search");
                Vec::new()
            }
        }
    }

    fn try_search(
        &self,
        p: &PrincipalId,
        q: &LocalQuery<'_>,
    ) -> Result<Vec<LocalHit>, tantivy::TantivyError> {
        let f = self.inner.fields;
        let exact = |field, value: &str| -> Box<dyn Query> {
            Box::new(TermQuery::new(
                Term::from_field_text(field, value),
                IndexRecordOption::Basic,
            ))
        };
        let words: HashSet<String> = words(q.text).into_iter().take(32).collect();
        if words.is_empty() || q.limit == 0 {
            return Ok(Vec::new());
        }
        let mut text: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for w in &words {
            for (field, boost) in [(f.title, 2.0), (f.body, 1.0)] {
                let term = TermQuery::new(
                    Term::from_field_text(field, w),
                    IndexRecordOption::WithFreqs,
                );
                text.push((
                    Occur::Should,
                    Box::new(BoostQuery::new(Box::new(term), boost)),
                ));
            }
        }
        let cutoff = now_ms(&self.inner.clock) - retention_ms(&self.inner.config);
        let mut all: Vec<(Occur, Box<dyn Query>)> = vec![
            (Occur::Must, Box::new(BooleanQuery::new(text))),
            (Occur::Must, exact(f.principal, p.as_str())),
            (Occur::Must, exact(f.kind, kind_str(q.kind))),
            (
                Occur::Must,
                Box::new(RangeQuery::new(
                    std::ops::Bound::Excluded(Term::from_field_i64(f.crawled, cutoff)),
                    std::ops::Bound::Unbounded,
                )),
            ),
        ];
        if let Some(sources) = q.sources {
            let any = sources
                .iter()
                .map(|s| (Occur::Should, exact(f.source, s)))
                .collect();
            all.push((Occur::Must, Box::new(BooleanQuery::new(any))));
        }
        if let Some(h) = q.host {
            all.push((Occur::Must, exact(f.host, h)));
        }
        if let Some(j) = q.jurisdiction {
            all.push((Occur::Must, exact(f.jurisdiction, j)));
        }
        if q.skills_only {
            all.push((Occur::Must, exact(f.skill, "yes")));
        }
        let searcher = self.inner.reader.searcher();
        let top = searcher.search(
            &BooleanQuery::new(all),
            &TopDocs::with_limit(q.limit).order_by_score(),
        )?;
        let mut hits = Vec::new();
        for (_, address) in top {
            let d: TantivyDocument = searcher.doc(address)?;
            let get = |field| {
                d.get_first(field)
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            hits.push(LocalHit {
                url: get(f.url).unwrap_or_default(),
                title: get(f.title),
                body: get(f.body).unwrap_or_default(),
                jurisdiction: get(f.jurisdiction),
                crawled_ms: d.get_first(f.crawled).and_then(|v| v.as_i64()).unwrap_or(0),
            });
        }
        Ok(hits)
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Closing the queue ends the writer thread, which commits what is left.
        if let Ok(mut q) = self.queue.lock() {
            q.take();
        }
        if let Ok(mut w) = self.writer.lock()
            && let Some(handle) = w.take()
        {
            let _ = handle.join();
        }
    }
}

/// Lowercase words as tantivy's default tokenizer produces them, minus stop words.
fn words(text: &str) -> Vec<String> {
    let keep: HashSet<String> = tokens(text).into_iter().collect();
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && w.len() <= 40)
        .map(str::to_lowercase)
        .filter(|w| keep.iter().any(|k| w.starts_with(k.as_str())))
        .collect()
}

fn now_ms(clock: &Arc<dyn Clock>) -> i64 {
    i64::try_from(clock.now_utc().unix_timestamp_nanos() / 1_000_000).unwrap_or(i64::MAX)
}

fn retention_ms(config: &LocalIndexConfig) -> i64 {
    i64::try_from(config.retention_hours.saturating_mul(3_600_000)).unwrap_or(i64::MAX / 2)
}

/// Wait this long for another process to finish writing before dropping a page.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// The index's writer, waiting out another process that holds the write lock.
fn open_writer(index: &Index) -> Option<IndexWriter> {
    let started = std::time::Instant::now();
    loop {
        match index.writer_with_num_threads(1, WRITER_BYTES) {
            Ok(writer) => return Some(writer),
            Err(tantivy::TantivyError::LockFailure(..)) if started.elapsed() < LOCK_WAIT => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                tracing::warn!(error = %e, "opening the local index for writing");
                return None;
            }
        }
    }
}

fn write_loop(
    index: &Index,
    queue: &Receiver<Message>,
    clock: &Arc<dyn Clock>,
    retention: i64,
    crawled: Field,
) {
    // Held from the first queued page to the commit that follows it.
    let mut writer: Option<IndexWriter> = None;
    loop {
        let message = if writer.is_some() {
            match queue.recv_timeout(COMMIT_AFTER) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match queue.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            }
        };
        match message {
            Some(Message::Page(document, key)) => {
                if writer.is_none() {
                    writer = open_writer(index);
                }
                let Some(open) = &writer else {
                    tracing::warn!("a page was not indexed");
                    continue;
                };
                open.delete_term(key);
                if let Err(e) = open.add_document(*document) {
                    tracing::warn!(error = %e, "indexing a page");
                }
            }
            Some(Message::Flush(done)) => {
                // Also without pages, so that expired ones are deleted.
                if let Some(mut open) = writer.take().or_else(|| open_writer(index)) {
                    commit(&mut open, clock, retention, crawled);
                }
                let _ = done.send(());
            }
            None => {
                if let Some(mut open) = writer.take() {
                    commit(&mut open, clock, retention, crawled);
                }
            }
        }
    }
    if let Some(mut open) = writer.take() {
        commit(&mut open, clock, retention, crawled);
    }
}

fn commit(writer: &mut IndexWriter, clock: &Arc<dyn Clock>, retention: i64, crawled: Field) {
    let expired = RangeQuery::new(
        std::ops::Bound::Unbounded,
        std::ops::Bound::Included(Term::from_field_i64(crawled, now_ms(clock) - retention)),
    );
    if let Err(e) = writer.delete_query(Box::new(expired)) {
        tracing::warn!(error = %e, "expiring indexed pages");
    }
    if let Err(e) = writer.commit() {
        tracing::warn!(error = %e, "committing the local index");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::SystemClock;
    use time::OffsetDateTime;

    #[derive(Debug)]
    struct At(Mutex<OffsetDateTime>);

    #[async_trait::async_trait]
    impl Clock for At {
        fn now_utc(&self) -> OffsetDateTime {
            *self.0.lock().unwrap()
        }
        fn instant(&self) -> tokio::time::Instant {
            tokio::time::Instant::now()
        }
        async fn sleep(&self, d: Duration) {
            tokio::time::sleep(d).await;
        }
    }

    fn config(dir: &Path) -> LocalIndexConfig {
        LocalIndexConfig {
            dir: dir.display().to_string(),
            retention_hours: 1,
            max_page_bytes: 100,
            sources: vec![
                LocalSourceConfig {
                    id: "docs".into(),
                    kind: LocalSourceKind::Developer,
                    hosts: vec!["docs.example".into()],
                    path_prefixes: vec!["/guide".into()],
                    jurisdiction: String::new(),
                },
                LocalSourceConfig {
                    id: "state".into(),
                    kind: LocalSourceKind::Gov,
                    hosts: vec!["law.example".into()],
                    path_prefixes: vec![],
                    jurisdiction: "us-ca".into(),
                },
            ],
        }
    }

    fn page(url: &str) -> IndexedPage<'_> {
        IndexedPage {
            url,
            title: Some("Timeouts"),
            markdown: "How to configure retries.",
        }
    }

    fn query(kind: LocalSourceKind) -> LocalQuery<'static> {
        LocalQuery {
            text: "configure retries",
            kind,
            sources: None,
            host: None,
            jurisdiction: None,
            skills_only: false,
            limit: 10,
        }
    }

    #[test]
    fn only_opted_in_pages_are_indexed_and_each_principal_sees_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let ix = LocalIndex::open(&config(dir.path()), Arc::new(SystemClock))
            .unwrap()
            .unwrap();
        let (alice, bob) = (PrincipalId::new("alice"), PrincipalId::new("bob"));
        for url in [
            "https://docs.example/guide/a#frag",
            "https://docs.example/other",
            "https://evil.example/guide/a",
            "ftp://docs.example/guide/a",
            "not a url",
        ] {
            ix.offer(&alice, page(url));
        }
        ix.offer(&alice, page("https://docs.example/guide/a"));
        ix.offer(&alice, page("https://law.example/code/1"));
        ix.flush();
        let hits = ix.search(&alice, &query(LocalSourceKind::Developer));
        assert_eq!(
            hits.len(),
            1,
            "one page, indexed twice, listed once: {hits:?}"
        );
        assert_eq!(hits[0].url, "https://docs.example/guide/a");
        assert!(
            ix.search(&bob, &query(LocalSourceKind::Developer))
                .is_empty()
        );
        let gov = ix.search(&alice, &query(LocalSourceKind::Gov));
        assert_eq!(gov[0].jurisdiction.as_deref(), Some("us-ca"));
        let mut q = query(LocalSourceKind::Developer);
        let other = ["nope".to_string()];
        q.sources = Some(&other);
        assert!(ix.search(&alice, &q).is_empty());
        q.sources = None;
        q.skills_only = true;
        assert!(ix.search(&alice, &q).is_empty());
    }

    /// A `serve` and an `mcp` process share one index directory.
    #[test]
    fn two_handles_write_to_one_directory() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            LocalIndex::open(&config(dir.path()), Arc::new(SystemClock))
                .unwrap()
                .unwrap()
        };
        let (first, second) = (open(), open());
        let p = PrincipalId::new("alice");
        for round in 0..3 {
            first.offer(&p, page(&format!("https://docs.example/guide/a{round}")));
            second.offer(&p, page(&format!("https://docs.example/guide/b{round}")));
        }
        first.flush();
        second.flush();
        first.flush();
        for handle in [&first, &second] {
            let hits = handle.search(&p, &query(LocalSourceKind::Developer));
            assert_eq!(hits.len(), 6, "{hits:?}");
        }
    }

    #[test]
    fn pages_survive_a_restart_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(At(Mutex::new(OffsetDateTime::now_utc())));
        let p = PrincipalId::new("alice");
        {
            let ix = LocalIndex::open(&config(dir.path()), clock.clone())
                .unwrap()
                .unwrap();
            ix.offer(&p, page("https://docs.example/guide/a"));
            // Dropped without a flush: the writer commits on the way out.
        }
        let ix = LocalIndex::open(&config(dir.path()), clock.clone())
            .unwrap()
            .unwrap();
        assert_eq!(ix.search(&p, &query(LocalSourceKind::Developer)).len(), 1);
        *clock.0.lock().unwrap() += time::Duration::hours(2);
        assert!(ix.search(&p, &query(LocalSourceKind::Developer)).is_empty());
        ix.flush();
        assert_eq!(
            ix.inner.reader.searcher().num_docs(),
            0,
            "expired pages are deleted"
        );
    }

    #[test]
    fn no_directory_means_no_index() {
        let off = LocalIndexConfig::default();
        assert!(
            LocalIndex::open(&off, Arc::new(SystemClock))
                .unwrap()
                .is_none()
        );
    }
}
