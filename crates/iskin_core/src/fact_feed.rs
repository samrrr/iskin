//! Fact Feed — incremental fact injection into reasoning streams.
//!
//! Drip-feeds relevant facts into a reasoning stream's transcript per
//! `docs/design/fact-feed.md`. Each fact appears at most once in the
//! current context window.
//!
//! ## Selection algorithm (interim)
//!
//! 1. Take the transcript tail (~2 KB).
//! 2. Call the query LLM: "produce search keywords from this context".
//! 3. Split the returned keywords, match against all fact statements
//!    via simple token overlap.
//! 4. Filter out already-injected facts.
//! 5. Return up to `batch_size` facts, sorted by relevance.
//!
//! BM25 / tantivy will replace step 3–5 in a later milestone.

use std::collections::HashSet;

use iskin_types::traits::{FactStore, LlmCaller, LlmRequest};
use iskin_types::{Fact, FactId, FactKind, FactSource, Timestamp};

/// A system that drip-feeds relevant facts into a reasoning stream's transcript.
/// Each fact appears at most once in the current context window.
pub struct FactFeed {
    /// Facts currently visible in the transcript window.
    injected: HashSet<FactId>,
    batch_size: usize,
    /// LLM for query generation (cheap, fast). Can share the same
    /// `DeepSeekClient` instance as the main LLM caller.
    query_llm: Box<dyn LlmCaller + Send + Sync>,
}

impl FactFeed {
    /// Create a new FactFeed.
    ///
    /// `query_llm` generates search keywords from the transcript tail.
    /// `batch_size` caps the number of facts injected per system message.
    pub fn new(query_llm: Box<dyn LlmCaller + Send + Sync>, batch_size: usize) -> Self {
        Self {
            injected: HashSet::new(),
            batch_size,
            query_llm,
        }
    }

    /// Generate the next batch of facts to inject.
    ///
    /// 1. Take transcript tail.
    /// 2. Call LLM: "produce a search query for relevant facts".
    /// 3. Search fact store with query (keyword overlap — interim).
    /// 4. Filter out already-injected.
    /// 5. Return up to `batch_size` facts.
    pub fn next_batch(
        &mut self,
        transcript_tail: &str,
        goal: &str,
        store: &dyn FactStore,
    ) -> Vec<Fact> {
        if self.batch_size == 0 {
            return Vec::new();
        }

        // 1–2: Generate search query from the transcript tail + goal via LLM.
        let query = self.generate_query(transcript_tail, goal);

        // 3. Get all facts and score by keyword overlap.
        let all_facts = match store.all() {
            Ok(facts) => facts,
            Err(_) => return Vec::new(),
        };

        // 4. Filter out already-injected and score remaining.
        let mut scored: Vec<(usize, &Fact)> = all_facts
            .iter()
            .filter(|f| !self.injected.contains(&f.id))
            .map(|f| (keyword_overlap_score(&query, &f.statement), f))
            .collect();

        // Sort by score descending, then by fact id ascending (deterministic tiebreak).
        scored.sort_by(|(a_score, a_fact), (b_score, b_fact)| {
            b_score
                .cmp(a_score)
                .then_with(|| a_fact.id.0.cmp(&b_fact.id.0))
        });

        // 5. Take top batch_size with score > 0.
        scored
            .into_iter()
            .filter(|(score, _)| *score > 0)
            .take(self.batch_size)
            .map(|(_, fact)| fact.clone())
            .collect()
    }

    /// Mark facts as injected (called after they're placed in the transcript).
    pub fn mark_injected(&mut self, fact_ids: &[FactId]) {
        for id in fact_ids {
            self.injected.insert(*id);
        }
    }

    /// Evict facts from `injected` when compaction drops old messages from
    /// the transcript window. The invariant is: `injected` ≡ facts currently
    /// present in the visible window.
    pub fn evict(&mut self, dropped_fact_ids: &[FactId]) {
        for id in dropped_fact_ids {
            self.injected.remove(id);
        }
    }

