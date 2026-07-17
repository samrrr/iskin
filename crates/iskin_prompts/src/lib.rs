//! iskin_prompts — centralised LLM prompt templates.
//!
//! Every prompt sent to an LLM lives here as a template constant with
//! `{key}` placeholders and a matching render function. This crate is pure
//! text: it knows nothing about facts, goals, actions as types, or LLM
//! transports (W4). Callers format their typed data into strings and pass
//! them in.
//!
//! Substitution uses `String::replace` instead of `format!` so the same
//! `{key}` templates can later be loaded from disk (`prompts_dir` in the
//! config, decision D5) without changing any rendering code.

// ===== INGRESS: Fact extraction =====

/// Template for extracting structured facts from a raw input message.
///
/// Placeholder: `{message}` — the raw input message.
pub const INGRESS_FACT_EXTRACTION: &str = r#"You are a fact extraction engine. Extract every discrete fact from the input message below.

Respond with ONLY a JSON array — no markdown fences, no commentary, no text outside the array. Each element must be an object with exactly these fields:

{
  "statement": "the fact in natural language, third person, self-contained",
  "kind": "World",
  "source": "UserSaid",
  "confidence": 1.0
}

Field rules:
- "statement": one fact per statement, understandable without the original message.
- "kind" must be exactly one of:
  - "World" — stable fact about the world ("Nikita lives in Saint Petersburg")
  - "Experience" — a specific episode or outcome ("the last build failed on a missing import")
  - "ProceduralRule" — a how-to rule ("verify a path exists before reading it")
  - "Belief" — an opinion or judgement that may change with evidence
  - "Observation" — a raw observation not yet consolidated into knowledge
  - "Instruction" — a direct instruction from the user
- "source" must be exactly one of:
  - "UserSaid" — the user stated it directly
  - "LlmInferred" — you inferred it rather than read it
  - "ToolReturned" — it came from a tool result
  - "EnvObserved" — it was observed from the environment
- "confidence": a number between 0.0 and 1.0. Use 1.0 for direct statements, lower values for inferences.

If the message contains no extractable facts, respond with [].

Input message:
{message}"#;

/// Render the fact extraction prompt for one input message.
pub fn render_ingress_prompt(message: &str) -> String {
    INGRESS_FACT_EXTRACTION.replace("{message}", message)
}

// ===== CORE: Action selection / transition =====

/// Template for the typed state transition: given a goal, context facts and
/// available actions, the LLM picks the next action and predicts the
/// resulting world state.
///
/// Placeholders: `{goal}`, `{context}`, `{actions}`.
pub const CORE_ACTION_SELECTION: &str = r#"You are an AI agent. Your current goal:

{goal}

Relevant context facts:
{context}

Available actions:
{actions}

Respond with exactly one JSON object with these fields:
- "action": a variant of Action (ReadFile, WriteFile, ListDirectory, RunCommand, or NoOp) with its parameters.
- "expected_state": a description of what the world should look like after the action succeeds.

Example response:
{"action": {"ReadFile": {"path": "/etc/hosts"}}, "expected_state": "File /etc/hosts should be readable"}

NoOp takes no parameters and must be a bare JSON string, not an object.
When the goal is complete, respond exactly in this form:
{"action": "NoOp", "expected_state": "task completed successfully: <short summary>"}"#;

/// Render the action selection prompt.
///
/// `context` is the pre-formatted fact list (one `- statement` per line, or
/// `(none)`), `actions` is usually [`ACTIONS_DESCRIPTION`]. Formatting typed
/// data into these strings is the caller's job — this crate is pure text.
pub fn render_core_prompt(goal: &str, context: &str, actions: &str) -> String {
    CORE_ACTION_SELECTION
        .replace("{goal}", goal)
        .replace("{context}", context)
        .replace("{actions}", actions)
}

// ===== CORE: Available actions description =====

