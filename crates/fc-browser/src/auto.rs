//! A backend that finds the isolation runtime on first use.

use std::sync::Arc;

use fc_adblock::AdBlocker;
use fc_core::FcResult;
use fc_core::config::Config;
use fc_policy::EgressPolicy;
use tokio::sync::OnceCell;

use crate::chromium::ChromiumBackend;
use crate::isolation::{ContainerIsolation, IsolationSettings, detect_runtime};
use crate::page::{BrowserBackend, Page, PageSpec, UnavailableBackend};

/// Detects the container runtime lazily, so processes that never render pay nothing, and
/// resolves to [`UnavailableBackend`] when there is none.
#[derive(Debug)]
pub struct AutoBackend {
    config: Arc<Config>,
    adblock: Option<Arc<AdBlocker>>,
    resolved: OnceCell<Arc<dyn BrowserBackend>>,
}

impl AutoBackend {
    #[must_use]
    pub fn new(config: Arc<Config>, adblock: Option<Arc<AdBlocker>>) -> Self {
        Self {
            config,
            adblock,
            resolved: OnceCell::new(),
        }
    }

    async fn backend(&self) -> &Arc<dyn BrowserBackend> {
        self.resolved
            .get_or_init(|| async {
                let sandbox = self.config.security.sandbox.as_str();
                let Some(runtime) = detect_runtime(sandbox).await else {
                    let reason = match sandbox {
                        "none" => "`security.sandbox = \"none\"` disables the isolation boundary".to_string(),
                        "nsjail" | "bwrap" => format!(
                            "the `{sandbox}` isolation back end is not built; use `docker` or `podman`"
                        ),
                        _ => "no container runtime is installed and running".to_string(),
                    };
                    return Arc::new(UnavailableBackend::new(reason)) as Arc<dyn BrowserBackend>;
                };
                let policy = match EgressPolicy::from_config(&self.config) {
                    Ok(policy) => Arc::new(policy),
                    Err(e) => {
                        return Arc::new(UnavailableBackend::new(format!(
                            "the egress policy is invalid: {}",
                            e.message
                        )));
                    }
                };
                let isolation =
                    ContainerIsolation::new(IsolationSettings::from_config(&self.config, &runtime));
                Arc::new(ChromiumBackend::new(
                    isolation,
                    policy,
                    self.adblock.clone(),
                    self.config.budgets.max_browser_pages,
                    self.config.browser.pool_size.max(1),
                ))
            })
            .await
    }
}

#[async_trait::async_trait]
impl BrowserBackend for AutoBackend {
    async fn open(&self, spec: &PageSpec) -> FcResult<Box<dyn Page>> {
        self.backend().await.open(spec).await
    }
    async fn availability(&self) -> Result<(), String> {
        self.backend().await.availability().await
    }
    fn free_pages(&self) -> Option<usize> {
        self.resolved.get().and_then(|b| b.free_pages())
    }
    fn free_profile_pages(&self) -> Option<usize> {
        self.resolved.get().and_then(|b| b.free_profile_pages())
    }
    async fn sweep_stale(&self) {
        if let Some(runtime) = detect_runtime(&self.config.security.sandbox).await {
            crate::instance::sweep_stale(&runtime).await;
        }
    }
    async fn shutdown(&self) {
        if let Some(backend) = self.resolved.get() {
            backend.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sandbox_none_resolves_to_the_documented_error_without_touching_a_runtime() {
        let mut config = Config::default();
        config.security.sandbox = "none".into();
        let backend = AutoBackend::new(Arc::new(config), None);
        let reason = backend.availability().await.unwrap_err();
        assert!(reason.contains("sandbox"), "{reason}");
        let err = backend.open(&PageSpec::default()).await.unwrap_err();
        assert_eq!(err.code.as_str(), "BROWSER_EGRESS_UNAVAILABLE");
        backend.shutdown().await;
    }
}
