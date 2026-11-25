//! Request metrics in Prometheus text format, served only on the admin listener.
//!
//! Labels are the HTTP method, the matched route *template* (never the concrete path, so no
//! job IDs or URLs) and the status code: no secrets and bounded cardinality.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;

use axum::extract::{MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::Response;

use crate::AppState;

/// Request counters.
#[derive(Debug, Default)]
pub struct Metrics {
    requests: Mutex<BTreeMap<(String, String, u16), u64>>,
}

impl Metrics {
    fn record(&self, method: &str, route: &str, status: u16) {
        if let Ok(mut map) = self.requests.lock() {
            *map.entry((method.to_string(), route.to_string(), status))
                .or_default() += 1;
        }
    }

    /// Render in Prometheus text exposition format.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::from(
            "# HELP ferrocrawl_http_requests_total HTTP requests by method, route and status.\n\
             # TYPE ferrocrawl_http_requests_total counter\n",
        );
        if let Ok(map) = self.requests.lock() {
            for ((method, route, status), count) in map.iter() {
                let _ = writeln!(
                    out,
                    "ferrocrawl_http_requests_total{{method=\"{method}\",route=\"{route}\",status=\"{status}\"}} {count}"
                );
            }
        }
        out
    }
}

/// Middleware recording one counter per request.
pub async fn track(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let method = request.method().as_str().to_string();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "unmatched".to_string(), |p| p.as_str().to_string());
    let response = next.run(request).await;
    state
        .metrics
        .record(&method, &route, response.status().as_u16());
    response
}

/// `GET /metrics` (admin listener).
pub async fn render(State(state): State<AppState>) -> String {
    let mut out = state.metrics.render();
    // Totals over all principals: counts only, and only on the admin listener.
    match state.store.unfinished_jobs(state.clock.now_utc()).await {
        Ok(jobs) => {
            let _ = write!(
                out,
                "# HELP ferrocrawl_jobs Unfinished jobs by state.\n\
                 # TYPE ferrocrawl_jobs gauge\n\
                 ferrocrawl_jobs{{state=\"queued\"}} {}\n\
                 ferrocrawl_jobs{{state=\"running\"}} {}\n",
                jobs.queued, jobs.running
            );
        }
        Err(e) => tracing::warn!(error = %e, "counting unfinished jobs failed"),
    }
    out
}
