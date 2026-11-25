//! axum REST server exposing the Firecrawl-compatible API.
//!
//! Served in this phase: scrape, map, search, crawl, batch scrape, extract and interact under
//! `/v2`, `/livez`, `/readyz`, `/health`, and (on the admin listener only) `/metrics`. Every other `/v1/*` and `/v2/*` path
//! answers `501 FEATURE_NOT_IMPLEMENTED` rather than pretending to work.

mod admission;
mod auth;
mod crawl_prompt;
mod extract;
mod files;
mod index;
mod interact;
mod jobs;
mod llm;
mod metrics;
mod parse;
mod ratelimit;
mod search;
mod tools;
mod web_search;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Extension, Path, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use fc_core::callers::Callers;
use fc_core::config::Config;
use fc_core::{Clock, ErrorCode, FcError, JobId, PrincipalId};
use fc_crawl::map::{InMemorySitemapCache, SITEMAP_CACHE_TTL};
use fc_crawl::past_urls::StoredPastUrls;
use fc_crawl::{MapLink, Mapper, PastUrlStore};
use fc_interact::InteractService;
use fc_scrape::{ScrapeContext, Scraper, StoredSourceCache};
use fc_store::Store;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub use auth::Authenticator;
pub use files::Artifacts;
pub use jobs::ServerJobs;
pub use llm::{describe_zdr, load_llm, reassert_zdr, zdr_status};
pub use metrics::Metrics;
pub use parse::Uploads;
pub use ratelimit::RateLimiter;
pub use search::{SearchMapSupplement, SearchOutcome, SearchService};

/// Shared server state.
#[derive(Debug, Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub scraper: Scraper,
    pub mapper: Mapper,
    pub past_urls: StoredPastUrls,
    pub store: Store,
    pub clock: Arc<dyn Clock>,
    pub auth: Arc<Authenticator>,
    pub limiter: Arc<RateLimiter>,
    pub metrics: Arc<Metrics>,
    pub artifacts: Artifacts,
    /// Runs crawl and batch-scrape jobs.
    pub jobs: ServerJobs,
    /// Web search; without providers until [`AppState::with_search`].
    pub search: SearchService,
    /// Bounds `/v2/parse` uploads.
    pub uploads: Uploads,
    /// Research, protein, developer and gov indexes.
    pub indexes: fc_index::Indexes,
    /// The Alexandria-compatible tool registry.
    pub tools: fc_tools::Tools,
    /// Browser sessions; none until [`AppState::with_interact`].
    pub interact: Option<InteractService>,
    /// Cancelled on shutdown so in-flight scrapes stop.
    pub shutdown: CancellationToken,
}

impl AppState {
    /// Assemble state from its parts.
    #[must_use]
    pub fn new(config: Arc<Config>, scraper: Scraper, store: Store, clock: Arc<dyn Clock>) -> Self {
        let artifacts = Artifacts::new(&config, store.clone(), clock.clone());
        let past_urls = StoredPastUrls::new(
            store.clone(),
            clock.clone(),
            Duration::from_secs(config.storage.past_url_retention_hours.saturating_mul(3600)),
            config.budgets.max_frontier_urls,
        );
        // The scrape source cache and change history share the store, with their own bounds.
        let source_cache = Arc::new(StoredSourceCache::new(
            store.clone(),
            config.storage.cache_max_entries,
            config.storage.change_history_max_entries,
        ));
        let mapper = Mapper::new(scraper.fetcher(), scraper.robots(), &config)
            .with_past_urls(Arc::new(past_urls.clone()))
            .with_sitemap_cache(Arc::new(InMemorySitemapCache::new(
                clock.clone(),
                SITEMAP_CACHE_TTL,
                1024,
            )));
        // Scrape artifacts (screenshots, PDFs) go to the artifact storage class; the source
        // cache stores pre-transformation fetches and the change history snapshots.
        let scraper = scraper
            .with_artifacts(Arc::new(artifacts.clone()))
            .with_clock(clock.clone())
            .with_source_cache(source_cache.clone())
            .with_change_history(source_cache);
        let indexes = fc_index::Indexes::new(
            &config,
            scraper.fetcher(),
            scraper.robots(),
            scraper.documents().clone(),
            clock.clone(),
        );
        let jobs = ServerJobs::new(
            &config,
            &scraper,
            &past_urls,
            &store,
            &clock,
            Arc::new(indexes.clone()),
        );
        let search = SearchService::new(
            &config,
            &scraper,
            &past_urls,
            &store,
            &clock,
            Arc::new(indexes.clone()),
        );
        Self {
            mapper,
            tools: fc_tools::Tools::new(&config, Arc::new(store.clone()), clock.clone()),
            indexes,
            past_urls,
            scraper,
            jobs,
            search,
            uploads: Uploads::new(&config),
            interact: None,
            artifacts,
            auth: Arc::new(Authenticator::from_config(&config)),
            limiter: Arc::new(RateLimiter::new(config.server.rate_limit_per_minute)),
            metrics: Arc::new(Metrics::default()),
            shutdown: CancellationToken::new(),
            config,
            store,
            clock,
        }
    }
}

