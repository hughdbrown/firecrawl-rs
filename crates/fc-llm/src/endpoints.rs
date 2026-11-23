//! Endpoint resolution and zero-data-retention (ZDR) approval (`PROMPT.md` §5).
//!
//! # Resolution
//!
//! Three kinds of endpoint come out of `[llm]`:
//!
//! - the top-level `[llm]` entry ([`EndpointRole::Default`]);
//! - each `[llm.agent_models]` override ([`EndpointRole::Agent`]), which inherits `base_url`
//!   (and `model`) when it leaves them empty, but **never** `zdr_safe`;
//! - `[llm.embeddings]` ([`EndpointRole::Embeddings`]), present only when its `model` is set,
//!   with the same inheritance rule.
//!
//! # ZDR approval
//!
//! `zdr_safe` is an operator assertion about one specific `(base_url, model)` pair. Approval
//! therefore has two inputs: the assertion in the current config, and an [`ApprovalLedger`]
//! holding the fingerprint of the pair that was approved. The ledger must be persisted by the
//! caller between config loads (it contains hashes only, never the URL or model). On each load
//! [`ZdrApprovals::load`] applies these rules per endpoint:
//!
//! | `zdr_safe` | ledger entry | result |
//! |---|---|---|
//! | `false` | any | not approved; the entry is dropped |
//! | `true` | none | approved (a fresh assertion); the fingerprint is recorded |
//! | `true` | matches the effective pair | approved |
//! | `true` | differs in `base_url` and/or `model` | **approval lost**, with a warning naming the component; stays lost until re-asserted |
//!
//! Re-asserting is explicit: [`ApprovalLedger::reassert`] (wired to an operator command), or
//! setting `zdr_safe = false`, loading, and setting it back to `true`.
//!
//! A ZDR request is checked with [`ZdrApprovals::require`] against the exact endpoints it will
//! use, before any fetch.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use fc_core::config::LlmConfig;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::LlmError;

/// Which configuration entry an endpoint came from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EndpointRole {
    /// Top-level `[llm]`.
    Default,
    /// `[llm.agent_models.<name>]`.
    Agent(String),
    /// `[llm.embeddings]`.
    Embeddings,
}

impl EndpointRole {
    /// The configuration path of this role, used as the ledger key and in messages.
    #[must_use]
    pub fn key(&self) -> String {
        match self {
            EndpointRole::Default => "llm".into(),
            EndpointRole::Agent(name) => format!("llm.agent_models.{name}"),
            EndpointRole::Embeddings => "llm.embeddings".into(),
        }
    }
}

/// One effective endpoint: where a request will actually go.
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// Where it was configured.
    pub role: EndpointRole,
    /// Effective base URL (after inheritance), as configured.
    pub base_url: String,
    /// Effective model name (after inheritance).
    pub model: String,
    /// API key; empty for none. Inherited from `[llm]` only when the effective base URL is the
    /// top-level one, so a key is never sent to a different host than it was configured for.
    pub api_key: String,
    /// The operator's `zdr_safe` assertion on this entry. Never inherited. Not sufficient on
    /// its own: use [`ZdrApprovals::is_approved`].
    pub zdr_asserted: bool,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("role", &self.role)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field(
                "api_key",
                &if self.api_key.is_empty() { "" } else { "<set>" },
            )
            .field("zdr_asserted", &self.zdr_asserted)
            .finish()
    }
}

impl Endpoint {
    /// Fingerprint of this endpoint's normalized `(base_url, model)` pair.
    #[must_use]
    pub fn fingerprint(&self) -> EndpointFingerprint {
        let base_url = normalize_base_url(&self.base_url);
        let model = normalize_model(&self.model);
        EndpointFingerprint {
            pair: sha256_hex(&[base_url.as_bytes(), b"\0", model.as_bytes()]),
            base_url: sha256_hex(&[b"base_url\0", base_url.as_bytes()]),
            model: sha256_hex(&[b"model\0", model.as_bytes()]),
        }
    }
}

