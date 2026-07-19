//! Plan graph model — a directed graph of leaves and groups.
//!
//! See `docs/design/plan-model.md`. A plan is a data structure owned by the
//! system — not text inside a prompt. Two node kinds: a [`PlanLeaf`] is an
//! atomic item and the only carrier of executable content; a [`PlanGroup`]
//! is the union of its children with directed [`PlanEdge`]s expressing
//! ordering between them. No edge between two children → they are
//! independent → candidates for parallel implementation sessions.
//!
//! Derived things are NOT stored: group status ([`PlanGroup::is_done`]),
//! node depth ([`Plan::depth`]), and leaf readiness
//! ([`Plan::is_leaf_ready`]) are all computed on the fly.
//!
//! Hard limits (depth/width) come from [`Limits`] — IskIn config, not LLM
//! discretion. [`Plan::validate`] is the deterministic graph validator run
//! after every expansion; it collects ALL violations at once (not
//! fail-fast) so the LLM can fix everything in one pass.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use petgraph::algo::is_cyclic_directed;
use petgraph::graph::DiGraph;
use serde::{Deserialize, Serialize};

use crate::config::Limits;
use crate::fact::{EntityId, FactId};

/// Unique identifier of a plan.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PlanId(pub String);

/// Unique identifier of a node (leaf or group) inside a plan.
///
/// Stays stable across lazy decomposition: an expanded leaf becomes a group
/// under the same id, so edges pointing at it remain valid.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PlanNodeId(pub String);

/// A plan — a directed graph of nodes reachable from `root`.
///
/// A subgraph is structured exactly like the whole plan — the recursion is
/// uniform; the executor does not distinguish "plan" from "subplan".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub id: PlanId,
    pub goal: String,
    pub root: PlanNodeId,
    pub nodes: HashMap<PlanNodeId, PlanNode>,
    pub created_at: DateTime<Utc>,
}

/// One node of the plan graph: either an atomic leaf or a group of children.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanNode {
    Leaf(PlanLeaf),
    Group(PlanGroup),
}

/// Atomic plan item — the only carrier of executable content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanLeaf {
    pub id: PlanNodeId,
    pub goal: String,
    /// Entities this leaf is about (P25 — facts bind to entities).
    pub entities: Vec<EntityId>,
    pub status: LeafStatus,
    pub result: Option<LeafResult>,
}

/// Execution status of a leaf.
///
/// Terminal statuses are only `Done` and `Failed`. `Escalated` is NOT
/// terminal: the implementation session is suspended — context preserved — until new
/// data arrives, then the leaf goes back to `Running`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LeafStatus {
    Pending,
    Running,
    Done,
    Failed,
    /// Needs a decision or data from the main session — the implementation session does not
    /// improvise past ambiguity; anything it cannot resolve goes up.
    Escalated {
        question: String,
    },
}

impl LeafStatus {
    /// True only for `Done` and `Failed` (plan-model.md: "Terminal statuses
    /// are only Done and Failed"). `Escalated` suspends the implementation session but
    /// does not end it.
    pub fn is_terminal(&self) -> bool {
        matches!(self, LeafStatus::Done | LeafStatus::Failed)
    }
}

/// Final outcome of a leaf — terminal the same way [`LeafStatus::Done`] and
/// [`LeafStatus::Failed`] are terminal. Used in [`LeafResult`] for the
/// summary report the main session produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeafOutcome {
    Done,
    Failed,
    Escalated,
}

/// Outcome of a leaf execution. `summary` is the LLM's self-report — the
/// plan layer does not verify it (Tribunal territory, M3).
///
/// Every completed leaf populates this structure so the main session can
/// produce a meaningful summary for the user (M2.7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeafResult {
    pub summary: String,
    pub produced_facts: Vec<FactId>,
    pub outcome: LeafOutcome,
    /// Root cause if the leaf [`LeafOutcome::Failed`].
    pub error_details: Option<String>,
    /// The question to forward to the user if the leaf
    /// [`LeafOutcome::Escalated`].
    pub escalation_question: Option<String>,
}