    /// Generate search keywords from the transcript tail via the query LLM.
    fn generate_query(&self, tail: &str, goal: &str) -> String {
        let prompt = format!(
            "Given the following context from a coding agent's recent thinking and the goal, \
             produce a list of search keywords (space-separated, lowercased) to find relevant \
             facts from the agent's knowledge base. Include entity names, file paths, tool names, \
             error messages, crate names, and technical terms mentioned.\n\n\
             GOAL: {goal}\n\n\
             RECENT CONTEXT:\n{tail}\n\n\
             KEYWORDS:"
        );

        match self.query_llm.call(LlmRequest::from_prompt(prompt)) {
            Ok(response) => response.text.trim().to_lowercase(),
            Err(_) => String::new(),
        }
    }
}

/// Simple keyword overlap score: count how many query keywords appear in the
/// statement. Each keyword match contributes 1. Higher score = more overlap.
fn keyword_overlap_score(query: &str, statement: &str) -> usize {
    if query.is_empty() {
        return 0;
    }
    let query_lower = query.to_lowercase();
    let stmt_lower = statement.to_lowercase();
    let keywords: Vec<&str> = query_lower.split_whitespace().collect();

    if keywords.is_empty() {
        return 0;
    }

    keywords
        .iter()
        .filter(|kw| stmt_lower.contains(*kw))
        .count()
}