/// Hashes identifying an approved `(base_url, model)` pair. The per-component hashes exist only
/// so a mismatch warning can name which component changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointFingerprint {
    /// SHA-256 of the normalized pair.
    pub pair: String,
    /// SHA-256 of the normalized base URL.
    pub base_url: String,
    /// SHA-256 of the normalized model name.
    pub model: String,
}

fn sha256_hex(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// Normalize a base URL for comparison: lowercase scheme and host, default port removed, no
/// query or fragment, no trailing slash. An unparsable URL is compared as trimmed text.
#[must_use]
pub fn normalize_base_url(base_url: &str) -> String {
    let trimmed = base_url.trim();
    match Url::parse(trimmed) {
        Ok(mut url) => {
            url.set_query(None);
            url.set_fragment(None);
            url.as_str().trim_end_matches('/').to_string()
        }
        Err(_) => trimmed.trim_end_matches('/').to_string(),
    }
}

/// Normalize a model name for comparison: surrounding whitespace removed. Model names are
/// case-sensitive on the endpoints we target, so case is kept.
#[must_use]
pub fn normalize_model(model: &str) -> String {
    model.trim().to_string()
}

fn inherit<'a>(own: &'a str, parent: &'a str) -> &'a str {
    if own.trim().is_empty() { parent } else { own }
}

fn key_for(config: &LlmConfig, base_url: &str) -> String {
    if normalize_base_url(base_url) == normalize_base_url(&config.base_url) {
        config.api_key.clone()
    } else {
        String::new()
    }
}

/// The top-level `[llm]` endpoint.
#[must_use]
pub fn resolve_default(config: &LlmConfig) -> Endpoint {
    Endpoint {
        role: EndpointRole::Default,
        base_url: config.base_url.clone(),
        model: config.model.clone(),
        api_key: config.api_key.clone(),
        zdr_asserted: config.zdr_safe,
    }
}

/// The endpoint for an agent request's `model`. A name with an `[llm.agent_models]` entry
/// resolves to that override; any other name (or none) resolves to the top-level endpoint
/// ("empty = use `model`").
#[must_use]
pub fn resolve_agent(config: &LlmConfig, requested_model: Option<&str>) -> Endpoint {
    let Some((name, override_)) =
        requested_model.and_then(|name| config.agent_models.get_key_value(name))
    else {
        return resolve_default(config);
    };
    let base_url = inherit(&override_.base_url, &config.base_url).to_string();
    Endpoint {
        role: EndpointRole::Agent(name.clone()),
        model: inherit(&override_.model, &config.model).to_string(),
        api_key: key_for(config, &base_url),
        base_url,
        zdr_asserted: override_.zdr_safe,
    }
}

/// The embeddings endpoint, or `None` when `[llm.embeddings].model` is empty (re-ranking off).
#[must_use]
pub fn resolve_embeddings(config: &LlmConfig) -> Option<Endpoint> {
    if config.embeddings.model.trim().is_empty() {
        return None;
    }
    let base_url = inherit(&config.embeddings.base_url, &config.base_url).to_string();
    Some(Endpoint {
        role: EndpointRole::Embeddings,
        model: config.embeddings.model.clone(),
        api_key: key_for(config, &base_url),
        base_url,
        zdr_asserted: config.embeddings.zdr_safe,
    })
}

/// Every endpoint the configuration defines: top-level, each agent override, embeddings.
#[must_use]
pub fn all_endpoints(config: &LlmConfig) -> Vec<Endpoint> {
    let mut endpoints = vec![resolve_default(config)];
    endpoints.extend(
        config
            .agent_models
            .keys()
            .map(|name| resolve_agent(config, Some(name))),
    );
    endpoints.extend(resolve_embeddings(config));
    endpoints
}

/// Fail with [`LlmError::Disabled`] unless LLM features are switched on and a model is set.
///
/// # Errors
/// When `llm.enabled` is false or `llm.model` is empty.
pub fn require_enabled(config: &LlmConfig) -> Result<(), LlmError> {
    if !config.enabled {
        return Err(LlmError::Disabled("`llm.enabled` is false".into()));
    }
    if config.model.trim().is_empty() {
        return Err(LlmError::Disabled("`llm.model` is not set".into()));
    }
    Ok(())
}

/// Persisted record of which `(base_url, model)` pairs the operator approved for ZDR, keyed by
/// [`EndpointRole::key`]. Hashes only.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ApprovalLedger {
    /// Approved fingerprint per role key.
    #[serde(default)]
    pub approved: BTreeMap<String, EndpointFingerprint>,
}

