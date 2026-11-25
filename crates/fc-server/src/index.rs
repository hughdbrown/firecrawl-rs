//! The specialized indexes (M15): `/v2/search/research/*`, `/v2/search/developer` and
//! `/v2/search/gov`. Thin adapters over [`fc_index::Indexes`]; shapes live in `fc_wire::index`.

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Extension, Path, RawQuery, State};
use axum::routing::get;
use fc_core::index::{
    DevKind, DeveloperIndex, DeveloperQuery, GovIndex, GovQuery, ResearchIndex, SourceIssue,
};
use fc_core::{FcError, PrincipalId};
use fc_index::gov::COURT_TYPES;
use fc_wire::index::{self as wire, GovGroups, Params};
use serde_json::{Value, json};

use crate::{ApiError, AppState, parse_json};

type Answer = Result<axum::Json<Value>, ApiError>;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v2/search/research/papers", get(search_papers))
        .route("/v2/search/research/papers/{id}", get(paper))
        .route("/v2/search/research/papers/{id}/similar", get(similar))
        .route("/v2/search/research/proteins", get(protein))
        .route("/v2/search/research/github", get(github))
        .route(
            "/v2/search/developer",
            get(developer_get).post(developer_post),
        )
        .route("/v2/search/gov", get(gov_get).post(gov_post))
}

fn params(raw: Option<String>) -> Params {
    let raw = raw.unwrap_or_default();
    Params::new(
        url::form_urlencoded::parse(raw.as_bytes())
            .into_owned()
            .collect(),
    )
}

/// The answer, naming the sources that did not contribute.
fn answer(mut body: Value, issues: &[SourceIssue]) -> Answer {
    if !issues.is_empty() {
        let list: Vec<String> = issues
            .iter()
            .map(|i| format!("{} {}", i.source, i.reason))
            .collect();
        body["warning"] = json!(format!(
            "Some sources did not contribute: {}.",
            list.join(", ")
        ));
    }
    Ok(axum::Json(body))
}

async fn search_papers(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    RawQuery(raw): RawQuery,
) -> Answer {
    let query = wire::parse_paper_search(&params(raw))?;
    let found = state.indexes.search_papers(&principal, &query).await?;
    answer(wire::papers_to_wire(&found.value), &found.issues)
}

async fn paper(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Answer {
    let read = wire::parse_paper_read(&params(raw))?;
    let question = read.as_ref().map(|(q, k)| (q.as_str(), *k));
    let found = state.indexes.paper(&principal, &id, question).await?;
    let Some(view) = &found.value else {
        return Err(FcError::not_found("Paper").into());
    };
    answer(
        wire::paper_to_wire(view, question.map(|(q, _)| q)),
        &found.issues,
    )
}

async fn similar(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Answer {
    let query = wire::parse_similar(&id, &params(raw))?;
    let found = state.indexes.similar(&principal, &query).await?;
    answer(wire::similar_to_wire(&found.value), &found.issues)
}

async fn protein(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    RawQuery(raw): RawQuery,
) -> Answer {
    let (protein, organism) = wire::parse_protein(&params(raw))?;
    let found = state
        .indexes
        .protein(&principal, &protein, &organism)
        .await?;
    Ok(axum::Json(wire::protein_to_wire(&found)))
}

/// The deprecated alias the pinned SDKs still call (C-011): the repository half of the
/// developer index.
async fn github(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    RawQuery(raw): RawQuery,
) -> Answer {
    let (query, k) = wire::parse_github_search(&params(raw))?;
    let query = DeveloperQuery {
        types: vec![DevKind::Issue, DevKind::PullRequest, DevKind::Readme],
        ..DeveloperQuery::new(query, k)
    };
    let found = state.indexes.search_developer(&principal, &query).await?;
    Ok(axum::Json(wire::github_search_to_wire(&found.value)))
}

async fn developer(state: &AppState, principal: &PrincipalId, query: &DeveloperQuery) -> Answer {
    let found = state.indexes.search_developer(principal, query).await?;
    answer(wire::developer_to_wire(&found.value), &found.issues)
}

async fn developer_get(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    RawQuery(raw): RawQuery,
) -> Answer {
    let query = wire::parse_developer_get(&params(raw))?;
    developer(&state, &principal, &query).await
}

async fn developer_post(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    body: Result<Bytes, BytesRejection>,
) -> Answer {
    let query = wire::parse_developer_post(&parse_json(body)?)?;
    developer(&state, &principal, &query).await
}

async fn gov(
    state: &AppState,
    principal: &PrincipalId,
    (query, groups): (GovQuery, GovGroups),
) -> Answer {
    let found = state.indexes.search_gov(principal, &query).await?;
    answer(wire::gov_to_wire(&found.value, groups), &found.issues)
}

async fn gov_get(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    RawQuery(raw): RawQuery,
) -> Answer {
    let query = wire::parse_gov_get(&params(raw), COURT_TYPES)?;
    gov(&state, &principal, query).await
}

async fn gov_post(
    State(state): State<AppState>,
    Extension(principal): Extension<PrincipalId>,
    body: Result<Bytes, BytesRejection>,
) -> Answer {
    let query = wire::parse_gov_post(&parse_json(body)?, COURT_TYPES)?;
    gov(&state, &principal, query).await
}
