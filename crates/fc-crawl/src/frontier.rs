//! The crawl frontier: which URLs are known, which are waiting, leased, done or failed.
//!
//! [`Frontier`] is the contract a durable (SQLite work-item) store implements later;
//! [`InMemoryFrontier`] is the reference implementation. Every state change is one explicit
//! method, so a store can persist each transition, and the whole state is plain data
//! ([`FrontierSnapshot`]): nothing lives only in memory.
//!
//! ```text
//!            enqueue_if_new            lease              complete
//!   (new) ───────────────────▶ Pending ─────▶ Leased ───────────────▶ Done
//!                                 ▲              │ fail
//!                                 │ release      ├──────────────────▶ Failed
//!                                 └──────────────┘
//! ```
//!
//! Ordering is deterministic: entries are leased in admission order (breadth-first by
//! discovery), and a released entry keeps its original position.
//!
//! Budgets: `limit` caps the entries ever *admitted* (the crawl `limit`, clamped to the
//! operator's `max_crawl_limit`); `max_urls` caps entries plus aliases (`max_frontier_urls`).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use fc_core::config::BudgetConfig;
use fc_core::{ErrorCode, FcError, FcResult};

use crate::identity::UrlIdentity;
use crate::scope::Source;

/// A URL offered to the frontier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEntry {
    pub identity: UrlIdentity,
    /// Discovery depth (start and sitemap URLs are 0).
    pub depth: u32,
    pub source: Source,
    /// A one-hop external page: fetched, but its links are not followed.
    pub external: bool,
    /// Fetch URL of the page this URL was found on, if any.
    pub discovered_from: Option<String>,
}

/// Lifecycle state of a frontier entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryState {
    Pending,
    Leased,
    Done,
    Failed,
}

/// An admitted URL and its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontierEntry {
    /// Admission sequence number; the lease order.
    pub seq: u64,
    pub identity: UrlIdentity,
    pub depth: u32,
    pub source: Source,
    pub external: bool,
    pub discovered_from: Option<String>,
    pub state: EntryState,
    /// Number of times the entry has been leased.
    pub attempts: u32,
}

/// Result of [`Frontier::enqueue_if_new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueOutcome {
    /// Admitted with this sequence number.
    Added { seq: u64 },
    /// The dedup key is already known (as an entry or an alias).
    Duplicate,
    /// The admission limit is reached.
    LimitReached,
    /// The frontier-size budget is exhausted.
    FrontierFull,
}

/// Result of [`Frontier::record_alias`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AliasOutcome {
    /// The key is now an alias of the owner.
    Recorded,
    /// The key already was an alias of the same owner (a replayed step).
    Existing,
    /// The key is already known as another entry, or as an alias of another entry.
    KnownElsewhere,
    /// The frontier-size budget is exhausted; the alias was not recorded.
    FrontierFull,
}

/// Admission and size budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrontierBudget {
    /// Maximum entries ever admitted.
    pub limit: usize,
    /// Maximum entries plus aliases held.
    pub max_urls: usize,
}

impl FrontierBudget {
    /// The request's `limit` clamped to the operator's `max_crawl_limit`, and the operator's
    /// `max_frontier_urls`.
    #[must_use]
    pub fn for_crawl(request_limit: usize, budgets: &BudgetConfig) -> Self {
        Self {
            limit: request_limit.min(budgets.max_crawl_limit),
            max_urls: budgets.max_frontier_urls,
        }
    }
}

/// Entry counts by state, plus aliases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrontierCounts {
    pub pending: usize,
    pub leased: usize,
    pub done: usize,
    pub failed: usize,
    pub aliases: usize,
}

impl FrontierCounts {
    /// Entries ever admitted.
    #[must_use]
    pub fn admitted(&self) -> usize {
        self.pending + self.leased + self.done + self.failed
    }

    /// No entry is pending or leased: the crawl has nothing left to do.
    #[must_use]
    pub fn is_drained(&self) -> bool {
        self.pending == 0 && self.leased == 0
    }
}

/// The frontier state machine. Entries are addressed by their dedup key.
///
/// Implementations must make each method atomic. A durable implementation will usually run
/// the calls made for one page (see [`crate::step::apply_page`]) in a single transaction.
#[async_trait::async_trait]
pub trait Frontier: Send {
    /// Admit `entry` unless its dedup key is already known or a budget is exhausted.
    async fn enqueue_if_new(&mut self, entry: NewEntry) -> FcResult<EnqueueOutcome>;