impl ApprovalLedger {
    /// Explicitly re-assert approval for `endpoint` as it is configured now. Has no effect (and
    /// returns `false`) unless the endpoint's config entry asserts `zdr_safe = true`.
    pub fn reassert(&mut self, endpoint: &Endpoint) -> bool {
        if !endpoint.zdr_asserted {
            return false;
        }
        self.approved
            .insert(endpoint.role.key(), endpoint.fingerprint());
        true
    }
}

/// ZDR status of one endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZdrStatus {
    /// Asserted, and the effective pair is the approved one.
    Approved,
    /// `zdr_safe` is false on this entry.
    NotAsserted,
    /// `zdr_safe` is true, but the effective pair is not the one that was approved.
    Stale {
        /// The effective base URL differs from the approved one.
        base_url_changed: bool,
        /// The effective model differs from the approved one.
        model_changed: bool,
    },
}

/// One line of `doctor`'s endpoint listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointReport {
    /// The endpoint.
    pub endpoint: Endpoint,
    /// Its ZDR status.
    pub status: ZdrStatus,
}

/// The outcome of reconciling a configuration with the persisted ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZdrLoad {
    /// The approvals to consult at request time.
    pub approvals: ZdrApprovals,
    /// The ledger to persist for the next load.
    pub ledger: ApprovalLedger,
    /// Operator-facing warnings (one per endpoint whose approval was lost).
    pub warnings: Vec<String>,
}

/// Answers "is this effective `(base_url, model)` pair ZDR-approved".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ZdrApprovals {
    approved: BTreeMap<String, EndpointFingerprint>,
    reports: Vec<EndpointReport>,
}

impl ZdrApprovals {
    /// Reconcile `config` with the previously persisted `ledger` (see the module docs for the
    /// rules). Persist the returned ledger.
    #[must_use]
    pub fn load(config: &LlmConfig, ledger: &ApprovalLedger) -> ZdrLoad {
        let mut next = ApprovalLedger::default();
        let mut approved = BTreeMap::new();
        let mut reports = Vec::new();
        let mut warnings = Vec::new();
        for endpoint in all_endpoints(config) {
            let key = endpoint.role.key();
            let current = endpoint.fingerprint();
            let status = if !endpoint.zdr_asserted {
                ZdrStatus::NotAsserted
            } else {
                match ledger.approved.get(&key) {
                    None => {
                        next.approved.insert(key.clone(), current.clone());
                        ZdrStatus::Approved
                    }
                    Some(recorded) if recorded.pair == current.pair => {
                        next.approved.insert(key.clone(), current.clone());
                        ZdrStatus::Approved
                    }
                    Some(recorded) => {
                        // Keep the old record: approval stays lost across restarts until the
                        // operator re-asserts it.
                        next.approved.insert(key.clone(), recorded.clone());
                        ZdrStatus::Stale {
                            base_url_changed: recorded.base_url != current.base_url,
                            model_changed: recorded.model != current.model,
                        }
                    }
                }
            };
            match status {
                ZdrStatus::Approved => {
                    approved.insert(key, current);
                }
                ZdrStatus::Stale {
                    base_url_changed,
                    model_changed,
                } => {
                    let what = match (base_url_changed, model_changed) {
                        (true, true) => "`base_url` and `model` have",
                        (true, false) => "`base_url` has",
                        _ => "`model` has",
                    };
                    warnings.push(format!(
                        "[{key}] {what} changed since `zdr_safe` was approved; zero-data-retention \
                         requests using this endpoint are rejected until approval is re-asserted"
                    ));
                }
                ZdrStatus::NotAsserted => {}
            }
            reports.push(EndpointReport { endpoint, status });
        }
        ZdrLoad {
            approvals: ZdrApprovals { approved, reports },
            ledger: next,
            warnings,
        }
    }

