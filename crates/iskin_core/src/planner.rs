//! Planner — turns user intents into [`Plan`] graphs via LLM.
//!
//! M2.4b: simple — produces a linear chain inside a single root group.
//! DAG/branching with parallel edges comes in M2.9.
//!
//! The Planner holds its own `LlmCaller` (separate from the Impl worker's)
//! so the main stream can plan without borrowing the worker's LLM.

use std::sync::Arc;

use iskin_prompts::render_planner_prompt;
use iskin_types::config::Limits;
use iskin_types::plan::{
    LeafStatus, Plan, PlanEdge, PlanGroup, PlanId, PlanLeaf, PlanNode, PlanNodeId,
};
use iskin_types::traits::{IskinError, LlmCaller, LlmRequest};
use iskin_types::EntityId;

/// Errors returned by [`Planner::plan`].
#[derive(Debug, thiserror::Error)]
pub enum PlannerError {
    #[error("LLM call failed: {0}")]
    Llm(String),
    #[error("LLM returned invalid JSON: {0}")]
    InvalidJson(String),
    #[error("plan validation failed: {0}")]
    InvalidPlan(String),
}

impl From<IskinError> for PlannerError {
    fn from(error: IskinError) -> Self {
        PlannerError::Llm(error.to_string())
    }
}

/// JSON shape the LLM must produce.
#[derive(Debug, serde::Deserialize)]
struct RawPlanResponse {
    goal: String,
    steps: Vec<RawStep>,
}

#[derive(Debug, serde::Deserialize)]
struct RawStep {
    id: String,
    description: String,
}

/// Plans user intents into [`Plan`] graphs.
///
/// Carries its own `LlmCaller` — the main stream uses this to call the LLM
/// for planning, independently of the Impl worker's pipeline.
pub struct Planner {
    llm: Box<dyn LlmCaller + Send>,
    limits: Arc<Limits>,
}

impl Planner {
    /// Build a planner with its own LLM caller and the system-wide limits.
    pub fn new(llm: Box<dyn LlmCaller + Send>, limits: Arc<Limits>) -> Self {
        Self { llm, limits }
    }

    /// Ask the LLM to decompose `intent` into a [`Plan`].
    ///
    /// M2.4b: always produces a single root group with the steps as leaves
    /// connected by a linear chain of edges (s1 → s2, s2 → s3, …).
    /// Branching and parallelism come in M2.9.
    ///
    /// `entities` bind the plan leaves to the entity graph so the selector
    /// can surface them later (P25 — facts without entities are invisible).
    pub fn plan(&self, intent: &str, entities: Vec<EntityId>) -> Result<Plan, PlannerError> {
        let prompt = render_planner_prompt(intent);
        let response = self
            .llm
            .call(LlmRequest { prompt })
            .map_err(PlannerError::from)?;

        let raw = parse_plan_response(&response.text)?;
        self.build_plan(raw, entities)
    }

