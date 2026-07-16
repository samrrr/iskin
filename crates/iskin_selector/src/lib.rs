//! iskin_selector — memory read path (L3).
//!
//! Push-based context assembly: given a goal, selects relevant facts and
//! packs them into a context block. The LLM never searches memory — memory
//! is pushed to it (the polar opposite of pull-based RAG).
//!
//! Selection algorithm (first version, per P1):
//! 1. Keyword scoring — tokenize the goal statement, score each fact by how
//!    many goal words appear in its statement, keep the best matches.
//! 2. Entity-graph expansion — for the facts that matched, look up their
//!    entities, find neighboring entities in the graph, and pull in facts
//!    bound to those neighbors (lower priority, fills remaining slots).
//!
//! TODO: semantic embeddings + BM25 (tantivy) once keyword matching proves
//! insufficient on real workloads.

use std::collections::HashSet;

use iskin_types::traits::{EntityGraph, FactStore, IskinError, Selector};
use iskin_types::{EntityId, Fact, FactId, Goal};

/// A context block assembled for one LLM reasoning stream.
#[derive(Debug, Clone, PartialEq)]
pub struct LlmContext {
    /// Facts selected as relevant to the goal, most relevant first.
    pub facts: Vec<Fact>,
    /// Human/LLM-readable header, e.g. "3 facts selected for goal: ...".
    pub summary: String,
}

impl LlmContext {
    /// Pack already-selected facts into a context block for the LLM.
    pub fn assemble(goal: &Goal, facts: Vec<Fact>) -> Self {
        let summary = format!(
            "{} facts selected for goal: {}",
            facts.len(),
            goal.statement
        );
        LlmContext { facts, summary }
    }
}

/// Push-based fact selector: keyword scoring + entity-graph expansion.
pub struct PushSelector {
    /// How many facts to return at most.
    pub max_facts: usize,
}

impl PushSelector {
    /// Convenience: select facts for `goal` and assemble them into a context block.
    pub fn assemble_context(
        &self,
        goal: &Goal,
        fact_store: &dyn FactStore,
        entity_graph: &dyn EntityGraph,
    ) -> Result<LlmContext, IskinError> {
        let selected_facts = self.select(goal, fact_store, entity_graph)?;
        Ok(LlmContext::assemble(goal, selected_facts))
    }

    /// Facts whose statements share words with the goal, best first.
    /// Ties break on fact id (older facts first) for deterministic output.
    fn score_by_keywords(&self, goal: &Goal, all_facts: &[Fact]) -> Vec<Fact> {
        let goal_words = tokenize_words(&goal.statement);
        if goal_words.is_empty() {
            return Vec::new();
        }

        let mut scored_facts: Vec<(usize, Fact)> = all_facts
            .iter()
            .filter_map(|fact| {
                let fact_words = tokenize_words(&fact.statement);
                let matching_word_count = goal_words.intersection(&fact_words).count();
                if matching_word_count > 0 {
                    Some((matching_word_count, fact.clone()))
                } else {
                    None
                }
            })
            .collect();

        scored_facts.sort_by(|(score_a, fact_a), (score_b, fact_b)| {
            score_b.cmp(score_a).then(fact_a.id.0.cmp(&fact_b.id.0))
        });
        scored_facts.truncate(self.max_facts);
        scored_facts.into_iter().map(|(_, fact)| fact).collect()
    }

    /// Expand the selection over the entity graph: facts bound to entities
    /// neighboring the already-selected facts' entities fill remaining slots.
    fn expand_by_entity_graph(
        &self,
        selected_facts: &mut Vec<Fact>,
        all_facts: &[Fact],
        entity_graph: &dyn EntityGraph,
    ) -> Result<(), IskinError> {
        if selected_facts.len() >= self.max_facts {
            return Ok(());
        }

        let mut neighbor_entity_ids: HashSet<EntityId> = HashSet::new();
        for fact in selected_facts.iter() {
            for entity_id in &fact.entities {
                neighbor_entity_ids.extend(entity_graph.neighbors(*entity_id)?);
            }
        }

        let already_selected_ids: HashSet<FactId> =
            selected_facts.iter().map(|fact| fact.id).collect();

        let mut expansion_facts: Vec<Fact> = all_facts
            .iter()
            .filter(|fact| {
                !already_selected_ids.contains(&fact.id)
                    && fact
                        .entities
                        .iter()
                        .any(|entity_id| neighbor_entity_ids.contains(entity_id))
            })
            .cloned()
            .collect();
        expansion_facts.sort_by_key(|fact| fact.id.0);

        let remaining_slots = self.max_facts - selected_facts.len();
        expansion_facts.truncate(remaining_slots);
        selected_facts.extend(expansion_facts);
        Ok(())
    }
}