    /// Whether `endpoint`'s effective `(base_url, model)` pair is approved for ZDR: its entry
    /// asserts `zdr_safe`, and the pair is exactly the one that was approved for its role.
    #[must_use]
    pub fn is_approved(&self, endpoint: &Endpoint) -> bool {
        endpoint.zdr_asserted
            && self
                .approved
                .get(&endpoint.role.key())
                .is_some_and(|approved| approved.pair == endpoint.fingerprint().pair)
    }

    /// Check every endpoint a ZDR request will use, before any fetch.
    ///
    /// # Errors
    /// [`LlmError::ZdrNotApproved`] naming each unapproved endpoint's config entry.
    pub fn require<'a>(
        &self,
        endpoints: impl IntoIterator<Item = &'a Endpoint>,
    ) -> Result<(), LlmError> {
        let unapproved: Vec<String> = endpoints
            .into_iter()
            .filter(|endpoint| !self.is_approved(endpoint))
            .map(|endpoint| format!("[{}]", endpoint.role.key()))
            .collect();
        if unapproved.is_empty() {
            return Ok(());
        }
        Err(LlmError::ZdrNotApproved(format!(
            "the endpoint(s) {} are not approved with `zdr_safe` for their current base_url and \
             model",
            unapproved.join(", ")
        )))
    }

    /// Every configured endpoint with its ZDR status, for `doctor`.
    #[must_use]
    pub fn reports(&self) -> &[EndpointReport] {
        &self.reports
    }
}

#[cfg(test)]
mod tests {
    use fc_core::config::ModelRef;

    use super::*;

    /// Top-level, one agent override inheriting `base_url`, and embeddings; all asserted.
    fn approved_config() -> LlmConfig {
        let mut config = LlmConfig {
            enabled: true,
            base_url: "http://llm.internal:11434/v1".into(),
            model: "main-model".into(),
            api_key: "secret".into(),
            zdr_safe: true,
            ..LlmConfig::default()
        };
        config.agent_models.insert(
            "spark-2".into(),
            ModelRef {
                base_url: String::new(),
                model: "big-model".into(),
                zdr_safe: true,
            },
        );
        config.embeddings = ModelRef {
            base_url: String::new(),
            model: "embed-model".into(),
            zdr_safe: true,
        };
        config
    }

    /// Load `config` against the ledger produced by approving `approved_config()`.
    fn reload(config: &LlmConfig) -> ZdrLoad {
        let first = ZdrApprovals::load(&approved_config(), &ApprovalLedger::default());
        assert!(first.warnings.is_empty());
        ZdrApprovals::load(config, &first.ledger)
    }

    #[test]
    fn zdr_safe_defaults_to_false_everywhere() {
        let mut config = LlmConfig {
            model: "m".into(),
            ..LlmConfig::default()
        };
        config.agent_models.insert(
            "spark-1-mini".into(),
            ModelRef {
                model: "small".into(),
                ..ModelRef::default()
            },
        );
        config.embeddings.model = "embed".into();
        let load = ZdrApprovals::load(&config, &ApprovalLedger::default());
        assert_eq!(load.approvals.reports().len(), 3);
        for endpoint in all_endpoints(&config) {
            assert!(!endpoint.zdr_asserted);
            assert!(!load.approvals.is_approved(&endpoint));
        }
        assert!(load.ledger.approved.is_empty());
    }

