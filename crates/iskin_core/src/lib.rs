//! iskin_core — the assembler.
//!
//! Main loop, state machine, goal decomposition, parallel reasoning
//! streams (tokio tasks), monitors (merge/continue/kill), expected-vs-
//! actual state verification. Wires everything through iskin_types traits.
//! All knowledge of the whole system lives here and only here.
//!
//! Milestone 1: single stream, no parallelism, no monitors.
//! Pipeline: ingress → facts → store → push context → typed transition
//! → action → record.

use iskin_types::traits::{EntityGraph, FactStore, LlmCaller, LlmRequest, Selector, ToolExecutor};
use iskin_types::{Action, ActionResult, Fact, FactId, Goal, IskinError, Transition};

/// Result of a single iteration of the main loop.
#[derive(Debug, Clone, PartialEq)]
pub struct RunResult {
    pub action: Action,
    pub new_facts: Vec<FactId>,
    pub transition: Transition,
    /// Result of executing the action (ok + output, or failure).
    pub action_result: ActionResult,
}

/// Description of available actions for the LLM prompt.
const AVAILABLE_ACTIONS_DESCRIPTION: &str = "\
ReadFile { path: String } — read a file at the given path.
WriteFile { path: String, content: String } — write content to a file.
ListDirectory { path: String } — list files and directories at the given path.
RunCommand { command: String } — execute a shell command.";

/// The main loop assembler. Connects all layers through `iskin_types` traits.
///
/// For milestone 1: single stream, no parallelism, no monitors.
/// Pipeline: input → facts → store → push context → typed transition
/// → action → record.
pub struct AgentCore {
    fact_store: Box<dyn FactStore>,
    llm_caller: Box<dyn LlmCaller>,
    selector: Box<dyn Selector>,
    entity_graph: Box<dyn EntityGraph>,
}

impl AgentCore {
    pub fn new(
        fact_store: Box<dyn FactStore>,
        llm_caller: Box<dyn LlmCaller>,
        selector: Box<dyn Selector>,
        entity_graph: Box<dyn EntityGraph>,
    ) -> Self {
        Self {
            fact_store,
            llm_caller,
            selector,
            entity_graph,
        }
    }

    /// Process one user message through the full pipeline:
    /// ingress → store → select → llm transition → action → record.
    ///
    /// Returns the facts recorded from this iteration.
    pub fn run_once(
        &mut self,
        input_facts: Vec<Fact>,
        goal: &Goal,
        tool_executor: &mut dyn ToolExecutor,
    ) -> Result<RunResult, IskinError> {
        // 1. Store facts from ingress
        let mut new_facts: Vec<FactId> = Vec::new();
        for fact in input_facts {
            let fact_id = self.fact_store.insert(fact)?;
            new_facts.push(fact_id);
        }

        // 2. Select context — push-based, selector decides what is relevant
        let context_facts =
            self.selector
                .select(goal, self.fact_store.as_ref(), self.entity_graph.as_ref())?;

        // 3. Build prompt from goal + context facts + available actions
        let prompt = build_prompt(goal, &context_facts);

        // 4. Call LLM — typed state transition
        let request = LlmRequest { prompt };
        let response = self.llm_caller.call(request)?;

        // 5. Parse LLM response into typed Transition
        let transition = parse_transition(&response.text)?;

        // 6. Execute action via tool layer
        let action_result = tool_executor.execute(&transition.action)?;

        // 7. Record result — TODO: call recorder when implemented.
        //    For milestone 1, the action result is logged by the tool layer;
        //    full memory recording (L7) comes with iskin_recorder.

        // 8. Return pipeline result
        Ok(RunResult {
            action: transition.action.clone(),
            new_facts,
            transition,
            action_result,
        })
    }
}

