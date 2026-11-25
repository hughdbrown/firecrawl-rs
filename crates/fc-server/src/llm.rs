//! Loading the LLM runtime: ZDR approvals are reconciled with the ledger in the database.

use fc_core::config::Config;
use fc_core::{FcError, FcResult};
use fc_llm::{ApprovalLedger, EndpointReport, LlmRuntime, ZdrApprovals, ZdrLoad, ZdrStatus};
use fc_store::Store;

/// `operator_state` key of the approval ledger.
const LEDGER: &str = "llm.zdr_approvals";

fn storage(e: &dyn std::fmt::Display) -> FcError {
    tracing::error!(error = %e, "ZDR approval ledger");
    FcError::internal("the ZDR approval ledger could not be accessed")
}

async fn read_ledger(store: &Store) -> FcResult<ApprovalLedger> {
    let text = store
        .operator_state(LEDGER)
        .await
        .map_err(|e| storage(&e))?;
    // An unreadable ledger must not turn into a fresh approval of whatever is configured now.
    text.map_or(Ok(ApprovalLedger::default()), |text| {
        serde_json::from_str(&text).map_err(|e| storage(&e))
    })
}

async fn write_ledger(store: &Store, ledger: &ApprovalLedger) -> FcResult<()> {
    let text = serde_json::to_string(ledger).map_err(|e| storage(&e))?;
    store
        .set_operator_state(LEDGER, &text)
        .await
        .map_err(|e| storage(&e))
}

/// Reconcile the configured endpoints with the stored approvals, without storing anything.
///
/// # Errors
/// Storage failures.
pub async fn zdr_status(config: &Config, store: &Store) -> FcResult<ZdrLoad> {
    Ok(ZdrApprovals::load(&config.llm, &read_ledger(store).await?))
}

/// The LLM runtime for `config`, or `None` when LLM features are off. Records which endpoints
/// are approved for zero data retention and logs a warning for every approval that was lost.
///
/// # Errors
/// Storage failures, or an unusable LLM configuration.
pub async fn load_llm(config: &Config, store: &Store) -> FcResult<Option<LlmRuntime>> {
    if !config.llm.enabled {
        return Ok(None);
    }
    let load = zdr_status(config, store).await?;
    write_ledger(store, &load.ledger).await?;
    for warning in &load.warnings {
        tracing::warn!("{warning}");
    }
    Ok(LlmRuntime::from_config(config, load.approvals)?)
}

/// Re-assert ZDR approval of every configured endpoint that sets `zdr_safe = true` (or only of
/// the one named `key`, e.g. `llm` or `llm.agent_models.spark-2`), as it is configured now.
/// Returns the resulting status of every endpoint.
///
/// # Errors
/// `BAD_REQUEST` when `key` names no endpoint that sets `zdr_safe`; storage failures.
pub async fn reassert_zdr(
    config: &Config,
    store: &Store,
    key: Option<&str>,
) -> FcResult<Vec<EndpointReport>> {
    let mut ledger = zdr_status(config, store).await?.ledger;
    let mut found = false;
    for endpoint in fc_llm::all_endpoints(&config.llm) {
        if key.is_none_or(|key| endpoint.role.key() == key) {
            found |= ledger.reassert(&endpoint);
        }
    }
    if let (Some(key), false) = (key, found) {
        return Err(FcError::bad_request(format!(
            "`{key}` is not a configured endpoint with zdr_safe = true"
        )));
    }
    write_ledger(store, &ledger).await?;
    Ok(zdr_status(config, store)
        .await?
        .approvals
        .reports()
        .to_vec())
}

/// One line of an endpoint listing.
#[must_use]
pub fn describe_zdr(report: &EndpointReport) -> String {
    let e = &report.endpoint;
    let status = match report.status {
        ZdrStatus::Approved => "ZDR approved",
        ZdrStatus::NotAsserted => "ZDR not approved (zdr_safe = false)",
        ZdrStatus::Stale { .. } => {
            "ZDR approval LOST (base_url or model changed); run `ferrocrawl approve-zdr`"
        }
    };
    format!("[{}] {} at {}: {status}", e.role.key(), e.model, e.base_url)
}