    /// Convert a parsed LLM response into a validated [`Plan`].
    fn build_plan(
        &self,
        raw: RawPlanResponse,
        entities: Vec<EntityId>,
    ) -> Result<Plan, PlannerError> {
        if raw.steps.is_empty() {
            return Err(PlannerError::InvalidPlan("plan has no steps".to_string()));
        }
        if raw.steps.len() > self.limits.max_group_children {
            return Err(PlannerError::InvalidPlan(format!(
                "plan has {} steps, exceeding the limit of {}",
                raw.steps.len(),
                self.limits.max_group_children
            )));
        }

        let mut nodes = std::collections::HashMap::new();
        let mut child_ids = Vec::with_capacity(raw.steps.len());
        let mut seen_ids = std::collections::HashSet::new();

        for step in &raw.steps {
            let node_id = PlanNodeId(step.id.clone());
            if node_id.0.is_empty() {
                return Err(PlannerError::InvalidPlan(
                    "step id must not be empty".to_string(),
                ));
            }
            if node_id.0 == "root" {
                return Err(PlannerError::InvalidPlan(
                    "'root' is reserved and cannot be used as a step id".to_string(),
                ));
            }
            if !seen_ids.insert(node_id.clone()) {
                return Err(PlannerError::InvalidPlan(format!(
                    "duplicate step id '{}'",
                    node_id.0
                )));
            }
            if step.description.trim().is_empty() {
                return Err(PlannerError::InvalidPlan(format!(
                    "step '{}' has an empty description",
                    node_id.0
                )));
            }
            child_ids.push(node_id.clone());
            nodes.insert(
                node_id.clone(),
                PlanNode::Leaf(PlanLeaf {
                    id: node_id,
                    goal: step.description.clone(),
                    entities: entities.clone(),
                    status: LeafStatus::Pending,
                    result: None,
                }),
            );
        }

        // Linear chain edges: s1 → s2, s2 → s3, …
        let edges: Vec<PlanEdge> = child_ids
            .windows(2)
            .map(|pair| PlanEdge {
                from: pair[0].clone(),
                to: pair[1].clone(),
            })
            .collect();

        let root_group = PlanNode::Group(PlanGroup {
            id: PlanNodeId("root".to_string()),
            title: "plan".to_string(),
            children: child_ids,
            edges,
        });
        let root_id = root_group.id().clone();
        nodes.insert(root_id.clone(), root_group);

        let plan = Plan {
            id: PlanId(uuid::Uuid::new_v4().to_string()),
            goal: raw.goal,
            root: root_id,
            nodes,
            created_at: chrono::Utc::now(),
        };

        plan.validate(&self.limits)
            .map_err(|violations| PlannerError::InvalidPlan(violations.join("; ")))?;

        Ok(plan)
    }
}

/// Parse the LLM's raw text into a [`RawPlanResponse`].
fn parse_plan_response(text: &str) -> Result<RawPlanResponse, PlannerError> {
    let json_block = extract_json_block(text);
    serde_json::from_str(json_block).map_err(|parse_error| {
        PlannerError::InvalidJson(format!(
            "failed to parse plan JSON: {parse_error}. Raw text (first 300 chars): {}",
            truncate_chars_for_error(text, 300)
        ))
    })
}

/// Extract a JSON object from text that may be wrapped in markdown fences.
/// Reused from the core transition parser.
fn extract_json_block(text: &str) -> &str {
    let text = text.trim();

    if let Some(inner) = text
        .strip_prefix("```json")
        .and_then(|stripped| stripped.strip_suffix("```"))
    {
        return inner.trim();
    }
    if let Some(inner) = text
        .strip_prefix("```")
        .and_then(|stripped| stripped.strip_suffix("```"))
    {
        return inner.trim();
    }

    if let Some(start) = text.find('{') {
        if let Some(end) = text.rfind('}') {
            if start <= end {
                return &text[start..=end];
            }
        }
    }

    text
}

