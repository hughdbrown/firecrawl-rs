//! `POST /v2/search`, its feedback endpoint, and search-engine supplementation of map.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Extension, Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use fc_core::config::Config;
use fc_core::jobs::{MapRequest, SearchRequest, SearchRetention, SearchSource};
use fc_core::scrape::{Document, Format, ScrapeOptions, ScrapeRequest};
use fc_core::search::{SearchHit, SpecializedIndex, SpecializedSearch, Vertical};
use fc_core::{Clock, ErrorCode, FcError, FcResult, JobId, PrincipalId};
use fc_crawl::past_urls::StoredPastUrls;
use fc_crawl::{MapLink, MapSupplement, PastUrlStore};
use fc_scrape::{ScrapeContext, Scraper};
use fc_search::{EngineQuery, RankedHit, SearchEngine, Tbs, WebCategory, check_domains};
use fc_store::{NewFeedback, SearchRecord, Store};
use futures::StreamExt;
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{ApiError, AppState, internal, parse_json};

/// Length of a highlighted description.
const HIGHLIGHT_CHARS: usize = 500;
/// Concurrent cache lookups for highlights.
const HIGHLIGHT_LOOKUPS: usize = 4;
const HIGHLIGHT_DEADLINE: Duration = Duration::from_secs(5);
/// Search-engine results asked for by map.
const MAP_RESULTS: usize = 50;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v2/search", post(search))
        .route("/v2/search/{job_id}/feedback", post(feedback))
}

/// The search pipeline: providers, filtering, optional scraping, highlights, accounting. The
/// REST route is a thin adapter over [`SearchService::run`], so other surfaces can share it.
#[derive(Debug, Clone)]
pub struct SearchService {
    engine: SearchEngine,
    specialized: Arc<dyn SpecializedSearch>,
    config: Arc<Config>,
    scraper: Scraper,
    past_urls: StoredPastUrls,
    store: Store,
    clock: Arc<dyn Clock>,
}

/// A finished search.
#[derive(Debug, Clone)]
pub struct SearchOutcome {
    pub id: JobId,
    /// `web`, `news`, `images`: only the requested groups.
    pub data: Map<String, Value>,
    pub warnings: Vec<String>,
    pub credits_used: usize,
}

impl SearchOutcome {
    /// The wire response.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut body = json!({ "success": true, "data": self.data });
        if !self.warnings.is_empty() {
            body["warning"] = json!(self.warnings.join(" "));
        }
        body["id"] = json!(self.id.to_string());
        body["creditsUsed"] = json!(self.credits_used);
        body
    }
}

/// One result on its way to the response.
struct Item {
    hit: SearchHit,
    category: Option<&'static str>,
    scraped: Option<FcResult<Document>>,
    highlight: Option<String>,
}

impl Item {
    fn new(hit: SearchHit, category: Option<&'static str>) -> Self {
        Self {
            hit,
            category,
            scraped: None,
            highlight: None,
        }
    }
}

struct Group {
    vertical: Vertical,
    items: Vec<Item>,
}

/// A validated request: everything that can be wrong is found before any provider is asked.
struct Prepared {
    queries: Vec<EngineQuery>,
    specialized: Option<SpecializedIndex>,
    scrape: Option<ScrapeOptions>,
    /// Keep nothing about this search.
    private: bool,
    warnings: Vec<String>,
}

impl SearchService {
    pub(crate) fn new(
        config: &Arc<Config>,
        scraper: &Scraper,
        past_urls: &StoredPastUrls,
        store: &Store,
        clock: &Arc<dyn Clock>,
        specialized: Arc<dyn SpecializedSearch>,
    ) -> Self {
        Self {
            engine: SearchEngine::new(Vec::new(), clock.clone()),
            specialized,
            config: config.clone(),
            scraper: scraper.clone(),
            past_urls: past_urls.clone(),
            store: store.clone(),
            clock: clock.clone(),
        }
    }

    /// The engine, for callers that need bare results (map, agents, monitors).
    #[must_use]
    pub fn engine(&self) -> &SearchEngine {
        &self.engine
    }

