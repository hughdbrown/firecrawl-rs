//! Connection-bound DNS: the resolver reqwest uses for every connection validates every address
//! it returns, so no unchecked lookup can ever choose a destination.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use fc_policy::{EgressPolicy, PolicyViolation};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// A boxed future returned by [`DnsLookup`].
pub type LookupFuture = Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send>>;

/// Name → addresses lookup (the test seam for DNS).
pub trait DnsLookup: Send + Sync + fmt::Debug {
    /// Resolve `host` to IP addresses.
    fn lookup(&self, host: &str) -> LookupFuture;
}

/// The operating system resolver (via tokio).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemLookup;

impl DnsLookup for SystemLookup {
    fn lookup(&self, host: &str) -> LookupFuture {
        let host = host.to_string();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0)).await?;
            Ok(addrs.map(|a| a.ip()).collect())
        })
    }
}

/// A fixed name table for tests. Each name maps to a *sequence* of answers; successive lookups
/// walk the sequence and repeat the last one, which models DNS rebinding.
/// Name → (answer sequence, index of the next answer).
type AnswerTable = HashMap<String, (Vec<Vec<IpAddr>>, usize)>;

#[derive(Debug, Default)]
pub struct StaticLookup {
    table: Mutex<AnswerTable>,
}

impl StaticLookup {
    /// Empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Answer `host` with `addrs` on every lookup.
    #[must_use]
    pub fn with(self, host: &str, addrs: &[IpAddr]) -> Self {
        self.with_sequence(host, vec![addrs.to_vec()])
    }

    /// Answer successive lookups of `host` with successive entries of `answers`.
    #[must_use]
    pub fn with_sequence(self, host: &str, answers: Vec<Vec<IpAddr>>) -> Self {
        if let Ok(mut table) = self.table.lock() {
            table.insert(host.to_ascii_lowercase(), (answers, 0));
        }
        self
    }
}

impl DnsLookup for StaticLookup {
    fn lookup(&self, host: &str) -> LookupFuture {
        let answer = self.table.lock().ok().and_then(|mut table| {
            let (answers, next) = table.get_mut(&host.to_ascii_lowercase())?;
            let idx = (*next).min(answers.len().saturating_sub(1));
            *next += 1;
            answers.get(idx).cloned()
        });
        let host = host.to_string();
        Box::pin(async move {
            answer.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("no such host {host}"))
            })
        })
    }
}

/// The error a [`GuardedResolver`] returns; recovered from reqwest's error chain by the fetcher.
#[derive(Debug, Clone, thiserror::Error)]
#[error("egress policy: {0}")]
pub struct EgressDenied(pub PolicyViolation);

/// reqwest resolver that validates every resolved address against an [`EgressPolicy`].
#[derive(Debug, Clone)]
pub struct GuardedResolver {
    lookup: Arc<dyn DnsLookup>,
    policy: Arc<EgressPolicy>,
}

impl GuardedResolver {
    /// Wrap `lookup` with `policy`.
    #[must_use]
    pub fn new(lookup: Arc<dyn DnsLookup>, policy: Arc<EgressPolicy>) -> Self {
        Self { lookup, policy }
    }

    /// Resolve and validate; usable outside reqwest (e.g. by the egress proxy).
    ///
    /// # Errors
    /// DNS failure, or any blocked address.
    pub async fn resolve_checked(&self, host: &str) -> Result<Vec<IpAddr>, ResolveError> {
        let addrs = self.lookup.lookup(host).await.map_err(ResolveError::Dns)?;
        let addrs = self.policy.usable(addrs);
        self.policy
            .check_resolved(host, &addrs)
            .map_err(ResolveError::Denied)?;
        Ok(addrs)
    }
}

/// Resolution failure.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("DNS lookup failed: {0}")]
    Dns(io::Error),
    #[error("egress policy: {0}")]
    Denied(PolicyViolation),
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let this = self.clone();
        let host = name.as_str().to_string();
        Box::pin(async move {
            match this.resolve_checked(&host).await {
                Ok(addrs) => {
                    let iter: Addrs = Box::new(addrs.into_iter().map(|ip| SocketAddr::new(ip, 0)));
                    Ok(iter)
                }
                Err(ResolveError::Denied(v)) => Err(Box::new(EgressDenied(v)) as _),
                Err(ResolveError::Dns(e)) => Err(Box::new(e) as _),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn static_lookup_models_rebinding_sequences() {
        let public: IpAddr = "93.184.215.14".parse().unwrap();
        let private: IpAddr = "127.0.0.1".parse().unwrap();
        let lookup =
            StaticLookup::new().with_sequence("rebind.test", vec![vec![public], vec![private]]);
        assert_eq!(lookup.lookup("rebind.test").await.unwrap(), vec![public]);
        assert_eq!(lookup.lookup("rebind.test").await.unwrap(), vec![private]);
        assert_eq!(lookup.lookup("rebind.test").await.unwrap(), vec![private]);
        assert!(lookup.lookup("missing.test").await.is_err());
    }

    #[tokio::test]
    async fn guarded_resolver_denies_private_answers() {
        let lookup =
            Arc::new(StaticLookup::new().with("evil.test", &["10.0.0.7".parse().unwrap()]));
        let policy = Arc::new(EgressPolicy::new(true, Vec::new(), vec![80, 443]));
        let resolver = GuardedResolver::new(lookup, policy);
        assert!(matches!(
            resolver.resolve_checked("evil.test").await,
            Err(ResolveError::Denied(_))
        ));
    }
}