    /// Record that `dedup_key` names the same resource as the entry `owner_key` (an observed
    /// redirect or canonical link), so it is never fetched separately. Idempotent per owner.
    async fn record_alias(&mut self, dedup_key: &str, owner_key: &str) -> FcResult<AliasOutcome>;

    /// Lease the oldest pending entry, if any.
    async fn lease(&mut self) -> FcResult<Option<FrontierEntry>>;

    /// Leased → Done.
    async fn complete(&mut self, dedup_key: &str) -> FcResult<()>;

    /// Leased → Failed (permanent).
    async fn fail(&mut self, dedup_key: &str) -> FcResult<()>;

    /// Leased → Pending, keeping its place in line (a retry, or an expired lease).
    async fn release(&mut self, dedup_key: &str) -> FcResult<()>;

    /// Return every leased entry to Pending (restart recovery). Returns how many moved.
    async fn requeue_leased(&mut self) -> FcResult<usize>;

    /// Current counts.
    async fn counts(&self) -> FcResult<FrontierCounts>;
}

/// Complete frontier state as plain data.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FrontierSnapshot {
    /// Every entry, in admission order.
    pub entries: Vec<FrontierEntry>,
    /// `(alias key, owner key)`, sorted.
    pub aliases: Vec<(String, String)>,
    /// The next sequence number to assign.
    pub next_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Known {
    Entry(u64),
    Alias(String),
}

/// In-memory [`Frontier`].
#[derive(Debug, Clone)]
pub struct InMemoryFrontier {
    budget: FrontierBudget,
    entries: BTreeMap<u64, FrontierEntry>,
    known: HashMap<String, Known>,
    pending: BTreeSet<u64>,
    next_seq: u64,
}

impl InMemoryFrontier {
    /// An empty frontier with the given budgets.
    #[must_use]
    pub fn new(budget: FrontierBudget) -> Self {
        Self {
            budget,
            entries: BTreeMap::new(),
            known: HashMap::new(),
            pending: BTreeSet::new(),
            next_seq: 0,
        }
    }

    /// The whole state, deterministically ordered.
    #[must_use]
    pub fn snapshot(&self) -> FrontierSnapshot {
        let mut aliases: Vec<(String, String)> = self
            .known
            .iter()
            .filter_map(|(key, known)| match known {
                Known::Alias(owner) => Some((key.clone(), owner.clone())),
                Known::Entry(_) => None,
            })
            .collect();
        aliases.sort();
        FrontierSnapshot {
            entries: self.entries.values().cloned().collect(),
            aliases,
            next_seq: self.next_seq,
        }
    }

    /// Rebuild a frontier from a snapshot. Leased entries stay leased; call
    /// [`Frontier::requeue_leased`] when their leases are known to be dead.
    ///
    /// # Errors
    /// `INTERNAL` when the snapshot is inconsistent (duplicate keys or sequence numbers).
    pub fn restore(budget: FrontierBudget, snapshot: FrontierSnapshot) -> FcResult<Self> {
        let mut frontier = Self::new(budget);
        for entry in snapshot.entries {
            let key = entry.identity.dedup_key.clone();
            if frontier
                .known
                .insert(key.clone(), Known::Entry(entry.seq))
                .is_some()
            {
                return Err(FcError::internal(format!(
                    "frontier snapshot repeats the key `{key}`"
                )));
            }
            if entry.state == EntryState::Pending {
                frontier.pending.insert(entry.seq);
            }
            frontier.next_seq = frontier.next_seq.max(entry.seq.saturating_add(1));
            if let Some(previous) = frontier.entries.insert(entry.seq, entry) {
                return Err(FcError::internal(format!(
                    "frontier snapshot repeats the sequence number {}",
                    previous.seq
                )));
            }
        }
        for (alias, owner) in snapshot.aliases {
            if frontier
                .known
                .insert(alias.clone(), Known::Alias(owner))
                .is_some()
            {
                return Err(FcError::internal(format!(
                    "frontier snapshot repeats the key `{alias}`"
                )));
            }
        }
        frontier.next_seq = frontier.next_seq.max(snapshot.next_seq);
        Ok(frontier)
    }

    /// The entry stored under `dedup_key`, if it is an entry (not an alias).
    #[must_use]
    pub fn entry(&self, dedup_key: &str) -> Option<&FrontierEntry> {
        match self.known.get(dedup_key)? {
            Known::Entry(seq) => self.entries.get(seq),
            Known::Alias(_) => None,
        }
    }