/// Render facts as injection lines, per `docs/design/fact-feed.md`:
///
/// ```text
/// - [<type>] <statement> (conf <0.0–1.0>, <coarse age>)
/// ```
#[allow(dead_code)]
pub fn render_fact_lines(facts: &[Fact]) -> String {
    let now = current_unix_timestamp();
    facts
        .iter()
        .map(|f| {
            let type_label = fact_type_label(f);
            let age = coarse_age(f.recorded_at, now);
            format!(
                "- [{}] {} (conf {:.1}, {})",
                type_label, f.statement, f.confidence, age
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Label for a fact's type: project / environment / experience / rule /
/// instruction / belief. Derived from `FactKind` (+ `FactSource` for the
/// project-vs-environment split: `EnvObserved` → environment).
fn fact_type_label(fact: &Fact) -> &'static str {
    if matches!(fact.source, FactSource::EnvObserved) {
        return "environment";
    }
    match fact.kind {
        FactKind::World => "project",
        FactKind::Experience => "experience",
        FactKind::ProceduralRule => "rule",
        FactKind::Instruction => "instruction",
        FactKind::Belief => "belief",
        FactKind::Observation => {
            if matches!(fact.source, FactSource::EnvObserved) {
                "environment"
            } else {
                "observation"
            }
        }
    }
}

/// Coarse age bucket for display: just now / ~1 hour / ~N hours / ~1 day /
/// ~N days / ~1 week / ~1 month / ~N months / ~1 year+. Precision is
/// intentionally low — the model only needs a feel for staleness.
pub fn coarse_age(recorded_at: Timestamp, now: Timestamp) -> String {
    let age_secs = (now - recorded_at).max(0) as u64;

    // < 10 minutes
    if age_secs < 600 {
        return "just now".to_string();
    }

    // 10 min to < 2 hours → ~1 hour
    if age_secs < 7200 {
        return "~1 hour".to_string();
    }

    let hours = age_secs / 3600;

    // ~N hours (< 24h)
    if hours < 24 {
        return format!("~{} hours", hours);
    }

    let days = age_secs / 86400;

    // ~1 day
    if days == 1 {
        return "~1 day".to_string();
    }
    // ~N days (< 1 week = 7d)
    if days < 7 {
        return format!("~{} days", days);
    }

    // ~1 week (< 2 weeks)
    if days < 14 {
        return "~1 week".to_string();
    }

    // ~N weeks < 4 weeks → fall through to days
    // ~1 month (< 2 months = ~60 days)
    if days < 60 {
        return "~1 month".to_string();
    }

    let months = days / 30;

    // ~N months (< 12 months)
    if months < 12 {
        return format!("~{} months", months);
    }

    // ~1 year+
    let years = months / 12;
    if years == 1 {
        "~1 year+".to_string()
    } else {
        format!("~{} years+", years)
    }
}

/// Current wall-clock Unix timestamp in seconds.
fn current_unix_timestamp() -> Timestamp {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock is set before the Unix epoch")
        .as_secs() as Timestamp
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskin_types::traits::{
        FactStore as FactStoreTrait, LlmCaller as LlmCallerTrait, LlmRequest, LlmResponse,
    };
    use iskin_types::{EntityId, Fact, FactId, FactKind, FactSource, IskinError};

    // ── Test FactStore ─────────────────────────────────────────────────

    struct TestFactStore {
        facts: Vec<Fact>,
    }

    impl TestFactStore {
        fn new(facts: Vec<Fact>) -> Self {
            Self { facts }
        }

        fn with_ids(fact_specs: Vec<(u64, &str)>) -> Self {
            let facts = fact_specs
                .into_iter()
                .map(|(id, statement)| Fact {
                    id: FactId(id),
                    kind: FactKind::Observation,
                    source: FactSource::EnvObserved,
                    entities: vec![EntityId(1)],
                    statement: statement.to_string(),
                    confidence: 1.0,
                    valid_from: None,
                    valid_until: None,
                    recorded_at: current_unix_timestamp(),
                    access_count: 0,
                })
                .collect();
            Self { facts }
        }
    }

    impl FactStoreTrait for TestFactStore {
        fn insert(&mut self, _fact: Fact) -> Result<FactId, IskinError> {
            unimplemented!()
        }

        fn get(&self, _id: FactId) -> Result<Option<Fact>, IskinError> {
            Ok(None)
        }

        fn all(&self) -> Result<Vec<Fact>, IskinError> {
            Ok(self.facts.clone())
        }

        fn touch(&mut self, _id: FactId) -> Result<(), IskinError> {
            Ok(())
        }
    }

    // ── Test LlmCaller for query generation ────────────────────────────

    /// LLM caller that returns a fixed search query.
    struct FixedQueryLlmCaller {
        query: String,
    }

    impl FixedQueryLlmCaller {
        fn new(query: &str) -> Self {
            Self {
                query: query.to_string(),
            }
        }
    }

    impl LlmCallerTrait for FixedQueryLlmCaller {
        fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
            Ok(LlmResponse {
                text: self.query.clone(),
                thinking: None,
            })
        }
    }

    // ── FactFeed tests ─────────────────────────────────────────────────

    #[test]
    fn fact_feed_next_batch_returns_relevant_facts() {
        let store = TestFactStore::with_ids(vec![
            (1, "clang is not installed on this machine"),
            (2, "cargo build failed with type error in main.rs"),
            (3, "sushi is delicious"),
            (4, "Rust edition 2024 is used in the workspace"),
        ]);

        let mut feed = FactFeed::new(
            Box::new(FixedQueryLlmCaller::new("build cargo error rust")),
            10,
        );

        let batch = feed.next_batch("I need to fix the build", "fix build error", &store);

        // Should include fact 2 (strong overlap with "build", "cargo", "error")
        // Should include fact 4 (overlap with "rust")
        // Should NOT include fact 1 (no overlap with query) or fact 3 (sushi)
        let ids: Vec<u64> = batch.iter().map(|f| f.id.0).collect();
        assert!(ids.contains(&2), "must contain cargo build error fact");
        assert!(ids.contains(&4), "must contain rust edition fact");
        assert!(!ids.contains(&1), "clang fact has no keyword overlap");
        assert!(!ids.contains(&3), "sushi fact has no keyword overlap");
    }

    #[test]
    fn fact_feed_does_not_reinject_already_injected_facts() {
        let store = TestFactStore::with_ids(vec![
            (1, "important fact about build failures"),
            (2, "another build fact"),
        ]);

        let mut feed = FactFeed::new(Box::new(FixedQueryLlmCaller::new("build")), 10);

        // First batch.
        let batch1 = feed.next_batch("build context", "fix build", &store);
        assert!(!batch1.is_empty());

        // Mark injected.
        let ids1: Vec<FactId> = batch1.iter().map(|f| f.id).collect();
        feed.mark_injected(&ids1);

        // Second batch — should not re-inject the same facts.
        let batch2 = feed.next_batch("build context", "fix build", &store);
        for fact in &batch2 {
            assert!(
                !ids1.contains(&fact.id),
                "fact {} was already injected",
                fact.id.0
            );
        }
    }

    #[test]
    fn fact_feed_evict_allows_reinjection() {
        let store = TestFactStore::with_ids(vec![(1, "build fails on missing import")]);

        let mut feed = FactFeed::new(Box::new(FixedQueryLlmCaller::new("build import")), 10);

        // Inject fact 1.
        let batch1 = feed.next_batch("build error", "fix build", &store);
        let ids: Vec<FactId> = batch1.iter().map(|f| f.id).collect();
        feed.mark_injected(&ids);

        // Second call — nothing, already injected.
        let batch2 = feed.next_batch("build error", "fix build", &store);
        assert!(batch2.is_empty());

        // Evict.
        feed.evict(&ids);

        // Now fact 1 is eligible again.
        let batch3 = feed.next_batch("build error", "fix build", &store);
        assert!(!batch3.is_empty());
        assert_eq!(batch3[0].id.0, 1);
    }

    #[test]
    fn fact_feed_respects_batch_size() {
        let facts: Vec<(u64, &str)> = (1..=20).map(|i| (i, "build error")).collect();
        let store = TestFactStore::with_ids(facts);

        let mut feed = FactFeed::new(Box::new(FixedQueryLlmCaller::new("build error")), 5);

        let batch = feed.next_batch("build error", "fix", &store);
        assert_eq!(batch.len(), 5);
    }

    #[test]
    fn fact_feed_batch_size_zero_returns_empty() {
        let store = TestFactStore::with_ids(vec![(1, "build error")]);

        let mut feed = FactFeed::new(Box::new(FixedQueryLlmCaller::new("build")), 0);

        let batch = feed.next_batch("build error", "fix", &store);
        assert!(batch.is_empty());
    }

    #[test]
    fn fact_feed_returns_empty_when_no_matches() {
        let store = TestFactStore::with_ids(vec![(1, "sushi recipe")]);

        let mut feed = FactFeed::new(
            Box::new(FixedQueryLlmCaller::new("build compile compile")),
            10,
        );

        let batch = feed.next_batch("build error", "fix", &store);
        assert!(batch.is_empty());
    }

    #[test]
    fn fact_feed_deterministic_order_on_ties() {
        let store = TestFactStore::with_ids(vec![
            (3, "build error"),
            (1, "build error"),
            (2, "build error"),
        ]);

        let mut feed = FactFeed::new(Box::new(FixedQueryLlmCaller::new("build error")), 10);

        // Run twice — should produce identical order.
        let batch1 = feed.next_batch("x", "x", &store);
        let ids1: Vec<u64> = batch1.iter().map(|f| f.id.0).collect();

        feed.evict(&[FactId(1), FactId(2), FactId(3)]);
        let batch2 = feed.next_batch("x", "x", &store);
        let ids2: Vec<u64> = batch2.iter().map(|f| f.id.0).collect();

        assert_eq!(ids1, ids2, "order must be deterministic");
        // Tiebreak is by FactId ascending.
        assert_eq!(ids1, vec![1, 2, 3]);
    }

    #[test]
    fn fact_feed_higher_scored_facts_come_first() {
        let store = TestFactStore::with_ids(vec![
            (1, "sushi"),
            (2, "build error in main.rs"),
            (3, "build"),
        ]);

        let mut feed = FactFeed::new(Box::new(FixedQueryLlmCaller::new("build error main")), 10);

        let batch = feed.next_batch("build error", "fix", &store);
        let ids: Vec<u64> = batch.iter().map(|f| f.id.0).collect();

        // Fact 2 matches "build", "error", "main" → score 3
        // Fact 3 matches "build" → score 1
        // Fact 1 matches nothing → excluded
        assert_eq!(ids[0], 2, "fact 2 has highest overlap");
        assert_eq!(ids[1], 3, "fact 3 has some overlap");
        assert!(!ids.contains(&1), "sushi has no overlap");
    }

    // ── Coarse age tests ──────────────────────────────────────────────

    #[test]
    fn coarse_age_just_now() {
        let now = 1_000_000;
        assert_eq!(coarse_age(now, now), "just now");
        assert_eq!(coarse_age(now - 599, now), "just now");
    }

    #[test]
    fn coarse_age_1_hour() {
        let now = 1_000_000;
        assert_eq!(coarse_age(now - 600, now), "~1 hour");
        assert_eq!(coarse_age(now - 3599, now), "~1 hour");
        assert_eq!(coarse_age(now - 3600, now), "~1 hour");
    }

    #[test]
    fn coarse_age_N_hours() {
        let now = 1_000_000;
        assert_eq!(coarse_age(now - 7200, now), "~2 hours");
        assert_eq!(coarse_age(now - 82800, now), "~23 hours");
    }

    #[test]
    fn coarse_age_1_day() {
        let now = 1_000_000;
        assert_eq!(coarse_age(now - 86400, now), "~1 day");
        assert_eq!(coarse_age(now - 172799, now), "~1 day");
    }

    #[test]
    fn coarse_age_N_days() {
        let now = 1_000_000;
        assert_eq!(coarse_age(now - 172800, now), "~2 days");
        assert_eq!(coarse_age(now - 518400, now), "~6 days");
    }

    #[test]
    fn coarse_age_1_week() {
        let now = 1_000_000;
        assert_eq!(coarse_age(now - 604800, now), "~1 week");
        assert_eq!(coarse_age(now - 1209599, now), "~1 week");
    }

    #[test]
    fn coarse_age_1_month() {
        let now = 1_000_000;
        // 14 days → ~1 month
        assert_eq!(coarse_age(now - 1209600, now), "~1 month");
        assert_eq!(coarse_age(now - 5183999, now), "~1 month");
    }

    #[test]
    fn coarse_age_N_months() {
        let now = 1_000_000;
        // 60 days = 2 months
        assert_eq!(coarse_age(now - 5184000, now), "~2 months");
        // 330 days = 11 months
        assert_eq!(coarse_age(now - 28512000, now), "~11 months");
    }

    #[test]
    fn coarse_age_1_year_plus() {
        let now = 1_000_000;
        // 365 days
        assert_eq!(coarse_age(now - 31536000, now), "~1 year+");
        // 730 days = 2 years
        assert_eq!(coarse_age(now - 63072000, now), "~2 years+");
    }

    // ── Fact rendering tests ──────────────────────────────────────────

    #[test]
    fn render_fact_lines_correct_format() {
        let now = current_unix_timestamp();
        let facts = vec![
            Fact {
                id: FactId(1),
                kind: FactKind::Observation,
                source: FactSource::EnvObserved,
                entities: vec![EntityId(1)],
                statement: "clang is not installed".to_string(),
                confidence: 0.9,
                valid_from: None,
                valid_until: None,
                recorded_at: now,
                access_count: 0,
            },
            Fact {
                id: FactId(2),
                kind: FactKind::World,
                source: FactSource::LlmInferred,
                entities: vec![EntityId(1)],
                statement: "tests live in crates/iskin/tests/".to_string(),
                confidence: 0.8,
                valid_from: None,
                valid_until: None,
                recorded_at: now - 432000, // 5 days ago
                access_count: 0,
            },
        ];

        let rendered = render_fact_lines(&facts);
        assert!(rendered.contains("[environment] clang is not installed (conf 0.9, just now)"));
        assert!(
            rendered.contains("[project] tests live in crates/iskin/tests/ (conf 0.8, ~5 days)")
        );
    }

    #[test]
    fn fact_type_label_maps_correctly() {
        let now = current_unix_timestamp();
        let env_fact = Fact {
            id: FactId(1),
            kind: FactKind::Observation,
            source: FactSource::EnvObserved,
            entities: vec![EntityId(1)],
            statement: "test".to_string(),
            confidence: 1.0,
            valid_from: None,
            valid_until: None,
            recorded_at: now,
            access_count: 0,
        };
        assert_eq!(fact_type_label(&env_fact), "environment");

        let obs_fact = Fact {
            id: FactId(2),
            kind: FactKind::Observation,
            source: FactSource::ToolReturned,
            entities: vec![EntityId(1)],
            statement: "test".to_string(),
            confidence: 1.0,
            valid_from: None,
            valid_until: None,
            recorded_at: now,
            access_count: 0,
        };
        assert_eq!(fact_type_label(&obs_fact), "observation");

        let world_fact = Fact {
            id: FactId(3),
            kind: FactKind::World,
            source: FactSource::LlmInferred,
            entities: vec![EntityId(1)],
            statement: "test".to_string(),
            confidence: 1.0,
            valid_from: None,
            valid_until: None,
            recorded_at: now,
            access_count: 0,
        };
        assert_eq!(fact_type_label(&world_fact), "project");

        let exp_fact = Fact {
            id: FactId(4),
            kind: FactKind::Experience,
            source: FactSource::LlmInferred,
            entities: vec![EntityId(1)],
            statement: "test".to_string(),
            confidence: 1.0,
            valid_from: None,
            valid_until: None,
            recorded_at: now,
            access_count: 0,
        };
        assert_eq!(fact_type_label(&exp_fact), "experience");

        let rule_fact = Fact {
            id: FactId(5),
            kind: FactKind::ProceduralRule,
            source: FactSource::LlmInferred,
            entities: vec![EntityId(1)],
            statement: "test".to_string(),
            confidence: 1.0,
            valid_from: None,
            valid_until: None,
            recorded_at: now,
            access_count: 0,
        };
        assert_eq!(fact_type_label(&rule_fact), "rule");

        let instr_fact = Fact {
            id: FactId(6),
            kind: FactKind::Instruction,
            source: FactSource::UserSaid,
            entities: vec![EntityId(1)],
            statement: "test".to_string(),
            confidence: 1.0,
            valid_from: None,
            valid_until: None,
            recorded_at: now,
            access_count: 0,
        };
        assert_eq!(fact_type_label(&instr_fact), "instruction");

        let belief_fact = Fact {
            id: FactId(7),
            kind: FactKind::Belief,
            source: FactSource::LlmInferred,
            entities: vec![EntityId(1)],
            statement: "test".to_string(),
            confidence: 1.0,
            valid_from: None,
            valid_until: None,
            recorded_at: now,
            access_count: 0,
        };
        assert_eq!(fact_type_label(&belief_fact), "belief");
    }

    #[test]
    fn keyword_overlap_score_exact_match() {
        let score = keyword_overlap_score("build error", "build error in main.rs");
        assert_eq!(score, 2);
    }

    #[test]
    fn keyword_overlap_score_case_insensitive() {
        let score = keyword_overlap_score("BUILD Error", "build error in main.rs");
        assert_eq!(score, 2);
    }

    #[test]
    fn keyword_overlap_score_partial() {
        let score = keyword_overlap_score("build compile error import", "build error in main.rs");
        assert_eq!(score, 2); // "build" and "error" match; "compile" and "import" don't
    }

    #[test]
    fn keyword_overlap_score_no_match() {
        let score = keyword_overlap_score("sushi pizza", "build error");
        assert_eq!(score, 0);
    }

    #[test]
    fn keyword_overlap_score_empty_query() {
        let score = keyword_overlap_score("", "build error");
        assert_eq!(score, 0);
    }
}