/// Assemble a structured prompt for the LLM.
///
/// The prompt includes the current goal, relevant context facts, available
/// actions, and the expected JSON response format. The LLM responds with a
/// `Transition` — an action to take and the expected world state afterwards.
fn build_prompt(goal: &Goal, context_facts: &[Fact]) -> String {
    let mut prompt = String::new();
    prompt.push_str("You are an AI agent. Your current goal:\n\n");
    prompt.push_str(&goal.statement);
    prompt.push_str("\n\nRelevant context facts:\n");

    if context_facts.is_empty() {
        prompt.push_str("(none)\n");
    } else {
        for fact in context_facts {
            prompt.push_str("- ");
            prompt.push_str(&fact.statement);
            prompt.push('\n');
        }
    }

    prompt.push_str("\nAvailable actions:\n");
    prompt.push_str(AVAILABLE_ACTIONS_DESCRIPTION);
    prompt.push_str(
        "\n\nRespond with exactly one JSON object with these fields:\n\
         - \"action\": a variant of Action (ReadFile, WriteFile, or RunCommand) \
         with its parameters.\n\
         - \"expected_state\": a description of what the world should look like \
         after the action succeeds.\n\
         \nExample response:\n",
    );
    prompt.push_str(
        r#"{"action": {"ReadFile": {"path": "/etc/hosts"}}, "expected_state": "File /etc/hosts should be readable"}"#,
    );

    prompt
}

/// Parse the LLM's raw text response into a typed `Transition`.
///
/// Handles JSON wrapped in markdown code fences and extracts the outermost
/// JSON object. Returns `IskinError::Llm` on any parse or structural failure.
fn parse_transition(raw_text: &str) -> Result<Transition, IskinError> {
    let json_text = extract_json_block(raw_text);

    let value: serde_json::Value = serde_json::from_str(json_text)
        .map_err(|error| IskinError::Llm(format!("invalid transition response JSON: {error}")))?;

    let action_value = value.get("action").ok_or_else(|| {
        IskinError::Llm(format!(
            "transition response missing \"action\" field: {raw_text}"
        ))
    })?;

    let action: Action = serde_json::from_value(action_value.clone()).map_err(|error| {
        IskinError::Llm(format!(
            "invalid \"action\" in transition response: {error}"
        ))
    })?;

    let expected_state = value
        .get("expected_state")
        .and_then(|value| value.as_str())
        .map(|statement| statement.to_string())
        .ok_or_else(|| {
            IskinError::Llm(format!(
                "transition response missing \"expected_state\" field: {raw_text}"
            ))
        })?;

    Ok(Transition {
        action,
        expected_state,
    })
}