    /// Run one search for `principal`.
    ///
    /// # Errors
    /// Validation and policy errors, `SERVICE_UNAVAILABLE` when nothing can answer, and the
    /// timeout (408) when the search itself outlasts `timeout`. Pages that can't be scraped
    /// don't fail the search.
    pub async fn run(
        &self,
        principal: &PrincipalId,
        request: &SearchRequest,
        cancel: &CancellationToken,
    ) -> FcResult<SearchOutcome> {
        let deadline = Instant::now() + request.timeout;
        let prepared = self.prepare(request)?;
        let mut warnings = prepared.warnings.clone();
        let searching = self.search_sources(principal, request, &prepared, cancel);
        let mut groups = match tokio::time::timeout_at(deadline, searching).await {
            Ok(result) => {
                let (groups, more) = result?;
                warnings.extend(more);
                groups
            }
            Err(_) => {
                return Err(FcError::new(
                    ErrorCode::RequestTimeout,
                    format!("Search timed out after {} ms", request.timeout.as_millis()),
                ));
            }
        };

        if let Some(options) = &prepared.scrape {
            let failed = self
                .scrape(principal, &mut groups, options, deadline, cancel)
                .await;
            if failed > 0 {
                warnings.push(format!(
                    "{failed} results could not be scraped; see their metadata.error."
                ));
            }
        }
        if request.highlights {
            self.highlight(principal, &mut groups, request, &prepared, deadline, cancel)
                .await;
        }

        let count = |vertical| {
            groups
                .iter()
                .filter(|g| g.vertical == vertical)
                .map(|g| g.items.len())
                .sum::<usize>()
        };
        let record = SearchRecord {
            id: JobId::new(),
            query: request.query.clone(),
            web: count(Vertical::Web),
            news: count(Vertical::News),
            images: count(Vertical::Images),
        };
        if !prepared.private {
            let now = self.clock.now_utc();
            self.store
                .put_search(principal, &record, now, now + self.retention())
                .await
                .map_err(|e| {
                    tracing::error!(error = %e, "storing a search record");
                    FcError::internal("Internal Server Error")
                })?;
        }
        Ok(SearchOutcome {
            id: record.id,
            credits_used: credits(request, &prepared, &groups),
            data: groups
                .into_iter()
                .map(|g| {
                    let items = g.items.into_iter().enumerate();
                    let wire = items.map(|(i, item)| to_wire(g.vertical, i + 1, item));
                    (
                        g.vertical.as_str().to_string(),
                        Value::Array(wire.collect()),
                    )
                })
                .collect(),
            warnings,
        })
    }

    fn retention(&self) -> Duration {
        Duration::from_secs(self.config.storage.job_retention_hours.saturating_mul(3600))
    }