/// Union of its children — has no content of its own. Group status is
/// derived: all children done → group done ([`PlanGroup::is_done`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanGroup {
    pub id: PlanNodeId,
    pub title: String,
    /// At most `Limits::max_group_children` entries — enforced by
    /// [`Plan::validate`], not by construction.
    pub children: Vec<PlanNodeId>,
    /// Ordering edges. Edges live inside a group and connect only that
    /// group's children — enforced by [`Plan::validate`].
    pub edges: Vec<PlanEdge>,
}

/// Directed ordering edge: `from` completes before `to` starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEdge {
    pub from: PlanNodeId,
    pub to: PlanNodeId,
}

impl PlanNode {
    /// The node's own identifier, regardless of kind.
    pub fn id(&self) -> &PlanNodeId {
        match self {
            PlanNode::Leaf(leaf) => &leaf.id,
            PlanNode::Group(group) => &group.id,
        }
    }
}

impl PlanGroup {
    /// Derived group status: done when ALL children are done (a done leaf,
    /// or a group whose children are all done, recursively). Missing or
    /// cyclically referenced children make the group not-done — such graphs
    /// are malformed and [`Plan::validate`] reports them.
    pub fn is_done(&self, nodes: &HashMap<PlanNodeId, PlanNode>) -> bool {
        self.children_all_done(nodes, &mut HashSet::new())
    }

    fn children_all_done(
        &self,
        nodes: &HashMap<PlanNodeId, PlanNode>,
        visited: &mut HashSet<PlanNodeId>,
    ) -> bool {
        self.children.iter().all(|child_id| {
            if !visited.insert(child_id.clone()) {
                // Child cycle or duplicate child — malformed graph.
                return false;
            }
            match nodes.get(child_id) {
                Some(PlanNode::Leaf(leaf)) => leaf.status == LeafStatus::Done,
                Some(PlanNode::Group(child_group)) => child_group.children_all_done(nodes, visited),
                None => false,
            }
        })
    }
}

impl Plan {
    /// Derived nesting depth of a node, counted from the root: the root is
    /// at depth 1, its children at 2, and so on. Returns 0 when the node is
    /// not reachable from the root by walking parent links (or when the
    /// parent chain is cyclic — [`Plan::validate`] reports such graphs).
    pub fn depth(&self, node_id: &PlanNodeId) -> usize {
        let mut visited: HashSet<PlanNodeId> = HashSet::new();
        let mut current = node_id.clone();
        let mut level = 1;
        loop {
            if !visited.insert(current.clone()) {
                return 0;
            }
            if current == self.root {
                return level;
            }
            match self.parent_group_of(&current) {
                Some((parent_id, _)) => {
                    current = parent_id.clone();
                    level += 1;
                }
                None => return 0,
            }
        }
    }

    /// Derived leaf readiness: a leaf is ready when every predecessor
    /// (edges `from → node` inside its parent group) is done, and its
    /// parent group is itself unblocked by its own predecessors.
    ///
    /// Only leaves have readiness — groups carry no executable content, so
    /// a group id (or an id absent from `nodes`) returns `false`.
    pub fn is_leaf_ready(&self, node_id: &PlanNodeId) -> bool {
        if !matches!(self.nodes.get(node_id), Some(PlanNode::Leaf(_))) {
            return false;
        }
        self.is_node_ready(node_id, &mut HashSet::new())
    }

    fn is_node_ready(&self, node_id: &PlanNodeId, visited: &mut HashSet<PlanNodeId>) -> bool {
        if !visited.insert(node_id.clone()) {
            // Cyclic parent chain — malformed graph, validate() reports it.
            return false;
        }
        let Some((parent_id, parent_group)) = self.parent_group_of(node_id) else {
            return true;
        };
        let all_predecessors_done = parent_group
            .edges
            .iter()
            .filter(|edge| edge.to == *node_id)
            .all(|edge| self.is_node_done(&edge.from));
        let parent_id = parent_id.clone();
        all_predecessors_done && self.is_node_ready(&parent_id, visited)
    }

    fn is_node_done(&self, node_id: &PlanNodeId) -> bool {
        match self.nodes.get(node_id) {
            Some(PlanNode::Leaf(leaf)) => leaf.status == LeafStatus::Done,
            Some(PlanNode::Group(group)) => group.is_done(&self.nodes),
            None => false,
        }
    }