fn truncate_chars_for_error(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut truncated: String = trimmed.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_limits, MockLlmCaller};

    fn make_entities() -> Vec<EntityId> {
        vec![EntityId(1)]
    }

    fn make_planner(llm: Box<dyn LlmCaller + Send>) -> Planner {
        Planner::new(llm, test_limits())
    }

    fn valid_plan_json() -> &'static str {
        r#"{"goal": "create a config loader", "steps": [
            {"id": "s1", "description": "Write loader.rs with Config struct"},
            {"id": "s2", "description": "Add serde derive macros"},
            {"id": "s3", "description": "Compile and verify no errors"}
        ]}"#
    }

    fn two_step_plan_json() -> &'static str {
        r#"{"goal": "create hello world", "steps": [
            {"id": "s1", "description": "Write main.rs"},
            {"id": "s2", "description": "Add Cargo.toml"}
        ]}"#
    }

    #[test]
    fn plan_parses_valid_json() {
        let raw = parse_plan_response(valid_plan_json()).expect("valid JSON must parse");
        assert_eq!(raw.goal, "create a config loader");
        assert_eq!(raw.steps.len(), 3);
        assert_eq!(raw.steps[0].id, "s1");
        assert_eq!(raw.steps[2].description, "Compile and verify no errors");
    }

    #[test]
    fn plan_parses_json_in_markdown_fence() {
        let fenced = format!("```json\n{}\n```", valid_plan_json());
        let raw = parse_plan_response(&fenced).expect("fenced JSON must parse");
        assert_eq!(raw.steps.len(), 3);
    }

    #[test]
    fn plan_rejects_invalid_json() {
        let error =
            parse_plan_response("not json at all").expect_err("invalid JSON must be rejected");
        match error {
            PlannerError::InvalidJson(msg) => {
                assert!(msg.contains("failed to parse plan JSON"), "got: {msg}");
            }
            other => panic!("expected InvalidJson, got: {other}"),
        }
    }

    #[test]
    fn planner_builds_correct_plan_graph() {
        let planner = make_planner(Box::new(MockLlmCaller::new(valid_plan_json())));
        let plan = planner
            .plan("test intent", make_entities())
            .expect("plan must be built");

        assert_eq!(plan.goal, "create a config loader");
        assert_eq!(plan.root.0, "root");

        // 3 leaves + 1 root group = 4 nodes
        assert_eq!(plan.nodes.len(), 4);

        // Root group must have 3 children in the right order
        let root_group = match &plan.nodes[&PlanNodeId("root".to_string())] {
            PlanNode::Group(group) => group,
            other => panic!("root must be a group, got: {other:?}"),
        };
        assert_eq!(root_group.children.len(), 3);
        assert_eq!(root_group.children[0].0, "s1");
        assert_eq!(root_group.children[1].0, "s2");
        assert_eq!(root_group.children[2].0, "s3");

        // Linear edges: s1→s2, s2→s3
        assert_eq!(root_group.edges.len(), 2);
        assert_eq!(
            root_group.edges[0],
            PlanEdge {
                from: PlanNodeId("s1".to_string()),
                to: PlanNodeId("s2".to_string()),
            }
        );
        assert_eq!(
            root_group.edges[1],
            PlanEdge {
                from: PlanNodeId("s2".to_string()),
                to: PlanNodeId("s3".to_string()),
            }
        );
    }

    #[test]
    fn planner_passes_entities_to_leaves() {
        let entities = vec![EntityId(42), EntityId(7)];
        let planner = make_planner(Box::new(MockLlmCaller::new(valid_plan_json())));
        let plan = planner
            .plan("test", entities.clone())
            .expect("plan must be built");

        for node_id in &["s1", "s2", "s3"] {
            match &plan.nodes[&PlanNodeId(node_id.to_string())] {
                PlanNode::Leaf(leaf) => {
                    assert_eq!(
                        leaf.entities, entities,
                        "leaf {node_id} must carry entities"
                    );
                }
                other => panic!("{node_id} must be a leaf, got: {other:?}"),
            }
        }
    }

    #[test]
    fn planner_rejects_empty_plan() {
        let empty = r#"{"goal": "nothing", "steps": []}"#;
        let planner = make_planner(Box::new(MockLlmCaller::new(empty)));
        let error = planner
            .plan("do nothing", make_entities())
            .expect_err("empty steps must be rejected");
        match error {
            PlannerError::InvalidPlan(msg) => {
                assert!(msg.contains("has no steps"), "got: {msg}");
            }
            other => panic!("expected InvalidPlan, got: {other}"),
        }
    }

    #[test]
    fn planner_rejects_too_many_steps() {
        // 11 steps exceeds max_group_children (10 in test defaults)
        let steps_json: Vec<String> = (1..=11)
            .map(|n| format!(r#"{{"id": "s{n}", "description": "step {n}"}}"#))
            .collect();
        let too_many = format!(
            r#"{{"goal": "huge", "steps": [{}]}}"#,
            steps_json.join(", ")
        );
        let planner = make_planner(Box::new(MockLlmCaller::new(&too_many)));
        let error = planner
            .plan("do everything", make_entities())
            .expect_err("11 steps must be rejected");
        match error {
            PlannerError::InvalidPlan(msg) => {
                assert!(msg.contains("exceeding the limit"), "got: {msg}");
            }
            other => panic!("expected InvalidPlan, got: {other}"),
        }
    }

    #[test]
    fn planner_rejects_duplicate_step_ids() {
        let dup = r#"{"goal": "test", "steps": [
            {"id": "s1", "description": "first"},
            {"id": "s1", "description": "duplicate"}
        ]}"#;
        let planner = make_planner(Box::new(MockLlmCaller::new(dup)));
        let error = planner
            .plan("test", make_entities())
            .expect_err("duplicate step ids must be rejected");
        match error {
            PlannerError::InvalidPlan(msg) => {
                assert!(msg.contains("duplicate step id"), "got: {msg}");
            }
            other => panic!("expected InvalidPlan, got: {other}"),
        }
    }

    #[test]
    fn planner_rejects_empty_step_id() {
        let empty_id = r#"{"goal": "test", "steps": [
            {"id": "", "description": "bad step"}
        ]}"#;
        let planner = make_planner(Box::new(MockLlmCaller::new(empty_id)));
        let error = planner
            .plan("test", make_entities())
            .expect_err("empty step id must be rejected");
        match error {
            PlannerError::InvalidPlan(msg) => {
                assert!(msg.contains("step id must not be empty"), "got: {msg}");
            }
            other => panic!("expected InvalidPlan, got: {other}"),
        }
    }

    #[test]
    fn planner_rejects_empty_step_description() {
        let empty_desc = r#"{"goal": "test", "steps": [
            {"id": "s1", "description": "  "}
        ]}"#;
        let planner = make_planner(Box::new(MockLlmCaller::new(empty_desc)));
        let error = planner
            .plan("test", make_entities())
            .expect_err("empty step description must be rejected");
        match error {
            PlannerError::InvalidPlan(msg) => {
                assert!(msg.contains("empty description"), "got: {msg}");
            }
            other => panic!("expected InvalidPlan, got: {other}"),
        }
    }

    #[test]
    fn planner_rejects_reserved_root_id() {
        let root_id = r#"{"goal": "test", "steps": [
            {"id": "s1", "description": "first"},
            {"id": "root", "description": "bad step"}
        ]}"#;
        let planner = make_planner(Box::new(MockLlmCaller::new(root_id)));
        let error = planner
            .plan("test", make_entities())
            .expect_err("'root' as step id must be rejected");
        match error {
            PlannerError::InvalidPlan(msg) => {
                assert!(msg.contains("reserved"), "got: {msg}");
            }
            other => panic!("expected InvalidPlan, got: {other}"),
        }
    }

    #[test]
    fn planner_propagates_llm_error() {
        use crate::test_support::MockLlmCallerError;
        let planner = make_planner(Box::new(MockLlmCallerError));
        let error = planner
            .plan("test", make_entities())
            .expect_err("LLM error must be propagated");
        match error {
            PlannerError::Llm(msg) => {
                assert!(msg.contains("mock LLM failure"), "got: {msg}");
            }
            other => panic!("expected Llm, got: {other}"),
        }
    }

    #[test]
    fn planner_single_step_plan_is_valid() {
        let single = r#"{"goal": "build", "steps": [
            {"id": "s1", "description": "cargo build"}
        ]}"#;
        let planner = make_planner(Box::new(MockLlmCaller::new(single)));
        let plan = planner
            .plan("build", make_entities())
            .expect("single-step plan must be valid");

        let root_group = match &plan.nodes[&PlanNodeId("root".to_string())] {
            PlanNode::Group(group) => group,
            other => panic!("root must be a group, got: {other:?}"),
        };
        assert_eq!(root_group.children.len(), 1);
        // Single step → no edges (no predecessor/successor)
        assert!(root_group.edges.is_empty());
    }

    #[test]
    fn planner_two_step_plan_has_single_edge() {
        let planner = make_planner(Box::new(MockLlmCaller::new(two_step_plan_json())));
        let plan = planner
            .plan("hello", make_entities())
            .expect("two-step plan must be valid");

        let root_group = match &plan.nodes[&PlanNodeId("root".to_string())] {
            PlanNode::Group(group) => group,
            other => panic!("root must be a group, got: {other:?}"),
        };
        assert_eq!(root_group.edges.len(), 1);
        assert_eq!(
            root_group.edges[0],
            PlanEdge {
                from: PlanNodeId("s1".to_string()),
                to: PlanNodeId("s2".to_string()),
            }
        );
    }
}