    fn prepare(&self, request: &SearchRequest) -> FcResult<Prepared> {
        let settings = &self.config.search;
        let refused = |what: &str, key: &str| {
            Err(FcError::new(
                ErrorCode::Forbidden,
                format!(
                    "{what} is not enabled on this server; the operator must vouch for the search provider with `search.{key} = true`"
                ),
            ))
        };
        match request.retention {
            SearchRetention::Zero if !settings.zdr_safe => {
                return refused("enterprise: [\"zdr\"]", "zdr_safe");
            }
            SearchRetention::Anonymized if !settings.anon_safe => {
                return refused("enterprise: [\"anon\"]", "anon_safe");
            }
            _ => {}
        }
        let zdr = request.retention != SearchRetention::Standard;
        let scrape = request
            .scrape_options
            .clone()
            .map(|mut options| {
                options.zero_data_retention |= zdr;
                self.scraper.check_options(&options)?;
                Ok::<_, FcError>(options)
            })
            .transpose()?;
        let include_domains = check_domains("includeDomains", &request.include_domains)?;
        let exclude_domains = check_domains("excludeDomains", &request.exclude_domains)?;

        let mut warnings = Vec::new();
        let mut categories = Vec::new();
        let mut specialized = None;
        for name in &request.categories {
            match name.as_str() {
                "research" => categories.push(WebCategory::Research),
                "pdf" => categories.push(WebCategory::Pdf),
                "developer" => specialized = Some(SpecializedIndex::Developer),
                "gov" => specialized = Some(SpecializedIndex::Gov),
                other => {
                    return Err(FcError::bad_request(format!("unknown category `{other}`")));
                }
            }
        }

        let mut queries = Vec::new();
        for source in &request.sources {
            let (vertical, tbs, location) = match source {
                SearchSource::Web { tbs, location } => (
                    Vertical::Web,
                    tbs.as_ref().or(request.tbs.as_ref()),
                    location.as_ref().or(request.location.as_ref()),
                ),
                SearchSource::News => (Vertical::News, None, request.location.as_ref()),
                SearchSource::Images => (Vertical::Images, None, request.location.as_ref()),
            };
            let web = vertical == Vertical::Web;
            queries.push(EngineQuery {
                text: request.query.clone(),
                vertical,
                // Invalid URLs are removed before the limit applies.
                limit: if request.ignore_invalid_urls {
                    request.limit.saturating_mul(2)
                } else {
                    request.limit
                },
                tbs: tbs.map(|t| Tbs::parse(t)).transpose()?.unwrap_or_default(),
                country: request.country.clone(),
                location: location.cloned(),
                safe: request.safe == Some(true),
                include_domains: include_domains.clone(),
                exclude_domains: exclude_domains.clone(),
                categories: if web { categories.clone() } else { Vec::new() },
                primary_only: zdr,
            });
        }
        let has_web = queries.iter().any(|q| q.vertical == Vertical::Web);
        // Validate it even when no source uses it.
        request.tbs.as_deref().map(Tbs::parse).transpose()?;
        if request.tbs.is_some() && !has_web {
            warnings.push("tbs applies to web results only.".to_string());
        }
        if !categories.is_empty() && !has_web {
            warnings.push("categories apply to web results only.".to_string());
        }
        if specialized.is_some() {
            let ignored: Vec<&str> = [
                (
                    "tbs",
                    request.tbs.is_some() || queries.iter().any(|q| q.tbs != Tbs::default()),
                ),
                ("location", request.location.is_some()),
                ("safe", request.safe == Some(true)),
            ]
            .into_iter()
            .filter_map(|(name, set)| set.then_some(name))
            .collect();
            if !ignored.is_empty() {
                warnings.push(format!(
                    "This category takes only the query; not applied: {}.",
                    ignored.join(", ")
                ));
            }
        }
        Ok(Prepared {
            queries,
            specialized,
            private: zdr || scrape.as_ref().is_some_and(|o| o.zero_data_retention),
            scrape,
            warnings,
        })
    }

    async fn search_sources(
        &self,
        principal: &PrincipalId,
        request: &SearchRequest,
        prepared: &Prepared,
        cancel: &CancellationToken,
    ) -> FcResult<(Vec<Group>, Vec<String>)> {
        let running = prepared.queries.iter().map(|query| async move {
            let result = match (prepared.specialized, query.vertical) {
                (Some(index), Vertical::Web) => {
                    self.search_index(principal, query, index, cancel).await
                }
                _ => self
                    .engine
                    .search(query, cancel)
                    .await
                    .map(|r| (r.hits, r.warnings)),
            };
            (query.vertical, result)
        });
        let results = futures::future::join_all(running).await;
        let all_failed = results.iter().all(|(_, r)| r.is_err());
        let (mut groups, mut warnings) = (Vec::new(), Vec::new());
        for (vertical, result) in results {
            let hits = match result {
                Ok((hits, more)) => {
                    warnings.extend(more);
                    hits
                }
                Err(e) if all_failed || e.code == ErrorCode::Conflict => return Err(e),
                Err(e) => {
                    warnings.push(format!(
                        "{} search failed: {}.",
                        vertical.as_str(),
                        e.message
                    ));
                    Vec::new()
                }
            };
            let items = hits
                .into_iter()
                .filter(|h| !request.ignore_invalid_urls || self.scrapable(&h.hit.url).is_ok())
                .take(request.limit)
                .map(|h| Item::new(h.hit, h.category))
                .collect();
            groups.push(Group { vertical, items });
        }
        let mut seen = std::collections::HashSet::new();
        warnings.retain(|w| seen.insert(w.clone()));
        Ok((groups, warnings))
    }

    async fn search_index(
        &self,
        principal: &PrincipalId,
        query: &EngineQuery,
        index: SpecializedIndex,
        cancel: &CancellationToken,
    ) -> FcResult<(Vec<RankedHit>, Vec<String>)> {
        let hits = self
            .specialized
            .search(
                index,
                &query.text,
                query.limit,
                principal,
                query.primary_only,
                cancel,
            )
            .await?;
        let ranked = hits
            .into_iter()
            .filter(|hit| query.allows_domain(&hit.url))
            .map(|hit| RankedHit {
                hit,
                category: Some(index.as_str()),
            })
            .collect();
        Ok((ranked, Vec::new()))
    }