/// Description of every `Action` variant for the LLM prompt.
pub const ACTIONS_DESCRIPTION: &str = "\
ReadFile { path: String } — read a file at the given path.
WriteFile { path: String, content: String } — write content to a file.
ListDirectory { path: String } — list files and directories at the given path.
RunCommand { command: String } — execute a shell command.
NoOp — do nothing, succeed silently.";

// ===== MAIN: Plan generation =====

/// Template for turning a user intent into an ordered plan of steps.
///
/// Placeholder: `{intent}` — the user's intent, as forwarded by the
/// Conversation stream. The LLM must answer with one JSON object:
/// `{ "goal": "...", "steps": [{ "id": "s1", "description": "..." }] }`.
/// M2.4b: a flat ordered list — no DAG edges yet (M2.9).
pub const PLANNER_PLAN_GENERATION: &str = r#"You are the planning agent of a coding agent. Given a user's intent, produce an ordered list of steps as JSON.

Respond with ONLY one JSON object — no markdown fences, no commentary, no text outside the object:

{ "goal": "<rephrased goal>", "steps": [{ "id": "s1", "description": "..." }] }

Rules:
- Steps must be in execution order.
- Each step is atomic (single file creation, single command run, etc.).
- Step ids are short and unique: "s1", "s2", "s3", ...
- 3-7 steps typical; never exceed 10.
- Be specific: name files, commands, crates.

User intent: {intent}

Produce a plan as JSON with an ordered list of steps."#;

/// Render the plan generation prompt for one user intent.
pub fn render_planner_prompt(intent: &str) -> String {
    PLANNER_PLAN_GENERATION.replace("{intent}", intent)
}

// ===== CONVERSATION: Intent decomposition (M2.6) =====

/// Template for decomposing a raw user request into a concrete intent, or
/// asking one clarifying question when the request is too vague.
///
/// Placeholder: `{message}` — the conversation so far (most recent message
/// last). Multi-turn clarification passes the accumulated history here.
///
/// The LLM must answer with one JSON object, either:
/// `{"status": "ready", "intent": "...", "constraints": [...]}` or
/// `{"status": "clarify", "question": "..."}`.
pub const INTENT_DECOMPOSITION: &str = r#"You are the intent decomposition front-end of a coding agent. The user sends a request in natural language. Your job is to turn it into a single, concrete, self-contained intent for the planning agent — or, if the request is too vague to act on, ask ONE clarifying question.

Respond with ONLY one JSON object — no markdown fences, no commentary, no text outside the object.

If the request is clear enough to act on:
{"status": "ready", "intent": "<a cleaned-up, concrete, self-contained restatement of what to do>", "constraints": ["<explicit requirement>"]}

If the request is too vague, ambiguous, or missing essential information:
{"status": "clarify", "question": "<one specific question that would let you proceed>"}

Rules:
- Prefer "ready" whenever the request is actionable; only "clarify" when you genuinely cannot tell what to build or change.
- The "intent" must be concrete and standalone: name the artifact, the action, and any specifics the user gave.
- "constraints" is optional — list explicit requirements the user stated (language, files, style, deadlines). Do NOT invent requirements the user did not state. Omit or use [] when none.
- Ask at most one question, and make it specific.
- The conversation so far (most recent message last) is below. Agents clarifications are prefixed with "Agent:".

Conversation:
{message}"#;

/// Render the intent decomposition prompt for the conversation so far.
pub fn render_intent_decomposition_prompt(conversation: &str) -> String {
    INTENT_DECOMPOSITION.replace("{message}", conversation)
}

// ===== RECORDER: Decision prompt (for future LLM-based classification) =====

/// Template for deciding what an action + result taught the agent.
///
/// Placeholders: `{action_description}`, `{result_description}`.
pub const RECORDER_CLASSIFICATION: &str = r#"You are a memory recorder. Given an action and its result, decide what is worth remembering.

Action: {action_description}
Result: {result_description}

For each learnable observation, output a JSON object with:
- statement: what was learned
- kind: Experience, ProceduralRule, or Observation
- confidence: 0.0-1.0
- worth_remembering: true/false