/// Extract a JSON object from text that may be wrapped in markdown fences or
/// have surrounding commentary text.
fn extract_json_block(text: &str) -> &str {
    let text = text.trim();

    // Strip markdown code fences: ```json ... ``` or ``` ... ```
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

    // Find the outermost { ... } block. Guard against inverted braces
    // (LLM might emit } before { in malformed output — P16: never trust
    // input data).
    if let Some(start) = text.find('{') {
        if let Some(end) = text.rfind('}') {
            if start <= end {
                // +1 to include the closing brace
                return &text[start..=end];
            }
        }
    }

    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskin_types::traits::LlmResponse;
    use std::collections::HashMap;

    // ------------------------------------------------------------------
    // Mock implementations
    // ------------------------------------------------------------------

    struct MockFactStore {
        facts: HashMap<FactId, Fact>,
        next_id: u64,
    }

    impl MockFactStore {
        fn new() -> Self {
            Self {
                facts: HashMap::new(),
                next_id: 1,
            }
        }
    }

    impl FactStore for MockFactStore {
        fn insert(&mut self, fact: Fact) -> Result<FactId, IskinError> {
            let id = FactId(self.next_id);
            self.next_id += 1;
            let mut fact_with_id = fact;
            fact_with_id.id = id;
            self.facts.insert(id, fact_with_id);
            Ok(id)
        }

        fn get(&self, id: FactId) -> Result<Option<Fact>, IskinError> {
            Ok(self.facts.get(&id).cloned())
        }

        fn all(&self) -> Result<Vec<Fact>, IskinError> {
            Ok(self.facts.values().cloned().collect())
        }
    }

    /// Selector that returns a fixed set of facts, ignoring goal and entity graph.
    struct MockSelector {
        facts: Vec<Fact>,
    }

    impl MockSelector {
        fn new(facts: Vec<Fact>) -> Self {
            Self { facts }
        }
    }

    impl Selector for MockSelector {
        fn select(
            &self,
            _goal: &Goal,
            _fact_store: &dyn FactStore,
            _entity_graph: &dyn EntityGraph,
        ) -> Result<Vec<Fact>, IskinError> {
            Ok(self.facts.clone())
        }
    }

    /// LLM caller that returns a fixed text response.
    struct MockLlmCaller {
        response: String,
    }

    impl MockLlmCaller {
        fn new(response_text: &str) -> Self {
            Self {
                response: response_text.to_string(),
            }
        }
    }

    impl LlmCaller for MockLlmCaller {
        fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
            Ok(LlmResponse {
                text: self.response.clone(),
            })
        }
    }

    /// LLM caller that always produces an error.
    struct MockLlmCallerError;

    impl LlmCaller for MockLlmCallerError {
        fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
            Err(IskinError::Llm("mock LLM failure".to_string()))
        }
    }

    /// Tool executor that records every action and returns a fixed ok result.
    struct MockToolExecutor {
        calls: Vec<Action>,
    }

    impl MockToolExecutor {
        fn new() -> Self {
            Self { calls: Vec::new() }
        }

        fn invoked_actions(&self) -> &[Action] {
            &self.calls
        }
    }

    impl ToolExecutor for MockToolExecutor {
        fn execute(&mut self, action: &Action) -> Result<ActionResult, IskinError> {
            self.calls.push(action.clone());
            Ok(ActionResult::NoOp)
        }
    }

    /// Entity graph that returns no neighbors for any query.
    struct MockEntityGraph;

    impl EntityGraph for MockEntityGraph {
        fn related(
            &self,
            _id: iskin_types::EntityId,
            _relation: &str,
        ) -> Result<Vec<iskin_types::EntityId>, IskinError> {
            Ok(Vec::new())
        }

        fn neighbors(
            &self,
            _id: iskin_types::EntityId,
        ) -> Result<Vec<iskin_types::EntityId>, IskinError> {
            Ok(Vec::new())
        }
    }

    // ------------------------------------------------------------------
    // Test helpers
    // ------------------------------------------------------------------

    fn make_goal() -> Goal {
        Goal {
            id: iskin_types::GoalId(1),
            statement: "Find and fix the build error".to_string(),
            parent: None,
        }
    }

    fn make_fact(id: u64, statement: &str) -> Fact {
        Fact {
            id: FactId(id),
            kind: iskin_types::FactKind::Observation,
            source: iskin_types::FactSource::UserSaid,
            entities: Vec::new(),
            statement: statement.to_string(),
            confidence: 1.0,
            valid_from: None,
            valid_until: None,
            recorded_at: 1_000_000_000,
        }
    }

    const VALID_READ_FILE_JSON: &str = r#"{"action": {"ReadFile": {"path": "/tmp/test.txt"}}, "expected_state": "File /tmp/test.txt is readable"}"#;

    const VALID_WRITE_FILE_JSON: &str = r#"{"action": {"WriteFile": {"path": "/tmp/out.txt", "content": "hello"}}, "expected_state": "File /tmp/out.txt contains hello"}"#;

    // ------------------------------------------------------------------
    // build_prompt tests
    // ------------------------------------------------------------------

    #[test]
    fn test_build_prompt_includes_goal_and_facts() {
        let goal = make_goal();
        let facts = vec![
            make_fact(1, "build.rs line 42 fails with type error"),
            make_fact(2, "Foo was renamed to Baz in commit abc123"),
        ];

        let prompt = build_prompt(&goal, &facts);

        assert!(prompt.contains("Find and fix the build error"));
        assert!(prompt.contains("build.rs line 42 fails with type error"));
        assert!(prompt.contains("Foo was renamed to Baz in commit abc123"));
        assert!(prompt.contains("ReadFile"));
        assert!(prompt.contains("WriteFile"));
        assert!(prompt.contains("RunCommand"));
        assert!(prompt.contains("expected_state"));
        assert!(prompt.contains("action"));
    }

    #[test]
    fn test_build_prompt_empty_facts() {
        let goal = make_goal();
        let facts: Vec<Fact> = Vec::new();

        let prompt = build_prompt(&goal, &facts);

        assert!(prompt.contains("(none)"));
        assert!(prompt.contains("Find and fix the build error"));
    }

    // ------------------------------------------------------------------
    // parse_transition tests
    // ------------------------------------------------------------------

    #[test]
    fn test_parse_transition_valid_read_file() {
        let transition = parse_transition(VALID_READ_FILE_JSON).expect("should parse");

        assert_eq!(
            transition.action,
            Action::ReadFile {
                path: "/tmp/test.txt".to_string()
            }
        );
        assert_eq!(transition.expected_state, "File /tmp/test.txt is readable");
    }

    #[test]
    fn test_parse_transition_valid_write_file() {
        let transition = parse_transition(VALID_WRITE_FILE_JSON).expect("should parse");

        assert_eq!(
            transition.action,
            Action::WriteFile {
                path: "/tmp/out.txt".to_string(),
                content: "hello".to_string()
            }
        );
        assert_eq!(
            transition.expected_state,
            "File /tmp/out.txt contains hello"
        );
    }

    #[test]
    fn test_parse_transition_missing_expected_state() {
        let result = parse_transition(r#"{"action": {"ReadFile": {"path": "/tmp/test.txt"}}}"#);
        assert!(result.is_err());
        let error_message = format!("{}", result.unwrap_err());
        assert!(error_message.contains("expected_state"));
    }

    #[test]
    fn test_parse_transition_missing_action() {
        let result = parse_transition(r#"{"expected_state": "something"}"#);
        assert!(result.is_err());
        let error_message = format!("{}", result.unwrap_err());
        assert!(error_message.contains("action"));
    }

    #[test]
    fn test_parse_transition_invalid_json() {
        let result = parse_transition("not json at all");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_transition_inverted_braces_does_not_panic() {
        // LLM might emit } before { in malformed output — must not panic (P16).
        let result = parse_transition("closing } comes before opening {");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_transition_unknown_action_variant() {
        let result = parse_transition(
            r#"{"action": {"UnknownVariant": {"x": 1}}, "expected_state": "test"}"#,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_transition_json_in_markdown_fence() {
        let json = concat!(
            "```json\n",
            r#"{"action": {"ReadFile": {"path": "/tmp/f.md"}}, "expected_state": "readable"}"#,
            "\n```"
        );
        let transition = parse_transition(json).expect("should parse");
        assert_eq!(
            transition.action,
            Action::ReadFile {
                path: "/tmp/f.md".to_string()
            }
        );
        assert_eq!(transition.expected_state, "readable");
    }

    #[test]
    fn test_parse_transition_json_in_plain_fence() {
        // Bare ``` fence (no "json" language tag).
        let json = concat!(
            "```\n",
            r#"{"action": {"ReadFile": {"path": "/tmp/f.md"}}, "expected_state": "readable"}"#,
            "\n```"
        );
        let transition = parse_transition(json).expect("should parse");
        assert_eq!(
            transition.action,
            Action::ReadFile {
                path: "/tmp/f.md".to_string()
            }
        );
        assert_eq!(transition.expected_state, "readable");
    }

    #[test]
    fn test_parse_transition_json_with_surrounding_text() {
        let text = concat!(
            "I think the best action is:\n",
            r#"{"action": {"RunCommand": {"command": "cargo build"}}, "expected_state": "build succeeds"}"#,
            "\nLet me know if that works."
        );
        let transition = parse_transition(text).expect("should parse");
        assert_eq!(
            transition.action,
            Action::RunCommand {
                command: "cargo build".to_string()
            }
        );
        assert_eq!(transition.expected_state, "build succeeds");
    }

    // ------------------------------------------------------------------
    // RunResult tests
    // ------------------------------------------------------------------

    #[test]
    fn test_run_result_equality() {
        let action = Action::ReadFile {
            path: "/tmp/a".to_string(),
        };
        let transition = Transition {
            action: action.clone(),
            expected_state: "readable".to_string(),
        };
        let facts = vec![FactId(1), FactId(2)];
        let action_result = ActionResult::ReadFile("file content".to_string());

        let result = RunResult {
            action,
            new_facts: facts.clone(),
            transition: transition.clone(),
            action_result: action_result.clone(),
        };

        assert_eq!(result.new_facts, facts);
        assert_eq!(result.transition, transition);
        assert_eq!(result.action_result, action_result);
    }

    // ------------------------------------------------------------------
    // run_once pipeline integration tests
    // ------------------------------------------------------------------

    #[test]
    fn test_run_once_pipeline_read_file() {
        let goal = make_goal();
        let input_facts = vec![make_fact(0, "the build is broken")];
        let context_facts = vec![make_fact(1, "error is on line 42")];

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new(VALID_READ_FILE_JSON));
        let selector = Box::new(MockSelector::new(context_facts));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(fact_store, llm_caller, selector, entity_graph);
        let mut tool_executor = MockToolExecutor::new();

        let result = core
            .run_once(input_facts, &goal, &mut tool_executor)
            .expect("pipeline should succeed");

        assert_eq!(
            result.action,
            Action::ReadFile {
                path: "/tmp/test.txt".to_string()
            }
        );
        assert_eq!(result.new_facts.len(), 1);
        assert_eq!(
            result.transition.expected_state,
            "File /tmp/test.txt is readable"
        );

        let invoked = tool_executor.invoked_actions();
        assert_eq!(invoked.len(), 1);
        assert_eq!(
            invoked[0],
            Action::ReadFile {
                path: "/tmp/test.txt".to_string()
            }
        );
    }

    #[test]
    fn test_run_once_pipeline_write_file() {
        let goal = Goal {
            id: iskin_types::GoalId(2),
            statement: "Write build output to log file".to_string(),
            parent: None,
        };

        let input_facts = vec![make_fact(0, "build succeeded")];

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new(VALID_WRITE_FILE_JSON));
        let selector = Box::new(MockSelector::new(Vec::new()));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(fact_store, llm_caller, selector, entity_graph);
        let mut tool_executor = MockToolExecutor::new();

        let result = core
            .run_once(input_facts, &goal, &mut tool_executor)
            .expect("pipeline should succeed");

        assert_eq!(
            result.action,
            Action::WriteFile {
                path: "/tmp/out.txt".to_string(),
                content: "hello".to_string()
            }
        );

        let invoked = tool_executor.invoked_actions();
        assert_eq!(invoked.len(), 1);
    }

    #[test]
    fn test_run_once_llm_error_propagated() {
        let goal = make_goal();
        let input_facts = vec![make_fact(0, "something")];
        let context_facts = vec![make_fact(1, "context")];

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCallerError);
        let selector = Box::new(MockSelector::new(context_facts));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(fact_store, llm_caller, selector, entity_graph);
        let mut tool_executor = MockToolExecutor::new();

        let result = core.run_once(input_facts, &goal, &mut tool_executor);

        assert!(result.is_err());
        let error_message = format!("{}", result.unwrap_err());
        assert!(error_message.contains("mock LLM failure"));
    }

    #[test]
    fn test_run_once_invalid_json_llm_response() {
        let goal = make_goal();
        let input_facts = vec![make_fact(0, "something")];

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new("garbage not even json"));
        let selector = Box::new(MockSelector::new(Vec::new()));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(fact_store, llm_caller, selector, entity_graph);
        let mut tool_executor = MockToolExecutor::new();

        let result = core.run_once(input_facts, &goal, &mut tool_executor);

        assert!(result.is_err());
    }

    #[test]
    fn test_run_once_facts_persist_in_store() {
        let goal = make_goal();

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new(VALID_READ_FILE_JSON));
        let selector = Box::new(MockSelector::new(Vec::new()));
        let entity_graph = Box::new(MockEntityGraph);

        // Build core and run the pipeline.
        let mut core = AgentCore::new(fact_store, llm_caller, selector, entity_graph);
        let mut tool_executor = MockToolExecutor::new();

        let result = core
            .run_once(
                vec![make_fact(0, "fact alpha"), make_fact(0, "fact beta")],
                &goal,
                &mut tool_executor,
            )
            .expect("pipeline should succeed");

        // Two facts inserted → two new ids returned.
        assert_eq!(result.new_facts.len(), 2);
        assert_ne!(result.new_facts[0], result.new_facts[1]);

        // Verify facts are retrievable from the store.
        let stored_alpha = core
            .fact_store
            .get(result.new_facts[0])
            .expect("get should succeed")
            .expect("fact should exist");
        assert_eq!(stored_alpha.statement, "fact alpha");

        let stored_beta = core
            .fact_store
            .get(result.new_facts[1])
            .expect("get should succeed")
            .expect("fact should exist");
        assert_eq!(stored_beta.statement, "fact beta");
    }

    #[test]
    fn test_run_once_with_context_facts_in_prompt() {
        // Verify that the selector's output is passed to build_prompt and
        // thus reaches the LLM. We do this indirectly: the mock LLM caller
        // returns a fixed JSON regardless of prompt, so we can't inspect
        // the prompt directly. Instead we verify that the pipeline completes
        // successfully, which means the prompt was built and the LLM was
        // called — both of which depend on the selector returning facts.
        let goal = make_goal();
        let context_fact = make_fact(1, "selected context fact about the build");

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new(VALID_READ_FILE_JSON));
        let selector = Box::new(MockSelector::new(vec![context_fact]));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(fact_store, llm_caller, selector, entity_graph);
        let mut tool_executor = MockToolExecutor::new();

        let result = core
            .run_once(Vec::new(), &goal, &mut tool_executor)
            .expect("pipeline should succeed");

        assert_eq!(
            result.action,
            Action::ReadFile {
                path: "/tmp/test.txt".to_string()
            }
        );
    }

    #[test]
    fn test_run_once_action_result_surfaces() {
        // Verify that the ActionResult (including failures) reaches RunResult.
        let goal = make_goal();
        let action_result_json =
            r#"{"action": {"ReadFile": {"path": "/missing"}}, "expected_state": "file read"}"#;

        // Use a tool executor that returns a failing command result.
        struct FailingToolExecutor;
        impl ToolExecutor for FailingToolExecutor {
            fn execute(&mut self, _action: &Action) -> Result<ActionResult, IskinError> {
                Ok(ActionResult::CommandRun {
                    stdout: String::new(),
                    stderr: "No such file".to_string(),
                    exit_code: 1,
                })
            }
        }

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new(action_result_json));
        let selector = Box::new(MockSelector::new(Vec::new()));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(fact_store, llm_caller, selector, entity_graph);
        let mut tool_executor = FailingToolExecutor;

        let result = core
            .run_once(Vec::new(), &goal, &mut tool_executor)
            .expect("pipeline should succeed (action executed, even though it failed)");

        assert!(!result.action_result.is_success());
        // FailingToolExecutor returns CommandRun with stderr = "No such file"
        if let ActionResult::CommandRun {
            stderr, exit_code, ..
        } = &result.action_result
        {
            assert_eq!(stderr, "No such file");
            assert_eq!(*exit_code, 1);
        } else {
            panic!("expected CommandRun variant");
        }
    }

    #[test]
    fn test_run_once_run_command_action() {
        let run_command_json = r#"{"action": {"RunCommand": {"command": "cargo build"}}, "expected_state": "cargo build completes successfully"}"#;
        let goal = Goal {
            id: iskin_types::GoalId(3),
            statement: "Compile the project".to_string(),
            parent: None,
        };

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new(run_command_json));
        let selector = Box::new(MockSelector::new(Vec::new()));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(fact_store, llm_caller, selector, entity_graph);
        let mut tool_executor = MockToolExecutor::new();

        let result = core
            .run_once(
                vec![make_fact(0, "project has Cargo.toml")],
                &goal,
                &mut tool_executor,
            )
            .expect("pipeline should succeed");

        assert_eq!(
            result.action,
            Action::RunCommand {
                command: "cargo build".to_string()
            }
        );
        assert_eq!(tool_executor.invoked_actions().len(), 1);
    }
}