    /// Every entry, in admission order.
    pub fn entries(&self) -> impl Iterator<Item = &FrontierEntry> {
        self.entries.values()
    }

    fn leased_mut(&mut self, dedup_key: &str, action: &str) -> FcResult<&mut FrontierEntry> {
        let entry = match self.known.get(dedup_key) {
            Some(Known::Entry(seq)) => self.entries.get_mut(seq),
            _ => None,
        }
        .ok_or_else(|| {
            FcError::new(
                ErrorCode::NotFound,
                format!("cannot {action} `{dedup_key}`: not a frontier entry"),
            )
        })?;
        if entry.state != EntryState::Leased {
            return Err(FcError::new(
                ErrorCode::Conflict,
                format!(
                    "cannot {action} `{dedup_key}`: it is {:?}, not leased",
                    entry.state
                ),
            ));
        }
        Ok(entry)
    }
}

#[async_trait::async_trait]
impl Frontier for InMemoryFrontier {
    async fn enqueue_if_new(&mut self, entry: NewEntry) -> FcResult<EnqueueOutcome> {
        if self.known.contains_key(&entry.identity.dedup_key) {
            return Ok(EnqueueOutcome::Duplicate);
        }
        if self.entries.len() >= self.budget.limit {
            return Ok(EnqueueOutcome::LimitReached);
        }
        if self.known.len() >= self.budget.max_urls {
            return Ok(EnqueueOutcome::FrontierFull);
        }
        let seq = self.next_seq;
        self.next_seq = seq
            .checked_add(1)
            .ok_or_else(|| FcError::internal("frontier sequence numbers are exhausted"))?;
        self.known
            .insert(entry.identity.dedup_key.clone(), Known::Entry(seq));
        self.pending.insert(seq);
        self.entries.insert(
            seq,
            FrontierEntry {
                seq,
                identity: entry.identity,
                depth: entry.depth,
                source: entry.source,
                external: entry.external,
                discovered_from: entry.discovered_from,
                state: EntryState::Pending,
                attempts: 0,
            },
        );
        Ok(EnqueueOutcome::Added { seq })
    }

    async fn record_alias(&mut self, dedup_key: &str, owner_key: &str) -> FcResult<AliasOutcome> {
        match self.known.get(dedup_key) {
            Some(Known::Alias(owner)) if owner == owner_key => Ok(AliasOutcome::Existing),
            Some(Known::Entry(_)) if dedup_key == owner_key => Ok(AliasOutcome::Existing),
            Some(_) => Ok(AliasOutcome::KnownElsewhere),
            None if self.known.len() >= self.budget.max_urls => Ok(AliasOutcome::FrontierFull),
            None => {
                self.known
                    .insert(dedup_key.to_string(), Known::Alias(owner_key.to_string()));
                Ok(AliasOutcome::Recorded)
            }
        }
    }

    async fn lease(&mut self) -> FcResult<Option<FrontierEntry>> {
        let Some(seq) = self.pending.pop_first() else {
            return Ok(None);
        };
        let entry = self
            .entries
            .get_mut(&seq)
            .ok_or_else(|| FcError::internal(format!("pending frontier entry {seq} is missing")))?;
        entry.state = EntryState::Leased;
        entry.attempts = entry.attempts.saturating_add(1);
        Ok(Some(entry.clone()))
    }

    async fn complete(&mut self, dedup_key: &str) -> FcResult<()> {
        self.leased_mut(dedup_key, "complete")?.state = EntryState::Done;
        Ok(())
    }

    async fn fail(&mut self, dedup_key: &str) -> FcResult<()> {
        self.leased_mut(dedup_key, "fail")?.state = EntryState::Failed;
        Ok(())
    }

    async fn release(&mut self, dedup_key: &str) -> FcResult<()> {
        let entry = self.leased_mut(dedup_key, "release")?;
        entry.state = EntryState::Pending;
        let seq = entry.seq;
        self.pending.insert(seq);
        Ok(())
    }

    async fn requeue_leased(&mut self) -> FcResult<usize> {
        let mut moved = 0;
        for entry in self.entries.values_mut() {
            if entry.state == EntryState::Leased {
                entry.state = EntryState::Pending;
                self.pending.insert(entry.seq);
                moved += 1;
            }
        }
        Ok(moved)
    }