/// An API error rendered in the documented shape.
#[derive(Debug)]
pub struct ApiError(pub FcError);

impl From<FcError> for ApiError {
    fn from(e: FcError) -> Self {
        Self(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.0.code.http_status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut response = (status, axum::Json(fc_wire::error_body(&self.0))).into_response();
        if self.0.code == ErrorCode::RateLimited {
            response
                .headers_mut()
                .insert("retry-after", HeaderValue::from_static("60"));
        }
        response
    }
}

pub(crate) fn internal(context: &str, err: &dyn std::fmt::Display) -> ApiError {
    // Internal causes are logged, never returned to clients.
    tracing::error!(error = %err, "{context}");
    ApiError(FcError::internal("Internal Server Error"))
}

/// The public API router. It answers only requests that name a host of ours.
pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/v2/scrape", post(scrape))
        .route("/v2/map", post(map))
        .route("/v2/scrape/{job_id}", get(scrape_status))
        .merge(jobs::routes())
        .merge(search::routes())
        .merge(parse::routes(&state.config))
        .merge(extract::routes())
        .merge(index::routes())
        .merge(interact::routes())
        .fallback(fallback)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_principal,
        ));
    let api = admission::api(api);
    let server = &state.config.server;
    let callers = admission::callers(server, server.bind.ip());
    let routes = Router::new()
        .route("/livez", get(livez))
        .route("/health", get(livez))
        .route("/readyz", get(readyz))
        .merge(link_routes())
        .merge(api)
        .layer(DefaultBodyLimit::max(server.max_body_bytes));
    admission::guard(routes, callers)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            metrics::track,
        ))
        .with_state(state)
}

/// Links that carry their own authorization (a signature or a token), so they are not behind the
/// bearer middleware.
fn link_routes() -> Router<AppState> {
    Router::new()
        .route("/v2/files/{id}", get(files::serve))
        .merge(interact::capability_routes())
}

/// Only the links of [`router`], for `callers` of a listener that serves another API.
pub fn link_router(state: AppState, callers: Callers) -> Router {
    admission::guard(link_routes(), callers).with_state(state)
}

/// The admin router (`server.admin_bind`): metrics only, never on the public listener.
pub fn admin_router(state: AppState) -> Router {
    let server = &state.config.server;
    let callers = admission::callers(server, server.admin_bind.ip());
    let routes = Router::new().route("/metrics", get(metrics::render));
    admission::guard(routes, callers).with_state(state)
}

/// The `METHOD /path` pairs the public router serves (for the route-coverage test).
pub const SERVED_OPERATIONS: &[(&str, &str)] = &[
    ("POST", "/v2/scrape"),
    ("GET", "/v2/scrape/{jobId}"),
    ("POST", "/v2/scrape/{jobId}/interact"),
    ("DELETE", "/v2/scrape/{jobId}/interact"),
    ("POST", "/v2/interact"),
    ("GET", "/v2/interact"),
    ("POST", "/v2/interact/{sessionId}/execute"),
    ("DELETE", "/v2/interact/{sessionId}"),
    ("POST", "/v2/map"),
    ("POST", "/v2/search"),
    ("POST", "/v2/search/{jobId}/feedback"),
    ("GET", "/v2/search/research/papers"),
    ("GET", "/v2/search/research/papers/{id}"),
    ("GET", "/v2/search/research/papers/{id}/similar"),
    ("GET", "/v2/search/research/proteins"),
    ("GET", "/v2/search/developer"),
    ("POST", "/v2/search/developer"),
    ("GET", "/v2/search/gov"),
    ("POST", "/v2/search/gov"),
    ("POST", "/v2/crawl"),
    ("GET", "/v2/crawl/active"),
    ("GET", "/v2/crawl/{id}"),
    ("DELETE", "/v2/crawl/{id}"),
    ("GET", "/v2/crawl/{id}/errors"),
    ("POST", "/v2/batch/scrape"),
    ("GET", "/v2/batch/scrape/{id}"),
    ("DELETE", "/v2/batch/scrape/{id}"),
    ("GET", "/v2/batch/scrape/{id}/errors"),
    ("POST", "/v2/parse"),
    ("GET", "/v2/parse/formats"),
    ("POST", "/v2/crawl/params-preview"),
    ("POST", "/v2/extract"),
    ("GET", "/v2/extract/{id}"),
];

async fn livez() -> axum::Json<Value> {
    axum::Json(json!({ "status": "ok" }))
}