    /// Whether the other endpoints accept this URL.
    fn scrapable(&self, url: &str) -> FcResult<Url> {
        let url = fc_wire::scrape::parse_target_url(Some(url))?;
        self.scraper.fetcher().policy().check_url(&url)?;
        Ok(url)
    }

    /// Scrape web and news results in place. Returns how many failed.
    async fn scrape(
        &self,
        principal: &PrincipalId,
        groups: &mut [Group],
        options: &ScrapeOptions,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> usize {
        let targets: Vec<(usize, usize, String)> = groups
            .iter()
            .enumerate()
            .filter(|(_, g)| g.vertical != Vertical::Images)
            .flat_map(|(g, group)| {
                let items = group.items.iter().enumerate();
                items.map(move |(i, item)| (g, i, item.hit.url.clone()))
            })
            .collect();
        let documents: Vec<(usize, usize, FcResult<Document>)> = futures::stream::iter(targets)
            .map(|(g, i, url)| async move {
                let work = self.scrape_one(principal, &url, options, deadline, cancel);
                let result = tokio::time::timeout_at(deadline, work)
                    .await
                    .unwrap_or_else(|_| {
                        Err(FcError::new(
                            ErrorCode::RequestTimeout,
                            "The search timeout passed before this page was scraped",
                        ))
                    });
                (g, i, result)
            })
            .buffer_unordered(self.config.search.scrape_concurrency.max(1))
            .collect()
            .await;
        let mut failed = 0;
        for (g, i, result) in documents {
            failed += usize::from(result.is_err());
            if let Some(item) = groups.get_mut(g).and_then(|group| group.items.get_mut(i)) {
                item.scraped = Some(result);
            }
        }
        failed
    }

    async fn scrape_one(
        &self,
        principal: &PrincipalId,
        url: &str,
        options: &ScrapeOptions,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> FcResult<Document> {
        let mut options = options.clone();
        options.timeout = options
            .timeout
            .min(deadline.saturating_duration_since(Instant::now()));
        let request = ScrapeRequest {
            url: self.scrapable(url)?,
            options,
        };
        let context = ScrapeContext {
            retain: true,
            ..ScrapeContext::direct(&self.config)
        };
        let document = self
            .scraper
            .scrape_in(&request, principal, &context, cancel)
            .await?;
        self.keep(principal, &request.options, &document).await;
        Ok(document)
    }

    /// Store what a direct scrape would have stored. A storage failure is logged: the caller
    /// still gets the page.
    async fn keep(&self, principal: &PrincipalId, options: &ScrapeOptions, document: &Document) {
        let zdr = options.zero_data_retention;
        let id = document.metadata.scrape_id.as_deref();
        if let Some(id) = id.and_then(|s| s.parse::<JobId>().ok()) {
            let wire = (!zdr).then(|| fc_wire::document_to_wire(document));
            let now = self.clock.now_utc();
            if let Err(e) = self
                .store
                .put_scrape(id, principal, wire.as_ref(), now, now + self.retention())
                .await
            {
                tracing::error!(error = %e, "storing a scraped search result");
            }
        }
        if !zdr
            && options.effective_store_in_cache()
            && (200..300).contains(&document.metadata.status_code)
        {
            let link = MapLink {
                url: document.metadata.url.clone(),
                title: document.metadata.title.clone(),
                description: document.metadata.description.clone(),
            };
            if let Err(e) = self.past_urls.record(principal, &[link]).await {
                tracing::error!(error = %e, "recording a scraped search result");
            }
        }
    }

    /// Replace descriptions with the passages of the page that match the query, where the
    /// page's text is at hand: scraped just now, or in this principal's scrape cache. Nothing
    /// is fetched for a highlight.
    async fn highlight(
        &self,
        principal: &PrincipalId,
        groups: &mut [Group],
        request: &SearchRequest,
        prepared: &Prepared,
        deadline: Instant,
        cancel: &CancellationToken,
    ) {
        let pick = |markdown: &str| {
            Some(fc_extract::highlights(
                markdown,
                &request.query,
                HIGHLIGHT_CHARS,
            ))
            .filter(|h| !h.is_empty())
        };
        let mut lookups = Vec::new();
        for (g, group) in groups.iter_mut().enumerate() {
            if group.vertical == Vertical::Images {
                continue;
            }
            for (i, item) in group.items.iter_mut().enumerate() {
                match &item.scraped {
                    Some(Ok(doc)) => {
                        item.highlight = doc.markdown.as_deref().and_then(pick);
                    }
                    None if !prepared.private => lookups.push((g, i, item.hit.url.clone())),
                    _ => {}
                }
            }
        }
        let deadline = deadline.min(Instant::now() + HIGHLIGHT_DEADLINE);
        let found: Vec<(usize, usize, Option<String>)> = futures::stream::iter(lookups)
            .map(|(g, i, url)| async move {
                let work = self.cached_markdown(principal, &url, cancel);
                let markdown = tokio::time::timeout_at(deadline, work).await.ok().flatten();
                (g, i, markdown)
            })
            .buffer_unordered(HIGHLIGHT_LOOKUPS)
            .collect()
            .await;
        for (g, i, markdown) in found {
            if let Some(item) = groups.get_mut(g).and_then(|group| group.items.get_mut(i)) {
                item.highlight = markdown.as_deref().and_then(pick);
            }
        }
    }

    async fn cached_markdown(
        &self,
        principal: &PrincipalId,
        url: &str,
        cancel: &CancellationToken,
    ) -> Option<String> {
        let url = self.scrapable(url).ok()?;
        // Parsing a document again is too much work for a description.
        if url.path().to_ascii_lowercase().ends_with(".pdf") {
            return None;
        }
        let request = ScrapeRequest {
            url,
            options: ScrapeOptions {
                formats: vec![Format::Markdown],
                // Cache-only: this never connects to the page.
                lockdown: true,
                ..ScrapeOptions::default()
            },
        };
        let context = ScrapeContext {
            check_robots: false,
            ..ScrapeContext::direct(&self.config)
        };
        let document = self
            .scraper
            .scrape_in(&request, principal, &context, cancel);
        document.await.ok()?.markdown
    }
}

impl AppState {
    /// Search with `engine`, also for extract's `enableWebSearch` and, when
    /// `search.map_supplement` is set, to supplement map.
    #[must_use]
    pub fn with_search(mut self, engine: SearchEngine) -> Self {
        if self.config.search.map_supplement {
            let supplement = SearchMapSupplement::new(engine.clone(), &self.config);
            self.mapper = self.mapper.with_supplement(Arc::new(supplement));
        }
        if !engine.providers().is_empty() {
            let pages = crate::web_search::EngineWebSearch(engine.clone());
            self.jobs.set_web_search(Arc::new(pages));
        }
        self.search.engine = engine;
        self
    }

    /// Answer the `developer` and `gov` search categories from `index` instead of the built-in
    /// indexes.
    #[must_use]
    pub fn with_specialized_search(mut self, index: Arc<dyn SpecializedSearch>) -> Self {
        self.search.specialized = index;
        self
    }
}

/// Two per ten results, as documented (ten under end-to-end ZDR, none for `gov`), plus one per
/// scraped page (one per PDF page).
fn credits(request: &SearchRequest, prepared: &Prepared, groups: &[Group]) -> usize {
    let billed: usize = groups
        .iter()
        .filter(|g| {
            !(g.vertical == Vertical::Web && prepared.specialized == Some(SpecializedIndex::Gov))
        })
        .map(|g| g.items.len())
        .sum();
    let per_ten = if request.retention == SearchRetention::Zero {
        10
    } else {
        2
    };
    let pages: usize = groups
        .iter()
        .flat_map(|g| &g.items)
        .filter_map(|item| item.scraped.as_ref()?.as_ref().ok())
        .map(|doc| {
            let pages = doc.metadata.num_pages.and_then(|n| usize::try_from(n).ok());
            pages.unwrap_or(1).max(1)
        })
        .sum();
    billed.div_ceil(10) * per_ten + pages
}

fn to_wire(vertical: Vertical, position: usize, item: Item) -> Value {
    let Item {
        hit,
        category,
        scraped,
        highlight,
    } = item;
    let mut out = Map::new();
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(value) = value {
            out.insert(key.to_string(), value);
        }
    };
    let date = hit
        .published
        .and_then(|at| at.format(&Rfc3339).ok())
        .or(hit.published_text);
    let text = highlight.unwrap_or(hit.snippet);
    put("url", Some(json!(hit.url)));
    put("title", Some(json!(hit.title)));
    match vertical {
        Vertical::News => {
            put("snippet", Some(json!(text)));
            put("date", date.map(Value::String));
            put("imageUrl", hit.image_url.map(Value::String));
        }
        Vertical::Images => {
            put("imageUrl", hit.image_url.map(Value::String));
            put("imageWidth", hit.image_size.map(|(w, _)| json!(w)));
            put("imageHeight", hit.image_size.map(|(_, h)| json!(h)));
        }
        Vertical::Web | Vertical::Science => put("description", Some(json!(text))),
    }
    put("position", Some(json!(position)));
    put("category", category.map(|c| json!(c)));
    match scraped {
        None => {}
        Some(Ok(doc)) => {
            if let Value::Object(fields) = fc_wire::document_to_wire(&doc) {
                for (key, value) in fields {
                    put(&key, Some(value));
                }
            }
        }
        Some(Err(e)) => put(
            "metadata",
            Some(json!({
                "sourceURL": hit.url,
                "url": hit.url,
                "error": format!("{}: {}", e.code.as_str(), e.message),
            })),
        ),
    }
    Value::Object(out)
}

async fn search(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    body: Result<Bytes, BytesRejection>,
) -> Result<axum::Json<Value>, ApiError> {
    let request = fc_wire::parse_search_request(&parse_json(body)?)?;
    if request.tools.is_some() {
        crate::tools::allowed(&state, request.retention == SearchRetention::Zero)?;
    }
    // Only the `alexandria` source: tools, and nothing is searched.
    let mut outcome = if request.sources.is_empty() {
        SearchOutcome {
            id: JobId::new(),
            data: Map::new(),
            warnings: Vec::new(),
            credits_used: 0,
        }
    } else {
        state
            .search
            .run(&principal, &request, &state.shutdown)
            .await?
    };
    if let Some(tools) = crate::tools::search_tools(&state, &request, &outcome.data) {
        outcome.data.insert("tools".into(), tools);
    }
    if request.tools.is_some_and(|t| t.skills) {
        let cards = state
            .tools
            .skills(&principal, &request.query, request.limit);
        outcome.data.insert("skills".into(), json!(cards.await));
    }
    Ok(axum::Json(outcome.to_json()))
}

/// A feedback failure, in the contract's shape.
struct FeedbackError(ApiError, &'static str);

impl IntoResponse for FeedbackError {
    fn into_response(self) -> Response {
        let Self(ApiError(error), feedback_code) = self;
        let mut body = fc_wire::error_body(&error);
        body["feedbackErrorCode"] = json!(feedback_code);
        let mut response = ApiError(error).into_response();
        *response.body_mut() = axum::Json(body).into_response().into_body();
        response.headers_mut().remove("content-length");
        response
    }
}

async fn feedback(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(job_id): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Result<axum::Json<Value>, FeedbackError> {
    let invalid = |e: FcError| FeedbackError(ApiError(e), "INVALID_BODY");
    let id: JobId = job_id.parse().map_err(|_| {
        invalid(FcError::bad_request(
            "Invalid job ID format. Job ID must be a valid UUID.",
        ))
    })?;
    let value = parse_json(body).map_err(|e| FeedbackError(e, "INVALID_BODY"))?;
    let mut submitted = fc_wire::parse_search_feedback(&value).map_err(invalid)?;
    let failed = |e: ApiError| FeedbackError(e, "INTERNAL");
    let now = state.clock.now_utc();
    // Unknown, expired, foreign and zero-data-retention searches look the same.
    let record = state
        .store
        .get_search(id, &principal, now)
        .await
        .map_err(|e| failed(internal("loading a search record", &e)))?
        .ok_or_else(|| FeedbackError(ApiError(FcError::not_found("Search")), "SEARCH_NOT_FOUND"))?;
    // Positions beyond what a group returned are ignored, as documented.
    submitted.valuable_results.retain(|r| {
        let returned = match r.source.as_str() {
            "web" => record.web,
            "news" => record.news,
            _ => record.images,
        };
        usize::try_from(r.position).is_ok_and(|p| p <= returned)
    });
    let payload = serde_json::to_value(&submitted)
        .map_err(|e| failed(internal("serializing feedback", &e)))?;
    let days = state.config.search.feedback_retention_days;
    let expires = now + Duration::from_secs(days.saturating_mul(86_400));
    let recorded = state
        .store
        .put_feedback(
            &principal,
            &NewFeedback {
                endpoint: "search",
                job_id: id,
                rating: submitted.rating.as_str().to_string(),
                payload,
            },
            now,
            expires,
        )
        .await
        .map_err(|e| failed(internal("storing feedback", &e)))?;
    let mut out = json!({
        "success": true,
        "feedbackId": recorded.id.to_string(),
        // Nothing is billed, so nothing is refunded.
        "creditsRefunded": 0,
        "alreadySubmitted": recorded.already_submitted,
        "dailyCapReached": false,
        "creditsRefundedToday": 0,
        "dailyRefundCap": 0,
    });
    if recorded.already_submitted {
        out["warning"] = json!("This search already has feedback; the first submission was kept.");
    }
    Ok(axum::Json(out))
}

/// Search-engine results as an extra URL source for map (`site:<host>`).
#[derive(Debug, Clone)]
pub struct SearchMapSupplement {
    engine: SearchEngine,
    timeout: Duration,
}

impl SearchMapSupplement {
    /// Supplement map with `engine`.
    #[must_use]
    pub fn new(engine: SearchEngine, config: &Config) -> Self {
        Self {
            engine,
            timeout: Duration::from_millis(config.search.map_supplement_timeout_ms),
        }
    }
}

/// The host to search for, or `None` for sites no public search engine can know, whose names
/// must not be sent to one: IP literals, single labels, special-use and private suffixes, and
/// non-default ports.
fn searchable_host(url: &Url) -> Option<&str> {
    const PRIVATE: &[&str] = &[
        "alt",
        "corp",
        "example",
        "home",
        "internal",
        "intranet",
        "invalid",
        "lan",
        "local",
        "localdomain",
        "localhost",
        "onion",
        "private",
        "test",
        "arpa",
    ];
    if url.port().is_some() {
        return None;
    }
    let Some(url::Host::Domain(host)) = url.host() else {
        return None;
    };
    let host = host.trim_end_matches('.');
    let (rest, suffix) = host.rsplit_once('.')?;
    (!rest.is_empty() && !PRIVATE.contains(&suffix))
        .then(|| host.strip_prefix("www.").unwrap_or(host))
}

#[async_trait::async_trait]
impl MapSupplement for SearchMapSupplement {
    /// Best effort: a failing or slow provider adds nothing and never fails the map.
    async fn supplement(
        &self,
        _principal: &PrincipalId,
        request: &MapRequest,
        cancel: &CancellationToken,
    ) -> FcResult<Vec<MapLink>> {
        let Some(host) = searchable_host(&request.url) else {
            return Ok(Vec::new());
        };
        let words = request.search.as_deref().unwrap_or_default();
        let mut query = EngineQuery::web(words.trim(), request.limit.min(MAP_RESULTS));
        query.include_domains = vec![host.to_string()];
        if let Some(location) = &request.location {
            query.country.clone_from(&location.country);
        }
        match tokio::time::timeout(self.timeout, self.engine.search(&query, cancel)).await {
            Ok(Ok(results)) => Ok(results
                .hits
                .into_iter()
                .map(|h| MapLink {
                    url: h.hit.url,
                    title: Some(h.hit.title),
                    description: Some(h.hit.snippet),
                })
                .collect()),
            Ok(Err(e)) => {
                tracing::debug!(code = e.code.as_str(), "map supplement failed");
                Ok(Vec::new())
            }
            Err(_) => {
                tracing::debug!("map supplement timed out");
                Ok(Vec::new())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_names_are_never_searched() {
        let of = |s: &str| searchable_host(&Url::parse(s).unwrap()).map(str::to_string);
        assert_eq!(
            of("https://www.firecrawl.dev/x").as_deref(),
            Some("firecrawl.dev")
        );
        assert_eq!(of("https://docs.a.co.uk/").as_deref(), Some("docs.a.co.uk"));
        for private in [
            "http://127.0.0.1/",
            "http://[::1]/",
            "http://localhost/",
            "http://wiki/",
            "http://wiki.corp/",
            "http://printer.local/",
            "http://a.home.arpa/",
            "http://build.internal./",
            "https://example.com:8443/",
        ] {
            assert_eq!(of(private), None, "{private}");
        }
    }
}