If nothing is worth remembering, output an empty JSON array []."#;

/// Render the recorder classification prompt.
///
/// Stub: will be used when iskin_recorder switches to LLM-based
/// classification.
pub fn render_recorder_prompt(action_desc: &str, result_desc: &str) -> String {
    RECORDER_CLASSIFICATION
        .replace("{action_description}", action_desc)
        .replace("{result_description}", result_desc)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every placeholder key used by any template in this crate.
    const ALL_PLACEHOLDER_KEYS: &[&str] = &[
        "{message}",
        "{goal}",
        "{context}",
        "{actions}",
        "{intent}",
        "{action_description}",
        "{result_description}",
    ];

    #[test]
    fn test_render_ingress_prompt() {
        let prompt = render_ingress_prompt("I live in Saint Petersburg");

        assert!(prompt.contains("I live in Saint Petersburg"));
        assert!(prompt.contains("JSON array"));
        assert!(prompt.contains("\"World\""));
        assert!(prompt.contains("\"UserSaid\""));
    }

    #[test]
    fn test_render_core_prompt() {
        let prompt = render_core_prompt(
            "Fix the build error",
            "- build.rs line 42 fails",
            ACTIONS_DESCRIPTION,
        );

        assert!(prompt.contains("Fix the build error"));
        assert!(prompt.contains("- build.rs line 42 fails"));
        assert!(prompt.contains("ReadFile { path: String }"));
        assert!(prompt.contains("expected_state"));
        assert!(prompt.contains(r#"{"action": "NoOp""#));
        assert!(prompt.contains("bare JSON string"));
    }

    #[test]
    fn test_render_planner_prompt() {
        let prompt = render_planner_prompt("create a hello world crate");

        assert!(prompt.contains("User intent: create a hello world crate"));
        assert!(prompt.contains("\"goal\""));
        assert!(prompt.contains("\"steps\""));
        assert!(prompt.contains("never exceed 10"));
        assert!(prompt.contains("execution order"));
    }

    #[test]
    fn test_render_intent_decomposition_prompt() {
        let prompt = render_intent_decomposition_prompt("fix it");

        assert!(prompt.contains("Conversation:\nfix it"));
        assert!(prompt.contains("\"status\": \"ready\""));
        assert!(prompt.contains("\"status\": \"clarify\""));
        assert!(prompt.contains("intent decomposition front-end"));
    }

    #[test]
    fn test_render_recorder_prompt() {
        let prompt = render_recorder_prompt("ReadFile /etc/hosts", "file contained 3 host entries");

        assert!(prompt.contains("Action: ReadFile /etc/hosts"));
        assert!(prompt.contains("Result: file contained 3 host entries"));
        assert!(prompt.contains("worth_remembering"));
    }

    #[test]
    fn test_actions_description_is_not_empty() {
        assert!(!ACTIONS_DESCRIPTION.is_empty());
        assert!(ACTIONS_DESCRIPTION.contains("ReadFile"));
        assert!(ACTIONS_DESCRIPTION.contains("WriteFile"));
        assert!(ACTIONS_DESCRIPTION.contains("ListDirectory"));
        assert!(ACTIONS_DESCRIPTION.contains("RunCommand"));
        assert!(ACTIONS_DESCRIPTION.contains("NoOp"));
    }

    #[test]
    fn test_all_placeholders_replaced() {
        let rendered_prompts = [
            render_ingress_prompt("some message"),
            render_core_prompt("some goal", "some context", "some actions"),
            render_planner_prompt("some intent"),
            render_intent_decomposition_prompt("some conversation"),
            render_recorder_prompt("some action", "some result"),
        ];

        for prompt in &rendered_prompts {
            for placeholder_key in ALL_PLACEHOLDER_KEYS {
                assert!(
                    !prompt.contains(placeholder_key),
                    "stray placeholder {placeholder_key} left in rendered prompt:\n{prompt}"
                );
            }
        }
    }
}