    #[test]
    fn agent_override_inherits_base_url_but_never_zdr_safe() {
        let mut config = approved_config();
        if let Some(entry) = config.agent_models.get_mut("spark-2") {
            entry.zdr_safe = false;
        }
        let agent = resolve_agent(&config, Some("spark-2"));
        assert_eq!(agent.role, EndpointRole::Agent("spark-2".into()));
        assert_eq!(agent.base_url, "http://llm.internal:11434/v1");
        assert_eq!(agent.model, "big-model");
        assert_eq!(
            agent.api_key, "secret",
            "same host, so the key is inherited"
        );
        assert!(!agent.zdr_asserted, "top-level zdr_safe must not leak down");
        let load = ZdrApprovals::load(&config, &ApprovalLedger::default());
        assert!(load.approvals.is_approved(&resolve_default(&config)));
        assert!(!load.approvals.is_approved(&agent));
    }

    #[test]
    fn embeddings_inherit_base_url_but_never_zdr_safe() {
        let mut config = approved_config();
        config.embeddings.zdr_safe = false;
        let embeddings = resolve_embeddings(&config).unwrap();
        assert_eq!(embeddings.base_url, "http://llm.internal:11434/v1");
        assert!(!embeddings.zdr_asserted);
        let load = ZdrApprovals::load(&config, &ApprovalLedger::default());
        assert!(!load.approvals.is_approved(&embeddings));
        config.embeddings.model = String::new();
        assert!(resolve_embeddings(&config).is_none());
    }

    #[test]
    fn unknown_or_absent_agent_model_uses_the_top_level_endpoint() {
        let config = approved_config();
        assert_eq!(resolve_agent(&config, None), resolve_default(&config));
        assert_eq!(
            resolve_agent(&config, Some("spark-1-pro")),
            resolve_default(&config)
        );
    }

    #[test]
    fn api_key_is_not_sent_to_a_different_base_url() {
        let mut config = approved_config();
        if let Some(entry) = config.agent_models.get_mut("spark-2") {
            entry.base_url = "http://other.internal:8000/v1".into();
        }
        assert_eq!(resolve_agent(&config, Some("spark-2")).api_key, "");
        let debug = format!("{:?}", resolve_default(&config));
        assert!(!debug.contains("secret"), "{debug}");
    }

    #[test]
    fn a_fresh_assertion_approves_every_asserted_endpoint() {
        let config = approved_config();
        let load = ZdrApprovals::load(&config, &ApprovalLedger::default());
        assert!(load.warnings.is_empty());
        assert_eq!(load.ledger.approved.len(), 3);
        assert!(load.approvals.require(&all_endpoints(&config)).is_ok());
        // An unchanged config stays approved on the next load.
        let again = ZdrApprovals::load(&config, &load.ledger);
        assert!(again.warnings.is_empty());
        assert!(again.approvals.require(&all_endpoints(&config)).is_ok());
        assert_eq!(again.ledger, load.ledger);
    }

    #[test]
    fn changing_only_base_url_loses_top_level_approval() {
        let mut config = approved_config();
        config.base_url = "http://elsewhere.internal:11434/v1".into();
        let load = reload(&config);
        let endpoint = resolve_default(&config);
        assert!(endpoint.zdr_asserted, "the operator did not touch zdr_safe");
        assert!(!load.approvals.is_approved(&endpoint));
        let err = load.approvals.require([&endpoint]).unwrap_err();
        assert!(matches!(&err, LlmError::ZdrNotApproved(m) if m.contains("[llm]")));
        assert!(
            load.warnings
                .iter()
                .any(|w| w.starts_with("[llm] `base_url` has changed")),
            "{:?}",
            load.warnings
        );
        assert_eq!(
            load.approvals.reports()[0].status,
            ZdrStatus::Stale {
                base_url_changed: true,
                model_changed: false
            }
        );
    }