    /// The group that lists `node_id` among its children. A well-formed
    /// plan has at most one parent per node; malformed graphs may yield
    /// several candidates ([`Plan::validate`] reports them) — the group
    /// with the smallest id wins, so the answer never depends on the
    /// arbitrary `HashMap` iteration order.
    fn parent_group_of(&self, node_id: &PlanNodeId) -> Option<(&PlanNodeId, &PlanGroup)> {
        self.nodes
            .iter()
            .filter_map(|(candidate_id, node)| match node {
                PlanNode::Group(group) if group.children.contains(node_id) => {
                    Some((candidate_id, group))
                }
                _ => None,
            })
            .min_by(|(left_id, _), (right_id, _)| left_id.0.cmp(&right_id.0))
    }

    /// Deterministic graph validator, run after every expansion.
    ///
    /// Collects ALL violations instead of failing fast — the caller shows
    /// the full list to the LLM so it can fix everything in one pass.
    /// Checks: root presence, depth limit, width limit per group, orphaned
    /// edges (endpoints outside the group's children), edge cycles, missing
    /// children, and duplicate/cyclic child references.
    pub fn validate(&self, limits: &Limits) -> Result<(), Vec<String>> {
        let mut violations = Vec::new();
        if self.nodes.is_empty() {
            violations.push("plan has no nodes".to_string());
        }
        if !self.nodes.contains_key(&self.root) {
            violations.push(format!(
                "root node '{}' is missing from plan nodes",
                self.root.0
            ));
        }
        for (group_id, node) in &self.nodes {
            if let PlanNode::Group(group) = node {
                collect_group_violations(&self.nodes, group_id, group, limits, &mut violations);
            }
        }
        self.collect_depth_violations(limits, &mut violations);
        if violations.is_empty() {
            Ok(())
        } else {
            // HashMap iteration order is arbitrary — sort for a
            // deterministic report (P7: LLMs diagnose from logs).
            violations.sort();
            Err(violations)
        }
    }

    /// Walks the child tree from the root, reporting nodes reachable through
    /// more than one parent path and a depth beyond `limits.max_plan_depth`.
    fn collect_depth_violations(&self, limits: &Limits, violations: &mut Vec<String>) {
        let Some(root_node) = self.nodes.get(&self.root) else {
            // Missing root is already reported; nothing to traverse.
            return;
        };
        let mut deepest_level = 1;
        let mut visited: HashSet<&PlanNodeId> = HashSet::new();
        visited.insert(&self.root);
        let mut pending: Vec<(&PlanNode, usize)> = vec![(root_node, 1)];
        while let Some((node, level)) = pending.pop() {
            let PlanNode::Group(group) = node else {
                continue;
            };
            for child_id in &group.children {
                if !visited.insert(child_id) {
                    violations.push(format!(
                        "node '{}' is reachable through more than one parent path \
                         (duplicate child reference or child cycle)",
                        child_id.0
                    ));
                    continue;
                }
                deepest_level = deepest_level.max(level + 1);
                if let Some(child_node) = self.nodes.get(child_id) {
                    pending.push((child_node, level + 1));
                }
            }
        }
        if deepest_level > limits.max_plan_depth {
            violations.push(format!(
                "plan depth {} exceeds the limit of {}",
                deepest_level, limits.max_plan_depth
            ));
        }
    }
}

/// Width, membership, and cycle checks for a single group.
fn collect_group_violations(
    nodes: &HashMap<PlanNodeId, PlanNode>,
    group_id: &PlanNodeId,
    group: &PlanGroup,
    limits: &Limits,
    violations: &mut Vec<String>,
) {
    if group.children.len() > limits.max_group_children {
        violations.push(format!(
            "group '{}' has {} children, exceeding the limit of {}",
            group_id.0,
            group.children.len(),
            limits.max_group_children
        ));
    }
    for child_id in &group.children {
        if !nodes.contains_key(child_id) {
            violations.push(format!(
                "group '{}' lists child '{}' which is missing from plan nodes",
                group_id.0, child_id.0
            ));
        }
    }
    let children_set: HashSet<&PlanNodeId> = group.children.iter().collect();
    for edge in &group.edges {
        for endpoint in [&edge.from, &edge.to] {
            if !children_set.contains(endpoint) {
                violations.push(format!(
                    "group '{}' has an edge endpoint '{}' that is not one of its children",
                    group_id.0, endpoint.0
                ));
            }
        }
    }
    if group_edges_form_cycle(group) {
        violations.push(format!("group '{}' has a cycle in its edges", group_id.0));
    }
}

