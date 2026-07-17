//! iskin_selector — memory read path (L3).
//!
//! Push-based context assembly: given a goal, the selector ranks every live
//! (non-expired) fact in the store into four lists and hands them to
//! `iskin_core` for prompt construction. The LLM never searches memory —
//! memory is pushed to it (the polar opposite of pull-based RAG).
//!
//! Selection algorithm (2026-07-17 redesign):
//!
//! 1. *Expired filter* — facts whose `valid_until` is in the past are
//!    skipped. They return only via `WorldModel::get_expired_facts` (direct
//!    store access, not through the selector).
//!
//! 2. *Four ranked lists*:
//!    - **Fresh** — recency score: `1.0 / (1.0 + age_hours)`.
//!    - **Trusted** — confidence score: `confidence` value directly.
//!    - **Hot** — access-frequency score: `min(access_count / 10, 1.0)`.
//!    - **Best** — weighted combination (default weights: Fresh 0.3,
//!      Trusted 0.4, Hot 0.3), each list truncated to `max_facts`.
//!
//! 3. *Access tracking* — facts selected for the `best` list have their
//!    access count bumped through `FactStore::touch`, making them gradually
//!    "hotter" across repeated selection passes.

use iskin_types::traits::{EntityGraph, FactStore, IskinError, Selector};
use iskin_types::{Fact, FactScores, Goal, RankedFacts, ScoredFact, Timestamp};
use std::time::{SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------------
// Scoring constants
// ---------------------------------------------------------------------------

/// Access-count divisor for the hot score: `min(access_count / SATURATION, 1.0)`.
const ACCESS_COUNT_SATURATION: f64 = 10.0;

/// Seconds in an hour, for recency computation.
const SECONDS_PER_HOUR: f64 = 3600.0;

// ---------------------------------------------------------------------------
// PushSelector
// ---------------------------------------------------------------------------

/// Push-based selection with four ranked lists.
///
/// Selection is deterministic: identical input always produces identical
/// output. Ties within a ranked list are broken by fact id (oldest first).
pub struct PushSelector {
    /// Per-list capacity. Each of the four lists is independently truncated.
    pub max_facts: usize,
    /// Weight of the recency score in the combined (best) score.
    pub fresh_weight: f64,
    /// Weight of the confidence score in the combined (best) score.
    pub trusted_weight: f64,
    /// Weight of the access-frequency score in the combined (best) score.
    pub hot_weight: f64,
}

impl PushSelector {
    /// Constructor with default weights: fresh=0.3, trusted=0.4, hot=0.3.
    pub fn new(max_facts: usize) -> Self {
        Self {
            max_facts,
            fresh_weight: 0.3,
            trusted_weight: 0.4,
            hot_weight: 0.3,
        }
    }
}

// ---------------------------------------------------------------------------
// Selector trait impl
// ---------------------------------------------------------------------------

impl Selector for PushSelector {
    fn select(
        &self,
        _goal: &Goal,
        fact_store: &mut dyn FactStore,
        _entity_graph: &dyn EntityGraph,
    ) -> Result<RankedFacts, IskinError> {
        if self.max_facts == 0 {
            return Ok(RankedFacts::default());
        }

        let now = current_unix_timestamp();
        let all_facts = fact_store.all()?;

        // Gate: drop expired facts. Everything else is a candidate.
        let live: Vec<&Fact> = all_facts
            .iter()
            .filter(|fact| !fact.is_expired_at(now))
            .collect();

        // Compute separate per-category scores for every candidate.
        #[derive(Debug, Clone)]
        struct Candidate<'a> {
            fact: &'a Fact,
            fresh_score: f64,
            trusted_score: f64,
            hot_score: f64,
            combined_score: f64,
        }

        let candidates: Vec<Candidate<'_>> = live
            .iter()
            .map(|fact| {
                let age_seconds = (now - fact.recorded_at) as f64;
                let age_hours = (age_seconds / SECONDS_PER_HOUR).max(0.0);
                let fresh_score = 1.0 / (1.0 + age_hours);
                let trusted_score = fact.confidence as f64;
                let hot_score = (fact.access_count as f64 / ACCESS_COUNT_SATURATION).min(1.0);
                let combined_score = fresh_score * self.fresh_weight
                    + trusted_score * self.trusted_weight
                    + hot_score * self.hot_weight;
                Candidate {
                    fact,
                    fresh_score,
                    trusted_score,
                    hot_score,
                    combined_score,
                }
            })
            .collect();

        // ── Fresh list: sort by recency desc, tiebreak on fact id ────
        let mut fresh_sorted = candidates.clone();
        fresh_sorted.sort_by(|a, b| {
            b.fresh_score
                .partial_cmp(&a.fresh_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.fact.id.0.cmp(&b.fact.id.0))
        });
        fresh_sorted.truncate(self.max_facts);

        // ── Trusted list: sort by confidence desc, tiebreak on fact id ──
        let mut trusted_sorted = candidates.clone();
        trusted_sorted.sort_by(|a, b| {
            b.trusted_score
                .partial_cmp(&a.trusted_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.fact.id.0.cmp(&b.fact.id.0))
        });
        trusted_sorted.truncate(self.max_facts);

        // ── Hot list: sort by access count desc, tiebreak on fact id ──
        let mut hot_sorted = candidates.clone();
        hot_sorted.sort_by(|a, b| {
            b.hot_score
                .partial_cmp(&a.hot_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.fact.id.0.cmp(&b.fact.id.0))
        });
        hot_sorted.truncate(self.max_facts);

        // ── Best list: sort by combined score desc, tiebreak on fact id ──
        let mut best_sorted = candidates;
        best_sorted.sort_by(|a, b| {
            b.combined_score
                .partial_cmp(&a.combined_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.fact.id.0.cmp(&b.fact.id.0))
        });
        best_sorted.truncate(self.max_facts);

        // ── Build result ──────────────────────────────────────────────
        let fresh: Vec<Fact> = fresh_sorted.into_iter().map(|c| c.fact.clone()).collect();
        let trusted: Vec<Fact> = trusted_sorted.into_iter().map(|c| c.fact.clone()).collect();
        let hot: Vec<Fact> = hot_sorted.into_iter().map(|c| c.fact.clone()).collect();
        let best: Vec<ScoredFact> = best_sorted
            .iter()
            .map(|c| ScoredFact {
                fact: c.fact.clone(),
                scores: FactScores {
                    fresh: c.fresh_score,
                    trusted: c.trusted_score,
                    hot: c.hot_score,
                    combined: c.combined_score,
                },
            })
            .collect();

        // ── Touch selected facts: bump access_count for best-list entries ──
        for scored in &best {
            let _ = fact_store.touch(scored.fact.id);
        }

        Ok(RankedFacts {
            fresh,
            trusted,
            hot,
            best,
        })
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Current wall-clock Unix timestamp in seconds.
fn current_unix_timestamp() -> Timestamp {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is set before the Unix epoch")
        .as_secs() as Timestamp
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use iskin_types::{EntityId, FactId, FactKind, FactSource};

    /// Minimal in-memory FactStore for tests. No persistence.
    struct TestFactStore {
        facts: Vec<Fact>,
    }

    impl TestFactStore {
        fn new() -> Self {
            TestFactStore { facts: Vec::new() }
        }
    }

    impl FactStore for TestFactStore {
        fn insert(&mut self, fact: Fact) -> Result<FactId, IskinError> {
            let id = fact.id;
            self.facts.push(fact);
            Ok(id)
        }

        fn get(&self, id: FactId) -> Result<Option<Fact>, IskinError> {
            Ok(self.facts.iter().find(|fact| fact.id == id).cloned())
        }

        fn all(&self) -> Result<Vec<Fact>, IskinError> {
            Ok(self.facts.clone())
        }

        fn touch(&mut self, id: FactId) -> Result<(), IskinError> {
            if let Some(fact) = self.facts.iter_mut().find(|f| f.id == id) {
                fact.access_count = fact.access_count.saturating_add(1);
            }
            Ok(())
        }
    }

    // -- Test helpers --------------------------------------------------------

    fn goal(statement: &str) -> Goal {
        Goal {
            id: iskin_types::GoalId(1),
            statement: statement.to_string(),
            parent: None,
        }
    }

    /// Build a fact with the given id, statement, and recency/confidence
    /// parameters. `age_seconds` controls how far in the past it was
    /// recorded — the test computes `recorded_at = now - age_seconds`.
    fn fact_at(
        id: u64,
        statement: &str,
        age_seconds: u64,
        confidence: f32,
        access_count: u64,
    ) -> Fact {
        let now = current_unix_timestamp();
        Fact {
            id: FactId(id),
            kind: FactKind::Observation,
            source: FactSource::ToolReturned,
            entities: vec![EntityId(1)],
            statement: statement.to_string(),
            confidence,
            valid_from: None,
            valid_until: None,
            recorded_at: now - age_seconds as i64,
            access_count,
        }
    }

    /// Convenience: fact recorded right now with confidence 1.0 and no accesses.
    fn fact(id: u64, statement: &str) -> Fact {
        fact_at(id, statement, 0, 1.0, 0)
    }

    /// Entity graph that returns no neighbors (graph expansion is unused in
    /// ranked selection; kept because the `Selector` trait requires it).
    struct NoOpEntityGraph;

    impl EntityGraph for NoOpEntityGraph {
        fn related(&self, _id: EntityId, _relation: &str) -> Result<Vec<EntityId>, IskinError> {
            Ok(Vec::new())
        }

        fn neighbors(&self, _id: EntityId) -> Result<Vec<EntityId>, IskinError> {
            Ok(Vec::new())
        }
    }

    // -- Basic behaviour -----------------------------------------------------

    #[test]
    fn empty_store_returns_empty() {
        let mut fact_store = TestFactStore::new();
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(5);

        let ranked = selector
            .select(&goal("build error"), &mut fact_store, &entity_graph)
            .expect("select on empty store must not fail");
        assert!(ranked.is_empty());
    }

    #[test]
    fn max_facts_zero_returns_empty() {
        let mut fact_store = TestFactStore::new();
        fact_store
            .insert(fact(1, "build failed"))
            .expect("insert must succeed");
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(0);

        let ranked = selector
            .select(&goal("fix build"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        assert!(ranked.is_empty());
    }

    #[test]
    fn all_facts_appear_when_under_limit() {
        let mut fact_store = TestFactStore::new();
        for i in 1..=3 {
            fact_store
                .insert(fact(i, &format!("fact {i}")))
                .expect("insert must succeed");
        }
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(10);

        let ranked = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(ranked.fresh.len(), 3);
        assert_eq!(ranked.trusted.len(), 3);
        assert_eq!(ranked.hot.len(), 3);
        assert_eq!(ranked.best.len(), 3);
    }

    #[test]
    fn respects_max_facts() {
        let mut fact_store = TestFactStore::new();
        for i in 1..=10 {
            fact_store
                .insert(fact(i, &format!("fact {i}")))
                .expect("insert must succeed");
        }
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(3);

        let ranked = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(ranked.fresh.len(), 3);
        assert_eq!(ranked.trusted.len(), 3);
        assert_eq!(ranked.hot.len(), 3);
        assert_eq!(ranked.best.len(), 3);
    }

    // -- Fresh ranking -------------------------------------------------------

    #[test]
    fn fresh_newest_first() {
        let mut fact_store = TestFactStore::new();
        // Fact 1 is 2 hours old, fact 2 is 0 hours old.
        fact_store
            .insert(fact_at(1, "old", 7200, 1.0, 0))
            .expect("insert must succeed");
        fact_store
            .insert(fact_at(2, "new", 0, 1.0, 0))
            .expect("insert must succeed");
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(5);

        let ranked = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(ranked.fresh[0].id, FactId(2)); // newest first
        assert_eq!(ranked.fresh[1].id, FactId(1));
    }

    // -- Trusted ranking -----------------------------------------------------

    #[test]
    fn trusted_highest_confidence_first() {
        let mut fact_store = TestFactStore::new();
        fact_store
            .insert(fact_at(1, "maybe", 0, 0.5, 0))
            .expect("insert must succeed");
        fact_store
            .insert(fact_at(2, "sure", 0, 0.95, 0))
            .expect("insert must succeed");
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(5);

        let ranked = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(ranked.trusted[0].id, FactId(2)); // confidence 0.95 > 0.5
        assert_eq!(ranked.trusted[1].id, FactId(1));
    }

    // -- Hot ranking ---------------------------------------------------------

    #[test]
    fn hot_most_accessed_first() {
        let mut fact_store = TestFactStore::new();
        fact_store
            .insert(fact_at(1, "cold", 0, 1.0, 2))
            .expect("insert must succeed");
        fact_store
            .insert(fact_at(2, "hot", 0, 1.0, 8))
            .expect("insert must succeed");
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(5);

        let ranked = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(ranked.hot[0].id, FactId(2)); // 8 accesses > 2
        assert_eq!(ranked.hot[1].id, FactId(1));
    }

    #[test]
    fn hot_score_saturates_at_access_count_10() {
        let mut fact_store = TestFactStore::new();
        fact_store
            .insert(fact_at(1, "hottest", 0, 1.0, 15))
            .expect("insert must succeed");
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(5);

        let ranked = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        // Hot score should be 1.0 (capped).
        assert_eq!(ranked.best[0].scores.hot, 1.0);
    }

    // -- Best (combined) ranking ---------------------------------------------

    #[test]
    fn best_combined_score_weights() {
        let mut fact_store = TestFactStore::new();
        // Fresh fact, medium confidence, low access → combined ≈ 1*0.3 + 0.5*0.4 + 0*0.3 = 0.5
        fact_store
            .insert(fact_at(1, "fresh but medium", 0, 0.5, 0))
            .expect("insert must succeed");
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(5);

        let ranked = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        // Fresh ≈ 1.0, Trusted = 0.5, Hot = 0.0
        // combined = 1.0*0.3 + 0.5*0.4 + 0.0*0.3 = 0.3 + 0.2 + 0.0 = 0.5
        assert!((ranked.best[0].scores.combined - 0.5).abs() < 1e-9);
    }

    #[test]
    fn best_has_scores() {
        let mut fact_store = TestFactStore::new();
        fact_store
            .insert(fact_at(1, "scored", 0, 0.8, 5))
            .expect("insert must succeed");
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(5);

        let ranked = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(ranked.best.len(), 1);
        let scored = &ranked.best[0];
        assert_eq!(scored.fact.id, FactId(1));
        assert!((scored.scores.fresh - 1.0).abs() < 1e-9); // just recorded
        assert!(
            (scored.scores.trusted - 0.8).abs() < 1e-5,
            "trusted={} not close to 0.8",
            scored.scores.trusted
        );
        assert!((scored.scores.hot - 0.5).abs() < 1e-9); // 5/10 = 0.5
    }

    // -- Expired filtering ---------------------------------------------------

    #[test]
    fn expired_facts_are_excluded() {
        let mut fact_store = TestFactStore::new();
        let now = current_unix_timestamp();
        fact_store
            .insert(Fact {
                id: FactId(1),
                kind: FactKind::Observation,
                source: FactSource::ToolReturned,
                entities: vec![EntityId(1)],
                statement: "expired".to_string(),
                confidence: 1.0,
                valid_from: None,
                valid_until: Some(now - 3600), // expired 1 hour ago
                recorded_at: now - 7200,
                access_count: 0,
            })
            .expect("insert must succeed");
        fact_store
            .insert(fact_at(2, "current", 0, 1.0, 0))
            .expect("insert must succeed");
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(5);

        let ranked = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        // Only fact 2 should appear.
        assert_eq!(ranked.fresh.len(), 1);
        assert_eq!(ranked.fresh[0].id, FactId(2));
        assert_eq!(ranked.best.len(), 1);
    }

    #[test]
    fn valid_until_in_future_is_not_expired() {
        let mut fact_store = TestFactStore::new();
        let now = current_unix_timestamp();
        fact_store
            .insert(Fact {
                id: FactId(1),
                kind: FactKind::Observation,
                source: FactSource::ToolReturned,
                entities: vec![EntityId(1)],
                statement: "temporary but still valid".to_string(),
                confidence: 1.0,
                valid_from: None,
                valid_until: Some(now + 3600), // expires in 1 hour
                recorded_at: now,
                access_count: 0,
            })
            .expect("insert must succeed");
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(5);

        let ranked = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(ranked.fresh.len(), 1);
    }

    // -- Access-count bumping ------------------------------------------------

    #[test]
    fn best_facts_get_access_count_bumped() {
        let mut fact_store = TestFactStore::new();
        fact_store
            .insert(fact_at(1, "first", 0, 1.0, 0))
            .expect("insert must succeed");
        fact_store
            .insert(fact_at(2, "second", 100, 1.0, 0))
            .expect("insert must succeed");
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(5);

        // First pass: both have access_count 0.
        let _ranked = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");

        // Both should now have access_count 1 (both are in the best list).
        let fact1 = fact_store.get(FactId(1)).unwrap().unwrap();
        let fact2 = fact_store.get(FactId(2)).unwrap().unwrap();
        assert_eq!(fact1.access_count, 1);
        assert_eq!(fact2.access_count, 1);

        // Second pass.
        let _ranked2 = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");

        let fact1 = fact_store.get(FactId(1)).unwrap().unwrap();
        let fact2 = fact_store.get(FactId(2)).unwrap().unwrap();
        assert_eq!(fact1.access_count, 2);
        assert_eq!(fact2.access_count, 2);
    }

    // -- Configurable weights ------------------------------------------------

    #[test]
    fn custom_weights_affect_best_order() {
        let mut fact_store = TestFactStore::new();
        // Fact 1: very fresh (0 sec), low confidence → favoured by fresh weight.
        fact_store
            .insert(fact_at(1, "fresh", 0, 0.1, 0))
            .expect("insert must succeed");
        // Fact 2: old (7200s = 2h), high confidence → favoured by trusted weight.
        fact_store
            .insert(fact_at(2, "trusted", 7200, 1.0, 0))
            .expect("insert must succeed");
        let entity_graph = NoOpEntityGraph;

        // Default weights (0.3/0.4/0.3) should favour trusted.
        let selector_default = PushSelector::new(5);
        let ranked_default = selector_default
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(ranked_default.best[0].fact.id, FactId(2));

        // Trust-heavy weights should keep fact 2 first.
        let selector_trust = PushSelector {
            max_facts: 5,
            fresh_weight: 0.1,
            trusted_weight: 0.8,
            hot_weight: 0.1,
        };
        let ranked_trust = selector_trust
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(ranked_trust.best[0].fact.id, FactId(2));

        // Fresh-heavy weights should flip order — fact 1 first.
        let selector_fresh = PushSelector {
            max_facts: 5,
            fresh_weight: 0.8,
            trusted_weight: 0.1,
            hot_weight: 0.1,
        };
        let ranked_fresh = selector_fresh
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(ranked_fresh.best[0].fact.id, FactId(1));
    }

    // -- Ties and determinism ------------------------------------------------

    #[test]
    fn identical_facts_produce_deterministic_order() {
        let mut fact_store = TestFactStore::new();
        // Three facts with identical properties — tiebreaker must be id.
        fact_store
            .insert(fact(3, "fact three"))
            .expect("insert must succeed");
        fact_store
            .insert(fact(1, "fact one"))
            .expect("insert must succeed");
        fact_store
            .insert(fact(2, "fact two"))
            .expect("insert must succeed");
        let entity_graph = NoOpEntityGraph;
        let selector = PushSelector::new(5);

        let ranked = selector
            .select(&goal("goal"), &mut fact_store, &entity_graph)
            .expect("select must succeed");
        // Tiebreak: lowest id first.
        assert_eq!(ranked.best[0].fact.id, FactId(1));
        assert_eq!(ranked.best[1].fact.id, FactId(2));
        assert_eq!(ranked.best[2].fact.id, FactId(3));
    }
}