    #[test]
    fn changing_only_model_loses_top_level_approval() {
        let mut config = approved_config();
        config.model = "another-model".into();
        let load = reload(&config);
        let endpoint = resolve_default(&config);
        assert!(load.approvals.require([&endpoint]).is_err());
        assert!(
            load.warnings
                .iter()
                .any(|w| w.starts_with("[llm] `model` has changed"))
        );
        // The untouched agent override and embeddings keep their approval.
        assert!(
            load.approvals
                .is_approved(&resolve_agent(&config, Some("spark-2")))
        );
        assert!(
            load.approvals
                .is_approved(&resolve_embeddings(&config).unwrap())
        );
    }

    #[test]
    fn changing_only_an_agent_override_model_loses_its_approval() {
        let mut config = approved_config();
        if let Some(entry) = config.agent_models.get_mut("spark-2") {
            entry.model = "bigger-model".into();
        }
        let load = reload(&config);
        let agent = resolve_agent(&config, Some("spark-2"));
        assert_eq!(
            agent.base_url, "http://llm.internal:11434/v1",
            "base_url is inherited and unchanged"
        );
        let err = load.approvals.require([&agent]).unwrap_err();
        assert!(matches!(&err, LlmError::ZdrNotApproved(m)
            if m.contains("[llm.agent_models.spark-2]")));
        assert!(
            load.warnings
                .iter()
                .any(|w| w.starts_with("[llm.agent_models.spark-2] `model` has changed"))
        );
        assert!(load.approvals.is_approved(&resolve_default(&config)));
    }

    #[test]
    fn changing_the_inherited_base_url_loses_the_agent_override_approval_too() {
        let mut config = approved_config();
        config.base_url = "http://elsewhere.internal:11434/v1".into();
        let load = reload(&config);
        let agent = resolve_agent(&config, Some("spark-2"));
        assert!(!load.approvals.is_approved(&agent));
        assert!(
            !load
                .approvals
                .is_approved(&resolve_embeddings(&config).unwrap())
        );
        assert_eq!(load.warnings.len(), 3);
    }

    #[test]
    fn changing_only_embeddings_base_url_loses_its_approval() {
        let mut config = approved_config();
        config.embeddings.base_url = "http://embed.internal:9000/v1".into();
        let load = reload(&config);
        let embeddings = resolve_embeddings(&config).unwrap();
        assert!(load.approvals.require([&embeddings]).is_err());
        assert!(
            load.warnings
                .iter()
                .any(|w| w.starts_with("[llm.embeddings] `base_url` has changed"))
        );
        assert!(load.approvals.is_approved(&resolve_default(&config)));
    }

    #[test]
    fn changing_only_embeddings_model_loses_its_approval() {
        let mut config = approved_config();
        config.embeddings.model = "other-embed".into();
        let load = reload(&config);
        let embeddings = resolve_embeddings(&config).unwrap();
        assert!(load.approvals.require([&embeddings]).is_err());
        assert!(
            load.warnings
                .iter()
                .any(|w| w.starts_with("[llm.embeddings] `model` has changed"))
        );
    }

    #[test]
    fn lost_approval_stays_lost_until_explicitly_reasserted() {
        let mut config = approved_config();
        config.model = "another-model".into();
        let lost = reload(&config);
        // Restarting with the same (changed) config does not silently re-approve.
        let still_lost = ZdrApprovals::load(&config, &lost.ledger);
        let endpoint = resolve_default(&config);
        assert!(!still_lost.approvals.is_approved(&endpoint));
        assert_eq!(still_lost.warnings.len(), 1);
        // Explicit re-assertion restores it.
        let mut ledger = still_lost.ledger;
        assert!(ledger.reassert(&endpoint));
        let restored = ZdrApprovals::load(&config, &ledger);
        assert!(restored.warnings.is_empty());
        assert!(restored.approvals.is_approved(&endpoint));
        // Reverting to the originally approved pair also matches again without re-asserting.
        let reverted = ZdrApprovals::load(&approved_config(), &lost.ledger);
        assert!(
            reverted
                .approvals
                .is_approved(&resolve_default(&approved_config()))
        );
    }