async fn readyz(State(state): State<AppState>) -> Response {
    let database = state.store.is_ready().await;
    let body = json!({
        "status": if database { "ok" } else { "unavailable" },
        "checks": {
            "database": if database { "ok" } else { "failed" },
            "llm": if state.config.llm.enabled { "configured" } else { "disabled" },
            // Starting the isolated stack is too costly for a readiness probe; `doctor` does it.
            "browser": if state.config.security.sandbox == "none" { "disabled" } else { "configured" },
        }
    });
    let status = if database {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, axum::Json(body)).into_response()
}

async fn fallback(uri: axum::http::Uri) -> ApiError {
    let path = uri.path();
    if path.starts_with("/v2/") || path.starts_with("/v1/") {
        ApiError(FcError::not_implemented(&format!("endpoint {path}")))
    } else {
        ApiError(FcError::not_found("Endpoint"))
    }
}

fn parse_json(body: Result<Bytes, BytesRejection>) -> Result<Value, ApiError> {
    let bytes = body.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError(FcError::new(
                ErrorCode::PayloadTooLarge,
                "Payload Too Large",
            ))
        } else {
            ApiError(FcError::bad_request("Bad Request: unreadable body"))
        }
    })?;
    serde_json::from_slice(&bytes).map_err(|e| {
        ApiError(FcError::bad_request(format!(
            "Bad Request: invalid JSON ({e})"
        )))
    })
}

async fn scrape(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    headers: axum::http::HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    let mut body = parse_json(body)?;
    if body.get("alexandria").is_some() {
        return tools::run(&state, &principal, &headers, &body).await;
    }
    let domain_tools = tools::scrape_tools(&state, &mut body)?;
    let request = fc_wire::parse_scrape_request(&body)?;
    let zdr = request.options.zero_data_retention;
    let context = ScrapeContext {
        retain: true,
        ..ScrapeContext::direct(&state.config)
    };
    let doc = state
        .scraper
        .scrape_in(&request, &principal, &context, &state.shutdown)
        .await?;
    let mut wire = fc_wire::document_to_wire(&doc);
    if let Some(detail) = domain_tools {
        let urls = [doc.metadata.url.clone()];
        wire["tools"] = json!(state.tools.discover(None, &urls, 100, detail));
    }
    let id = doc
        .metadata
        .scrape_id
        .as_deref()
        .and_then(|s| s.parse::<JobId>().ok())
        .unwrap_or_default();
    let now = state.clock.now_utc();
    let expires = now + Duration::from_secs(state.config.storage.job_retention_hours * 3600);
    // Under ZDR only a content-free record (ID, owner, flag) is kept.
    let stored = if zdr { None } else { Some(&wire) };
    state
        .store
        .put_scrape(id, &principal, stored, now, expires)
        .await
        .map_err(|e| internal("storing scrape result", &e))?;
    // URL metadata is reusable content too. Never retain it for ZDR, caller headers,
    // profile/action sessions, or explicit cache opt-out.
    let options = &request.options;
    if !zdr && options.effective_store_in_cache() && (200..300).contains(&doc.metadata.status_code)
    {
        state
            .past_urls
            .record(
                &principal,
                &[MapLink {
                    url: doc.metadata.url.clone(),
                    title: doc.metadata.title.clone(),
                    description: doc.metadata.description.clone(),
                }],
            )
            .await?;
    }
    Ok(axum::Json(json!({ "success": true, "data": wire })).into_response())
}

async fn scrape_status(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(job_id): Path<String>,
) -> Result<axum::Json<Value>, ApiError> {
    let id: JobId = job_id.parse().map_err(|_| {
        ApiError(FcError::bad_request(
            "Invalid job ID format. Job ID must be a valid UUID.",
        ))
    })?;
    let found = state
        .store
        .get_scrape(id, &principal, state.clock.now_utc())
        .await
        .map_err(|e| internal("loading scrape result", &e))?;
    // Unknown, expired, foreign and ZDR (nothing stored) all look the same to the caller.
    match found.and_then(|s| s.document) {
        Some(document) => Ok(axum::Json(json!({ "success": true, "data": document }))),
        None => Err(ApiError(FcError::not_found("Scrape job"))),
    }
}

async fn map(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    body: Result<Bytes, BytesRejection>,
) -> Result<axum::Json<Value>, ApiError> {
    let request = fc_wire::parse_map_request(&parse_json(body)?)?;
    let outcome = state
        .mapper
        .map(&principal, &request, &state.shutdown)
        .await?;
    // The pinned map response has no warning field. Keep the response schema exact.
    Ok(axum::Json(
        json!({ "success": true, "links": outcome.links.iter().map(MapLink::to_json).collect::<Vec<_>>() }),
    ))
}