    async fn counts(&self) -> FcResult<FrontierCounts> {
        let mut counts = FrontierCounts {
            aliases: self.known.len() - self.entries.len(),
            ..FrontierCounts::default()
        };
        for entry in self.entries.values() {
            match entry.state {
                EntryState::Pending => counts.pending += 1,
                EntryState::Leased => counts.leased += 1,
                EntryState::Done => counts.done += 1,
                EntryState::Failed => counts.failed += 1,
            }
        }
        Ok(counts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::DedupPolicy;
    use url::Url;

    fn entry(raw: &str) -> NewEntry {
        NewEntry {
            identity: UrlIdentity::new(Url::parse(raw).unwrap(), &DedupPolicy::default()),
            depth: 0,
            source: Source::Link,
            external: false,
            discovered_from: None,
        }
    }

    fn frontier(limit: usize, max_urls: usize) -> InMemoryFrontier {
        InMemoryFrontier::new(FrontierBudget { limit, max_urls })
    }

    #[tokio::test]
    async fn enqueue_is_deduplicated_and_leased_in_admission_order() {
        let mut f = frontier(10, 100);
        assert_eq!(
            f.enqueue_if_new(entry("https://a.test/1")).await.unwrap(),
            EnqueueOutcome::Added { seq: 0 }
        );
        assert_eq!(
            f.enqueue_if_new(entry("https://a.test/2")).await.unwrap(),
            EnqueueOutcome::Added { seq: 1 }
        );
        // Same key (the fragment is not part of it).
        assert_eq!(
            f.enqueue_if_new(entry("https://a.test/1#x")).await.unwrap(),
            EnqueueOutcome::Duplicate
        );
        let first = f.lease().await.unwrap().unwrap();
        assert_eq!(first.identity.dedup_key, "https://a.test/1");
        assert_eq!((first.state, first.attempts), (EntryState::Leased, 1));
        let second = f.lease().await.unwrap().unwrap();
        assert_eq!(second.identity.dedup_key, "https://a.test/2");
        assert!(f.lease().await.unwrap().is_none());
        // A released entry goes back to the front of the line, ahead of later arrivals.
        f.enqueue_if_new(entry("https://a.test/3")).await.unwrap();
        f.release("https://a.test/2").await.unwrap();
        let again = f.lease().await.unwrap().unwrap();
        assert_eq!(
            (again.identity.dedup_key.as_str(), again.attempts),
            ("https://a.test/2", 2)
        );
        f.complete("https://a.test/1").await.unwrap();
        f.fail("https://a.test/2").await.unwrap();
        assert_eq!(
            f.counts().await.unwrap(),
            FrontierCounts {
                pending: 1,
                leased: 0,
                done: 1,
                failed: 1,
                aliases: 0
            }
        );
        // Finished entries are still known.
        assert_eq!(
            f.enqueue_if_new(entry("https://a.test/2")).await.unwrap(),
            EnqueueOutcome::Duplicate
        );
    }

    #[tokio::test]
    async fn transitions_require_a_lease() {
        let mut f = frontier(10, 100);
        f.enqueue_if_new(entry("https://a.test/1")).await.unwrap();
        assert_eq!(
            f.complete("https://a.test/1").await.unwrap_err().code,
            ErrorCode::Conflict
        );
        assert_eq!(
            f.fail("https://a.test/nope").await.unwrap_err().code,
            ErrorCode::NotFound
        );
        f.lease().await.unwrap();
        f.complete("https://a.test/1").await.unwrap();
        assert_eq!(
            f.release("https://a.test/1").await.unwrap_err().code,
            ErrorCode::Conflict
        );
    }

    #[tokio::test]
    async fn limit_caps_admissions_and_max_urls_caps_everything_known() {
        let mut f = frontier(2, 4);
        f.enqueue_if_new(entry("https://a.test/1")).await.unwrap();
        f.enqueue_if_new(entry("https://a.test/2")).await.unwrap();
        assert_eq!(
            f.enqueue_if_new(entry("https://a.test/3")).await.unwrap(),
            EnqueueOutcome::LimitReached
        );
        // A duplicate is reported as such even when the limit is reached.
        assert_eq!(
            f.enqueue_if_new(entry("https://a.test/2")).await.unwrap(),
            EnqueueOutcome::Duplicate
        );
        // Finishing work does not free admission slots.
        f.lease().await.unwrap();
        f.complete("https://a.test/1").await.unwrap();
        assert_eq!(
            f.enqueue_if_new(entry("https://a.test/3")).await.unwrap(),
            EnqueueOutcome::LimitReached
        );

        let mut f = frontier(10, 3);
        f.enqueue_if_new(entry("https://a.test/1")).await.unwrap();
        assert_eq!(
            f.record_alias("https://a.test/1/", "https://a.test/1")
                .await
                .unwrap(),
            AliasOutcome::Recorded
        );
        f.enqueue_if_new(entry("https://a.test/2")).await.unwrap();
        assert_eq!(
            f.enqueue_if_new(entry("https://a.test/3")).await.unwrap(),
            EnqueueOutcome::FrontierFull
        );
        assert_eq!(
            f.record_alias("https://a.test/2/", "https://a.test/2")
                .await
                .unwrap(),
            AliasOutcome::FrontierFull
        );
        assert_eq!(f.counts().await.unwrap().aliases, 1);
    }

    #[tokio::test]
    async fn aliases_block_enqueue_and_are_idempotent_per_owner() {
        let mut f = frontier(10, 100);
        f.enqueue_if_new(entry("https://a.test/a")).await.unwrap();
        f.enqueue_if_new(entry("https://a.test/b")).await.unwrap();
        let alias = "https://a.test/c";
        assert_eq!(
            f.record_alias(alias, "https://a.test/a").await.unwrap(),
            AliasOutcome::Recorded
        );
        assert_eq!(
            f.record_alias(alias, "https://a.test/a").await.unwrap(),
            AliasOutcome::Existing
        );
        assert_eq!(
            f.record_alias(alias, "https://a.test/b").await.unwrap(),
            AliasOutcome::KnownElsewhere
        );
        // An entry's own key is trivially its alias; another entry's key is not.
        assert_eq!(
            f.record_alias("https://a.test/a", "https://a.test/a")
                .await
                .unwrap(),
            AliasOutcome::Existing
        );
        assert_eq!(
            f.record_alias("https://a.test/b", "https://a.test/a")
                .await
                .unwrap(),
            AliasOutcome::KnownElsewhere
        );
        assert_eq!(
            f.enqueue_if_new(entry(alias)).await.unwrap(),
            EnqueueOutcome::Duplicate
        );
        assert!(f.entry(alias).is_none());
    }

    #[tokio::test]
    async fn snapshot_round_trips_and_requeues_dead_leases() {
        let mut f = frontier(10, 100);
        for n in 1..=4 {
            f.enqueue_if_new(entry(&format!("https://a.test/{n}")))
                .await
                .unwrap();
        }
        f.lease().await.unwrap();
        f.complete("https://a.test/1").await.unwrap();
        f.lease().await.unwrap();
        f.fail("https://a.test/2").await.unwrap();
        f.lease().await.unwrap(); // 3 stays leased: the "process" dies here.
        f.record_alias("https://a.test/1/", "https://a.test/1")
            .await
            .unwrap();

        let snapshot = f.snapshot();
        let mut restored = InMemoryFrontier::restore(f.budget, snapshot.clone()).unwrap();
        assert_eq!(restored.snapshot(), snapshot);
        assert_eq!(restored.counts().await.unwrap(), f.counts().await.unwrap());
        // New admissions continue the sequence instead of reusing numbers.
        assert_eq!(
            restored
                .enqueue_if_new(entry("https://a.test/5"))
                .await
                .unwrap(),
            EnqueueOutcome::Added { seq: 4 }
        );
        assert_eq!(restored.requeue_leased().await.unwrap(), 1);
        let order: Vec<String> = {
            let mut keys = Vec::new();
            while let Some(e) = restored.lease().await.unwrap() {
                keys.push(e.identity.dedup_key);
            }
            keys
        };
        assert_eq!(
            order,
            ["https://a.test/3", "https://a.test/4", "https://a.test/5"]
        );
        assert_eq!(
            restored.entry("https://a.test/3").map(|e| e.attempts),
            Some(2)
        );

        let mut broken = snapshot;
        broken
            .aliases
            .push(("https://a.test/1".into(), "https://a.test/2".into()));
        assert!(InMemoryFrontier::restore(f.budget, broken).is_err());
    }

    #[test]
    fn budget_clamps_the_request_limit() {
        let budgets = BudgetConfig::default();
        let b = FrontierBudget::for_crawl(usize::MAX, &budgets);
        assert_eq!(
            (b.limit, b.max_urls),
            (budgets.max_crawl_limit, budgets.max_frontier_urls)
        );
        assert_eq!(FrontierBudget::for_crawl(7, &budgets).limit, 7);
    }
}