/// Cycle detection over one group's ordering edges. Edges with endpoints
/// outside the group are skipped here — they are reported as orphans by
/// [`collect_group_violations`].
fn group_edges_form_cycle(group: &PlanGroup) -> bool {
    let mut dependency_graph = DiGraph::<(), ()>::new();
    let mut index_by_child = HashMap::new();
    for child_id in &group.children {
        index_by_child
            .entry(child_id)
            .or_insert_with(|| dependency_graph.add_node(()));
    }
    for edge in &group.edges {
        if let (Some(&from_index), Some(&to_index)) =
            (index_by_child.get(&edge.from), index_by_child.get(&edge.to))
        {
            dependency_graph.add_edge(from_index, to_index, ());
        }
    }
    is_cyclic_directed(&dependency_graph)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node_id(raw: &str) -> PlanNodeId {
        PlanNodeId(raw.to_string())
    }

    fn leaf_with_status(id: &str, status: LeafStatus) -> PlanNode {
        PlanNode::Leaf(PlanLeaf {
            id: node_id(id),
            goal: format!("goal of {id}"),
            entities: Vec::new(),
            status,
            result: None,
        })
    }

    fn group_node(id: &str, children: &[&str], edges: &[(&str, &str)]) -> PlanNode {
        PlanNode::Group(PlanGroup {
            id: node_id(id),
            title: format!("title of {id}"),
            children: children.iter().map(|child| node_id(child)).collect(),
            edges: edges
                .iter()
                .map(|(from, to)| PlanEdge {
                    from: node_id(from),
                    to: node_id(to),
                })
                .collect(),
        })
    }

    fn plan_with_nodes(root: &str, node_list: Vec<PlanNode>) -> Plan {
        Plan {
            id: PlanId("plan_1".to_string()),
            goal: "test goal".to_string(),
            root: node_id(root),
            nodes: node_list
                .into_iter()
                .map(|node| (node.id().clone(), node))
                .collect(),
            created_at: Utc::now(),
        }
    }

    /// Chain inside one group: a → b → c, all pending unless overridden.
    fn chain_plan(status_a: LeafStatus, status_b: LeafStatus) -> Plan {
        plan_with_nodes(
            "root",
            vec![
                group_node("root", &["a", "b", "c"], &[("a", "b"), ("b", "c")]),
                leaf_with_status("a", status_a),
                leaf_with_status("b", status_b),
                leaf_with_status("c", LeafStatus::Pending),
            ],
        )
    }

    // --- Construction ---

    #[test]
    fn single_leaf_plan_is_valid() {
        let plan = plan_with_nodes("only", vec![leaf_with_status("only", LeafStatus::Pending)]);
        assert_eq!(plan.validate(&Limits::test_default()), Ok(()));
        assert_eq!(plan.depth(&node_id("only")), 1);
        assert!(plan.is_leaf_ready(&node_id("only")));
    }

    #[test]
    fn group_chain_plan_is_valid() {
        let plan = chain_plan(LeafStatus::Pending, LeafStatus::Pending);
        assert_eq!(plan.validate(&Limits::test_default()), Ok(()));
    }

    // --- Serde ---

    #[test]
    fn plan_serde_roundtrip() {
        let mut plan = chain_plan(LeafStatus::Done, LeafStatus::Running);
        if let Some(PlanNode::Leaf(leaf)) = plan.nodes.get_mut(&node_id("a")) {
            leaf.entities = vec![EntityId(7)];
            leaf.result = Some(LeafResult {
                summary: "did the thing".to_string(),
                produced_facts: vec![FactId(41), FactId(42)],
                outcome: LeafOutcome::Done,
                error_details: None,
                escalation_question: None,
            });
        }
        let json = serde_json::to_string(&plan).expect("plan must serialize");
        let back: Plan = serde_json::from_str(&json).expect("plan must deserialize");
        assert_eq!(plan, back);
    }

    #[test]
    fn plan_node_serde_uses_kind_tag() {
        let leaf_json = serde_json::to_string(&leaf_with_status("l", LeafStatus::Pending)).unwrap();
        assert!(leaf_json.contains("\"kind\":\"leaf\""), "{leaf_json}");

        let group_json = serde_json::to_string(&group_node("g", &[], &[])).unwrap();
        assert!(group_json.contains("\"kind\":\"group\""), "{group_json}");
    }

    #[test]
    fn leaf_status_serde_uses_status_tag() {
        let done_json = serde_json::to_string(&LeafStatus::Done).unwrap();
        assert_eq!(done_json, "{\"status\":\"done\"}");

        let escalated = LeafStatus::Escalated {
            question: "which file?".to_string(),
        };
        let escalated_json = serde_json::to_string(&escalated).unwrap();
        assert!(
            escalated_json.contains("\"status\":\"escalated\""),
            "{escalated_json}"
        );
        assert!(
            escalated_json.contains("\"question\":\"which file?\""),
            "{escalated_json}"
        );
    }

    #[test]
    fn leaf_status_serde_roundtrip_all_variants() {
        let statuses = [
            LeafStatus::Pending,
            LeafStatus::Running,
            LeafStatus::Done,
            LeafStatus::Failed,
            LeafStatus::Escalated {
                question: "need credentials".to_string(),
            },
        ];
        for status in statuses {
            let json = serde_json::to_string(&status).unwrap();
            let back: LeafStatus = serde_json::from_str(&json).unwrap();
            assert_eq!(status, back);
        }
    }

    // --- Depth ---

    #[test]
    fn depth_counts_levels_from_root() {
        let plan = plan_with_nodes(
            "root",
            vec![
                group_node("root", &["inner"], &[]),
                group_node("inner", &["leaf"], &[]),
                leaf_with_status("leaf", LeafStatus::Pending),
            ],
        );
        assert_eq!(plan.depth(&node_id("root")), 1);
        assert_eq!(plan.depth(&node_id("inner")), 2);
        assert_eq!(plan.depth(&node_id("leaf")), 3);
    }

    #[test]
    fn depth_is_zero_for_unreachable_node() {
        let plan = plan_with_nodes(
            "root",
            vec![
                group_node("root", &[], &[]),
                leaf_with_status("stray", LeafStatus::Pending),
            ],
        );
        assert_eq!(plan.depth(&node_id("stray")), 0);
        assert_eq!(plan.depth(&node_id("never_existed")), 0);
    }

    // --- Leaf readiness ---

    #[test]
    fn leaf_is_ready_when_all_predecessors_done() {
        let plan = chain_plan(LeafStatus::Done, LeafStatus::Done);
        assert!(plan.is_leaf_ready(&node_id("c")));
    }

    #[test]
    fn leaf_is_not_ready_while_predecessor_pending() {
        let plan = chain_plan(LeafStatus::Done, LeafStatus::Pending);
        assert!(plan.is_leaf_ready(&node_id("b")), "a is done, b is ready");
        assert!(!plan.is_leaf_ready(&node_id("c")), "b pending blocks c");
    }

    #[test]
    fn independent_leaves_are_ready_in_parallel() {
        let plan = plan_with_nodes(
            "root",
            vec![
                group_node("root", &["a", "b"], &[]),
                leaf_with_status("a", LeafStatus::Pending),
                leaf_with_status("b", LeafStatus::Pending),
            ],
        );
        assert!(plan.is_leaf_ready(&node_id("a")));
        assert!(plan.is_leaf_ready(&node_id("b")));
    }

    #[test]
    fn readiness_is_false_for_groups_and_unknown_ids() {
        let plan = plan_with_nodes(
            "root",
            vec![
                group_node("root", &["a"], &[]),
                leaf_with_status("a", LeafStatus::Pending),
            ],
        );
        assert!(
            !plan.is_leaf_ready(&node_id("root")),
            "groups carry no executable content and are never ready"
        );
        assert!(!plan.is_leaf_ready(&node_id("never_existed")));
    }

    #[test]
    fn leaf_readiness_waits_for_predecessor_group() {
        // root: group_first → group_second; leaf inside group_second is not
        // ready until ALL of group_first is done.
        let build = |first_leaf_status: LeafStatus| {
            plan_with_nodes(
                "root",
                vec![
                    group_node(
                        "root",
                        &["group_first", "group_second"],
                        &[("group_first", "group_second")],
                    ),
                    group_node("group_first", &["first_leaf"], &[]),
                    group_node("group_second", &["second_leaf"], &[]),
                    leaf_with_status("first_leaf", first_leaf_status),
                    leaf_with_status("second_leaf", LeafStatus::Pending),
                ],
            )
        };
        let blocked = build(LeafStatus::Running);
        assert!(!blocked.is_leaf_ready(&node_id("second_leaf")));
        let unblocked = build(LeafStatus::Done);
        assert!(unblocked.is_leaf_ready(&node_id("second_leaf")));
    }

    // --- Group done ---

    #[test]
    fn group_is_done_only_when_all_children_done() {
        let done_plan = chain_plan(LeafStatus::Done, LeafStatus::Done);
        let PlanNode::Group(root_group) = &done_plan.nodes[&node_id("root")] else {
            panic!("root must be a group");
        };
        assert!(!root_group.is_done(&done_plan.nodes), "c is still pending");

        let all_done = plan_with_nodes(
            "root",
            vec![
                group_node("root", &["a", "b"], &[]),
                leaf_with_status("a", LeafStatus::Done),
                leaf_with_status("b", LeafStatus::Done),
            ],
        );
        let PlanNode::Group(all_done_group) = &all_done.nodes[&node_id("root")] else {
            panic!("root must be a group");
        };
        assert!(all_done_group.is_done(&all_done.nodes));
    }

    #[test]
    fn group_done_recurses_into_nested_groups() {
        let build = |nested_leaf_status: LeafStatus| {
            plan_with_nodes(
                "root",
                vec![
                    group_node("root", &["inner", "top_leaf"], &[]),
                    group_node("inner", &["nested_leaf"], &[]),
                    leaf_with_status("nested_leaf", nested_leaf_status),
                    leaf_with_status("top_leaf", LeafStatus::Done),
                ],
            )
        };
        let not_done = build(LeafStatus::Running);
        let PlanNode::Group(root_group) = &not_done.nodes[&node_id("root")] else {
            panic!("root must be a group");
        };
        assert!(!root_group.is_done(&not_done.nodes));

        let done = build(LeafStatus::Done);
        let PlanNode::Group(done_root) = &done.nodes[&node_id("root")] else {
            panic!("root must be a group");
        };
        assert!(done_root.is_done(&done.nodes));
    }

    // --- Escalation semantics ---

    #[test]
    fn escalated_leaf_is_not_terminal_and_not_done() {
        let escalated = LeafStatus::Escalated {
            question: "which database?".to_string(),
        };
        assert!(!escalated.is_terminal(), "escalation suspends, not ends");
        assert!(LeafStatus::Done.is_terminal());
        assert!(LeafStatus::Failed.is_terminal());
        assert!(!LeafStatus::Pending.is_terminal());
        assert!(!LeafStatus::Running.is_terminal());

        let plan = plan_with_nodes(
            "root",
            vec![
                group_node("root", &["a"], &[]),
                leaf_with_status("a", escalated),
            ],
        );
        let PlanNode::Group(root_group) = &plan.nodes[&node_id("root")] else {
            panic!("root must be a group");
        };
        assert!(
            !root_group.is_done(&plan.nodes),
            "an escalated leaf must not count as done"
        );
    }

    // --- Validation ---

    #[test]
    fn validate_rejects_plan_deeper_than_limit() {
        // 6 levels: root → g2 → g3 → g4 → g5 → bottom_leaf, limit is 5.
        let plan = plan_with_nodes(
            "root",
            vec![
                group_node("root", &["g2"], &[]),
                group_node("g2", &["g3"], &[]),
                group_node("g3", &["g4"], &[]),
                group_node("g4", &["g5"], &[]),
                group_node("g5", &["bottom_leaf"], &[]),
                leaf_with_status("bottom_leaf", LeafStatus::Pending),
            ],
        );
        let violations = plan
            .validate(&Limits::test_default())
            .expect_err("depth 6 must violate the limit of 5");
        assert!(
            violations
                .iter()
                .any(|violation| violation.contains("depth 6 exceeds the limit of 5")),
            "{violations:?}"
        );
    }

    #[test]
    fn validate_rejects_group_wider_than_limit() {
        let child_names: Vec<String> = (1..=11).map(|n| format!("leaf_{n}")).collect();
        let child_refs: Vec<&str> = child_names.iter().map(String::as_str).collect();
        let mut node_list = vec![group_node("root", &child_refs, &[])];
        for name in &child_refs {
            node_list.push(leaf_with_status(name, LeafStatus::Pending));
        }
        let plan = plan_with_nodes("root", node_list);
        let violations = plan
            .validate(&Limits::test_default())
            .expect_err("11 children must violate the limit of 10");
        assert!(
            violations
                .iter()
                .any(|violation| violation.contains("11 children, exceeding the limit of 10")),
            "{violations:?}"
        );
    }

    #[test]
    fn validate_rejects_orphan_edge() {
        let plan = plan_with_nodes(
            "root",
            vec![
                group_node("root", &["a", "b"], &[("a", "outsider")]),
                leaf_with_status("a", LeafStatus::Pending),
                leaf_with_status("b", LeafStatus::Pending),
            ],
        );
        let violations = plan
            .validate(&Limits::test_default())
            .expect_err("edge to a non-child must be rejected");
        assert!(
            violations.iter().any(|violation| violation
                .contains("edge endpoint 'outsider' that is not one of its children")),
            "{violations:?}"
        );
    }

    #[test]
    fn validate_rejects_edge_cycle() {
        let plan = plan_with_nodes(
            "root",
            vec![
                group_node("root", &["a", "b"], &[("a", "b"), ("b", "a")]),
                leaf_with_status("a", LeafStatus::Pending),
                leaf_with_status("b", LeafStatus::Pending),
            ],
        );
        let violations = plan
            .validate(&Limits::test_default())
            .expect_err("a→b→a must be rejected as a cycle");
        assert!(
            violations
                .iter()
                .any(|violation| violation.contains("cycle in its edges")),
            "{violations:?}"
        );
    }

    #[test]
    fn validate_rejects_missing_root() {
        let plan = plan_with_nodes("ghost", vec![leaf_with_status("a", LeafStatus::Pending)]);
        let violations = plan
            .validate(&Limits::test_default())
            .expect_err("root absent from nodes must be rejected");
        assert!(
            violations
                .iter()
                .any(|violation| violation.contains("root node 'ghost' is missing")),
            "{violations:?}"
        );
    }

    #[test]
    fn validate_rejects_plan_with_no_nodes() {
        let plan = plan_with_nodes("root", Vec::new());
        let violations = plan
            .validate(&Limits::test_default())
            .expect_err("empty plan must be rejected");
        assert!(
            violations
                .iter()
                .any(|violation| violation.contains("plan has no nodes")),
            "{violations:?}"
        );
    }

    #[test]
    fn validate_rejects_child_shared_by_two_groups() {
        // "shared" is listed as a child of both g_a and g_b — one node,
        // two parent paths from the root.
        let plan = plan_with_nodes(
            "root",
            vec![
                group_node("root", &["g_a", "g_b"], &[]),
                group_node("g_a", &["shared"], &[]),
                group_node("g_b", &["shared"], &[]),
                leaf_with_status("shared", LeafStatus::Pending),
            ],
        );
        let violations = plan
            .validate(&Limits::test_default())
            .expect_err("a child with two parents must be rejected");
        assert!(
            violations.iter().any(|violation| violation
                .contains("node 'shared' is reachable through more than one parent path")),
            "{violations:?}"
        );
    }

    #[test]
    fn validate_rejects_child_listed_twice_in_same_group() {
        // "twice" appears two times in one group's children — the second
        // occurrence is a duplicate parent path to the same node.
        let plan = plan_with_nodes(
            "root",
            vec![
                group_node("root", &["twice", "twice"], &[]),
                leaf_with_status("twice", LeafStatus::Pending),
            ],
        );
        let violations = plan
            .validate(&Limits::test_default())
            .expect_err("a child listed twice in one group must be rejected");
        assert!(
            violations.iter().any(|violation| violation
                .contains("node 'twice' is reachable through more than one parent path")),
            "{violations:?}"
        );
    }

    #[test]
    fn validate_rejects_missing_child() {
        let plan = plan_with_nodes(
            "root",
            vec![
                group_node("root", &["a", "vanished"], &[]),
                leaf_with_status("a", LeafStatus::Pending),
            ],
        );
        let violations = plan
            .validate(&Limits::test_default())
            .expect_err("child absent from nodes must be rejected");
        assert!(
            violations
                .iter()
                .any(|violation| violation
                    .contains("child 'vanished' which is missing from plan nodes")),
            "{violations:?}"
        );
    }

    #[test]
    fn validate_collects_all_violations_at_once() {
        // Missing root AND an over-wide group AND an edge cycle — the
        // validator must report every problem, not stop at the first.
        let child_names: Vec<String> = (1..=11).map(|n| format!("leaf_{n}")).collect();
        let child_refs: Vec<&str> = child_names.iter().map(String::as_str).collect();
        let mut node_list = vec![group_node(
            "wide",
            &child_refs,
            &[("leaf_1", "leaf_2"), ("leaf_2", "leaf_1")],
        )];
        for name in &child_refs {
            node_list.push(leaf_with_status(name, LeafStatus::Pending));
        }
        let plan = plan_with_nodes("ghost", node_list);
        let violations = plan
            .validate(&Limits::test_default())
            .expect_err("multiple problems must be rejected");
        assert!(violations.len() >= 3, "{violations:?}");
        assert!(violations.iter().any(|v| v.contains("root node 'ghost'")));
        assert!(violations.iter().any(|v| v.contains("11 children")));
        assert!(violations.iter().any(|v| v.contains("cycle in its edges")));
    }

    // --- LeafOutcome + enriched LeafResult (M2.7) ---

    #[test]
    fn leaf_outcome_serde_roundtrip_all_variants() {
        let outcomes = [
            LeafOutcome::Done,
            LeafOutcome::Failed,
            LeafOutcome::Escalated,
        ];
        for outcome in outcomes {
            let json = serde_json::to_string(&outcome).unwrap();
            let back: LeafOutcome = serde_json::from_str(&json).unwrap();
            assert_eq!(outcome, back);
        }
    }

    #[test]
    fn leaf_result_carries_outcome_and_error_details() {
        let failed = LeafResult {
            summary: "could not write file".to_string(),
            produced_facts: Vec::new(),
            outcome: LeafOutcome::Failed,
            error_details: Some("permission denied".to_string()),
            escalation_question: None,
        };
        assert_eq!(failed.outcome, LeafOutcome::Failed);
        assert_eq!(failed.error_details.as_deref(), Some("permission denied"));

        let escalated = LeafResult {
            summary: "need credentials".to_string(),
            produced_facts: Vec::new(),
            outcome: LeafOutcome::Escalated,
            error_details: None,
            escalation_question: Some("Which API key should I use?".to_string()),
        };
        assert_eq!(escalated.outcome, LeafOutcome::Escalated);
        assert_eq!(
            escalated.escalation_question.as_deref(),
            Some("Which API key should I use?")
        );

        let done = LeafResult {
            summary: "wrote config".to_string(),
            produced_facts: vec![FactId(99)],
            outcome: LeafOutcome::Done,
            error_details: None,
            escalation_question: None,
        };
        assert_eq!(done.outcome, LeafOutcome::Done);
        assert!(done.error_details.is_none());
        assert!(done.escalation_question.is_none());
    }

    #[test]
    fn leaf_result_serde_roundtrip() {
        let result = LeafResult {
            summary: "built the crate".to_string(),
            produced_facts: vec![FactId(101), FactId(102)],
            outcome: LeafOutcome::Done,
            error_details: None,
            escalation_question: None,
        };
        let json = serde_json::to_string(&result).unwrap();
        let back: LeafResult = serde_json::from_str(&json).unwrap();
        assert_eq!(result, back);
    }

    #[test]
    fn validate_accepts_well_formed_plan() {
        let plan = plan_with_nodes(
            "root",
            vec![
                group_node("root", &["setup", "work"], &[("setup", "work")]),
                leaf_with_status("setup", LeafStatus::Done),
                group_node("work", &["x", "y"], &[("x", "y")]),
                leaf_with_status("x", LeafStatus::Pending),
                leaf_with_status("y", LeafStatus::Pending),
            ],
        );
        assert_eq!(plan.validate(&Limits::test_default()), Ok(()));
    }
}