    #[test]
    fn withdrawing_and_restoring_the_assertion_is_a_reassertion() {
        let mut config = approved_config();
        config.model = "another-model".into();
        let lost = reload(&config);
        config.zdr_safe = false;
        let withdrawn = ZdrApprovals::load(&config, &lost.ledger);
        assert!(!withdrawn.ledger.approved.contains_key("llm"));
        assert!(!withdrawn.approvals.is_approved(&resolve_default(&config)));
        config.zdr_safe = true;
        let restored = ZdrApprovals::load(&config, &withdrawn.ledger);
        assert!(restored.approvals.is_approved(&resolve_default(&config)));
    }

    #[test]
    fn reassert_requires_the_config_assertion() {
        let mut config = approved_config();
        config.zdr_safe = false;
        let mut ledger = ApprovalLedger::default();
        assert!(!ledger.reassert(&resolve_default(&config)));
        assert!(ledger.approved.is_empty());
    }

    #[test]
    fn a_zdr_request_is_resolved_to_the_exact_endpoints_it_uses() {
        // The top level is approved; the override the request's `model` selects is not.
        let mut config = approved_config();
        if let Some(entry) = config.agent_models.get_mut("spark-2") {
            entry.zdr_safe = false;
        }
        let load = ZdrApprovals::load(&config, &ApprovalLedger::default());
        let default_run = [resolve_agent(&config, None)];
        assert!(load.approvals.require(&default_run).is_ok());
        let override_run = [
            resolve_agent(&config, Some("spark-2")),
            resolve_embeddings(&config).unwrap(),
        ];
        let err = load.approvals.require(&override_run).unwrap_err();
        assert!(matches!(&err, LlmError::ZdrNotApproved(m)
            if m.contains("spark-2") && !m.contains("embeddings")));
    }

    #[test]
    fn an_endpoint_with_a_different_pair_than_the_loaded_one_is_not_approved() {
        let config = approved_config();
        let load = ZdrApprovals::load(&config, &ApprovalLedger::default());
        let mut forged = resolve_default(&config);
        forged.model = "swapped-at-runtime".into();
        assert!(!load.approvals.is_approved(&forged));
    }

    #[test]
    fn equivalent_spellings_of_the_same_pair_keep_approval() {
        let mut config = approved_config();
        config.base_url = "HTTP://LLM.internal:11434/v1/".into();
        config.model = " main-model ".into();
        let load = reload(&config);
        assert!(load.warnings.is_empty(), "{:?}", load.warnings);
        assert!(load.approvals.is_approved(&resolve_default(&config)));
        assert_eq!(normalize_base_url("http://h:80/v1/"), "http://h/v1");
        assert_eq!(normalize_base_url("not a url/"), "not a url");
    }

    #[test]
    fn removed_overrides_drop_out_of_the_ledger() {
        let mut config = approved_config();
        config.agent_models.clear();
        let load = reload(&config);
        assert!(
            !load
                .ledger
                .approved
                .contains_key("llm.agent_models.spark-2")
        );
    }

    #[test]
    fn the_ledger_round_trips_and_holds_no_plaintext() {
        let load = ZdrApprovals::load(&approved_config(), &ApprovalLedger::default());
        let json = serde_json::to_string(&load.ledger).unwrap();
        assert!(!json.contains("llm.internal") && !json.contains("main-model"));
        let back: ApprovalLedger = serde_json::from_str(&json).unwrap();
        assert_eq!(back, load.ledger);
    }

    #[test]
    fn require_enabled_reports_what_is_missing() {
        let mut config = LlmConfig::default();
        assert!(
            matches!(require_enabled(&config), Err(LlmError::Disabled(m)) if m.contains("enabled"))
        );
        config.enabled = true;
        assert!(
            matches!(require_enabled(&config), Err(LlmError::Disabled(m)) if m.contains("model"))
        );
        config.model = "m".into();
        assert!(require_enabled(&config).is_ok());
    }
}