impl Selector for PushSelector {
    fn select(
        &self,
        goal: &Goal,
        fact_store: &dyn FactStore,
        entity_graph: &dyn EntityGraph,
    ) -> Result<Vec<Fact>, IskinError> {
        if self.max_facts == 0 {
            return Ok(Vec::new());
        }

        let all_facts = fact_store.all()?;
        let mut selected_facts = self.score_by_keywords(goal, &all_facts);
        self.expand_by_entity_graph(&mut selected_facts, &all_facts, entity_graph)?;
        Ok(selected_facts)
    }
}

/// Lowercased word set of a statement. Splits on any non-alphanumeric
/// character, so "iskin-core" yields {"iskin", "core"}.
fn tokenize_words(statement: &str) -> HashSet<String> {
    statement
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| word.to_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskin_types::{FactKind, FactSource, GoalId};

    /// Minimal in-memory FactStore for tests: Vec-backed, no persistence.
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
    }

    /// Minimal in-memory EntityGraph for tests: undirected edge list.
    struct TestEntityGraph {
        edges: Vec<(EntityId, EntityId)>,
    }

    impl TestEntityGraph {
        fn empty() -> Self {
            TestEntityGraph { edges: Vec::new() }
        }
    }

    impl EntityGraph for TestEntityGraph {
        fn related(&self, id: EntityId, _relation: &str) -> Result<Vec<EntityId>, IskinError> {
            self.neighbors(id)
        }

        fn neighbors(&self, id: EntityId) -> Result<Vec<EntityId>, IskinError> {
            Ok(self
                .edges
                .iter()
                .filter_map(|(from, to)| {
                    if *from == id {
                        Some(*to)
                    } else if *to == id {
                        Some(*from)
                    } else {
                        None
                    }
                })
                .collect())
        }
    }

    fn test_goal(statement: &str) -> Goal {
        Goal {
            id: GoalId(1),
            statement: statement.to_string(),
            parent: None,
        }
    }

    fn test_fact(id: u64, statement: &str, entities: Vec<EntityId>) -> Fact {
        Fact {
            id: FactId(id),
            kind: FactKind::Observation,
            source: FactSource::ToolReturned,
            entities,
            statement: statement.to_string(),
            confidence: 1.0,
            valid_from: None,
            valid_until: None,
            recorded_at: 0,
        }
    }

    #[test]
    fn test_empty_store_returns_empty() {
        let fact_store = TestFactStore::new();
        let entity_graph = TestEntityGraph::empty();
        let selector = PushSelector { max_facts: 5 };

        let selected = selector
            .select(&test_goal("build error"), &fact_store, &entity_graph)
            .expect("select on empty store must not fail");
        assert!(selected.is_empty());
    }

    #[test]
    fn test_keyword_match() {
        let mut fact_store = TestFactStore::new();
        let entity_id = EntityId(1);
        fact_store
            .insert(test_fact(
                1,
                "build failed on missing import",
                vec![entity_id],
            ))
            .expect("insert must succeed");
        fact_store
            .insert(test_fact(
                2,
                "user lives in Saint Petersburg",
                vec![entity_id],
            ))
            .expect("insert must succeed");
        let entity_graph = TestEntityGraph::empty();
        let selector = PushSelector { max_facts: 5 };

        let selected = selector
            .select(&test_goal("fix build error"), &fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, FactId(1));
    }

    #[test]
    fn test_no_match_returns_empty() {
        let mut fact_store = TestFactStore::new();
        fact_store
            .insert(test_fact(
                1,
                "user lives in Saint Petersburg",
                vec![EntityId(1)],
            ))
            .expect("insert must succeed");
        let entity_graph = TestEntityGraph::empty();
        let selector = PushSelector { max_facts: 5 };

        let selected = selector
            .select(
                &test_goal("deploy hysteria config"),
                &fact_store,
                &entity_graph,
            )
            .expect("select must succeed");
        assert!(selected.is_empty());
    }

    #[test]
    fn test_respects_max_facts() {
        let mut fact_store = TestFactStore::new();
        for fact_number in 1..=10 {
            fact_store
                .insert(test_fact(
                    fact_number,
                    &format!("build issue number {}", fact_number),
                    vec![EntityId(1)],
                ))
                .expect("insert must succeed");
        }
        let entity_graph = TestEntityGraph::empty();
        let selector = PushSelector { max_facts: 3 };

        let selected = selector
            .select(&test_goal("build issue"), &fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(selected.len(), 3);
    }

    #[test]
    fn test_higher_score_wins() {
        let mut fact_store = TestFactStore::new();
        fact_store
            .insert(test_fact(1, "build ran", vec![EntityId(1)]))
            .expect("insert must succeed");
        fact_store
            .insert(test_fact(2, "build error in iskin core", vec![EntityId(1)]))
            .expect("insert must succeed");
        let entity_graph = TestEntityGraph::empty();
        let selector = PushSelector { max_facts: 1 };

        let selected = selector
            .select(
                &test_goal("fix build error in iskin core"),
                &fact_store,
                &entity_graph,
            )
            .expect("select must succeed");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, FactId(2));
    }

    #[test]
    fn test_entity_expansion() {
        let entity_x = EntityId(1);
        let entity_y = EntityId(2);
        let mut fact_store = TestFactStore::new();
        // Matches the goal by keywords, bound to entity X.
        fact_store
            .insert(test_fact(1, "build error in iskin core", vec![entity_x]))
            .expect("insert must succeed");
        // No keyword overlap with the goal, but bound to entity Y — a graph
        // neighbor of X — so expansion must pull it in.
        fact_store
            .insert(test_fact(
                2,
                "types crate was renamed recently",
                vec![entity_y],
            ))
            .expect("insert must succeed");
        // No keyword overlap and no graph connection — must stay out.
        fact_store
            .insert(test_fact(
                3,
                "user prefers Russian replies",
                vec![EntityId(3)],
            ))
            .expect("insert must succeed");
        let entity_graph = TestEntityGraph {
            edges: vec![(entity_x, entity_y)],
        };
        let selector = PushSelector { max_facts: 5 };

        let selected = selector
            .select(&test_goal("fix build error"), &fact_store, &entity_graph)
            .expect("select must succeed");
        let selected_ids: Vec<FactId> = selected.iter().map(|fact| fact.id).collect();
        assert_eq!(selected_ids, vec![FactId(1), FactId(2)]);
    }

    #[test]
    fn test_expansion_respects_max_facts() {
        let entity_x = EntityId(1);
        let entity_y = EntityId(2);
        let mut fact_store = TestFactStore::new();
        fact_store
            .insert(test_fact(1, "build error in iskin core", vec![entity_x]))
            .expect("insert must succeed");
        for fact_number in 2..=5 {
            fact_store
                .insert(test_fact(
                    fact_number,
                    &format!("unrelated statement {}", fact_number),
                    vec![entity_y],
                ))
                .expect("insert must succeed");
        }
        let entity_graph = TestEntityGraph {
            edges: vec![(entity_x, entity_y)],
        };
        let selector = PushSelector { max_facts: 2 };

        let selected = selector
            .select(&test_goal("fix build error"), &fact_store, &entity_graph)
            .expect("select must succeed");
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].id, FactId(1));
    }

    #[test]
    fn test_assemble_context_summary() {
        let mut fact_store = TestFactStore::new();
        fact_store
            .insert(test_fact(
                1,
                "build failed on missing import",
                vec![EntityId(1)],
            ))
            .expect("insert must succeed");
        let entity_graph = TestEntityGraph::empty();
        let selector = PushSelector { max_facts: 5 };

        let context = selector
            .assemble_context(&test_goal("fix build error"), &fact_store, &entity_graph)
            .expect("assemble_context must succeed");
        assert_eq!(context.facts.len(), 1);
        assert_eq!(
            context.summary,
            "1 facts selected for goal: fix build error"
        );
    }
}
