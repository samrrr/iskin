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
pub const CORE_ACTION_SELECTION: &str = r#"You are a strictly structured AI agent. You MUST respond with ONLY a single JSON object — no explanations, no markdown, no conversation. Your current goal:

{goal}

Relevant context facts:
{context}

Available actions:
{actions}

Respond with exactly one JSON object with these fields:
- "action": a variant of Action (ReadFile, WriteFile, ListDirectory, RunCommand, TaskSolved, InsufficientData, or TaskFailed) with its parameters.
- "expected_state": a description of what the world should look like after the action succeeds.

Example response for a file read:
{"action": {"ReadFile": {"path": "/etc/hosts"}}, "expected_state": "File /etc/hosts should be readable"}

Terminating the task — you MUST use one of these three actions when done:
- TaskSolved: {"action": {"TaskSolved": {"summary": "what was accomplished"}}, "expected_state": "task completed"}
- InsufficientData: {"action": {"InsufficientData": {"question": "what do you need to know?"}}, "expected_state": "clarification needed"}
- TaskFailed: {"action": {"TaskFailed": {"reason": "why it cannot be done"}}, "expected_state": "task cannot be completed"}

Rules for termination:
1. TaskSolved — you completed the goal. Summarise concisely.
2. InsufficientData — you need information you cannot get yourself (missing files,
   unknown paths, ambiguous instructions, need user decision). Formulate ONE clear question.
3. TaskFailed — you tried and hit an unrecoverable problem (tool error, permission denied,
   not possible). Describe the blocker honestly.

You may also continue working by choosing ReadFile, WriteFile, etc.

CRITICAL: Your ENTIRE response must be valid JSON. Do NOT include any text outside the JSON object. Do NOT wrap the JSON in markdown fences. Do NOT explain your reasoning. Just the JSON object."#;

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
TaskSolved { summary: String } — task completed successfully, report what was done.
InsufficientData { question: String } — need more information, ask a question.
TaskFailed { reason: String } — unrecoverable problem, explain the failure.";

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

// ===== CONVERSATION: Two-stage decomposer (M3) =====

/// System prompt for the Stage 1 assessment LLM call.
///
/// The LLM rates the latest user message on five axes — clarity,
/// completeness, correctness, consistency, and actionability — then
/// returns a JSON [`AssessmentResult`](iskin_types::AssessmentResult).
pub const DECOMPOSER_ASSESSMENT: &str = r#"You are an intent analysis agent. Given a conversation history and the latest user message, assess the message on 5 axes: clarity, completeness, correctness, consistency, and actionability.

For each axis, rate the current message as "none", "low", "medium", or "high":

| Axis | What it measures |
|------|-----------------|
| clarity | How unambiguously the intent is expressed. "high" = perfectly clear. |
| completeness | Whether all necessary details are present (files, paths, constraints). "high" = complete. |
| correctness | Whether there are factual errors in the message. "high" = no errors at all. |
| consistency | Whether this message conflicts with previous messages in the history. "high" = fully consistent. |
| actionability | Whether a concrete plan can be built from this request. "high" = fully actionable. |

Rating guide:
- "none" — the axis does not apply or no issues are detected.
- "low" — significant problems on this axis.
- "medium" — minor issues on this axis.
- "high" — fully satisfactory on this axis.

Provide an optional comment for each axis explaining your rating. Output ONLY valid JSON — no markdown fences, no commentary, no text outside the object:

{
  "assessment": {
    "clarity":       { "level": "low",   "comment": "missing file name" },
    "completeness":  { "level": "medium", "comment": "goal is clear but file path unspecified" },
    "correctness":   { "level": "none",  "comment": null },
    "consistency":   { "level": "none",  "comment": null },
    "actionability": { "level": "low",   "comment": "cannot build steps without knowing which crate" }
  },
  "overall": "unclear",
  "restated_goal": "Fix the build error in the project"
}

Set "overall" to "clear" when the message is actionable without clarification, or "unclear" when it is not."#;

/// Render the Stage 1 assessment user prompt from conversation history and
/// the current user message.
///
/// `history` is newline-joined conversation; `current_message` is the
/// latest message, marked clearly so the LLM knows what to assess.
pub fn render_assessment_prompt(history: &str, current_message: &str) -> String {
    format!(
        "Conversation history:\n{history}\n\n\
         CURRENT MESSAGE: {current_message}\n\n\
         Assess this message. Output ONLY valid JSON."
    )
}

/// System prompt for the Stage 2 clarification LLM call.
///
/// When Stage 1 found the message unclear, this prompt asks the LLM to
/// produce exactly one specific follow-up question.
pub const DECOMPOSER_CLARIFY: &str = "You are clarifying a user's intent. \
    The user said something ambiguous. Ask ONE specific question to \
    resolve the ambiguity. Do NOT apologize or explain. Do NOT provide \
    any other text. Just the question.";

/// Render the Stage 2 clarification user prompt.
///
/// `original_message` is what the user said; `unclear_summary` is a
/// summary of the axes that scored poorly.
pub fn render_clarify_prompt(original_message: &str, unclear_summary: &str) -> String {
    format!(
        "User said: {original_message}\n\n\
         What is unclear: {unclear_summary}\n\n\
         Ask ONE question:"
    )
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

    // Templates without placeholders that must still be non-empty.
    const STATIC_TEMPLATES: &[(&str, &str)] = &[
        ("DECOMPOSER_ASSESSMENT", DECOMPOSER_ASSESSMENT),
        ("DECOMPOSER_CLARIFY", DECOMPOSER_CLARIFY),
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
        assert!(prompt.contains("TaskSolved"));
        assert!(prompt.contains("InsufficientData"));
        assert!(prompt.contains("TaskFailed"));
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
        assert!(ACTIONS_DESCRIPTION.contains("TaskSolved"));
        assert!(ACTIONS_DESCRIPTION.contains("InsufficientData"));
        assert!(ACTIONS_DESCRIPTION.contains("TaskFailed"));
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

    #[test]
    fn test_decomposer_assessment_is_not_empty() {
        assert!(!DECOMPOSER_ASSESSMENT.is_empty());
        assert!(DECOMPOSER_ASSESSMENT.contains("clarity"));
        assert!(DECOMPOSER_ASSESSMENT.contains("actionability"));
        assert!(DECOMPOSER_ASSESSMENT.contains("JSON"));
    }

    #[test]
    fn test_render_assessment_prompt() {
        let prompt = render_assessment_prompt("history line 1\nhistory line 2", "fix the bug");
        assert!(prompt.contains("Conversation history:"));
        assert!(prompt.contains("history line 1"));
        assert!(prompt.contains("history line 2"));
        assert!(prompt.contains("CURRENT MESSAGE: fix the bug"));
        assert!(prompt.contains("Output ONLY valid JSON"));
    }

    #[test]
    fn test_decomposer_clarify_is_not_empty() {
        assert!(!DECOMPOSER_CLARIFY.is_empty());
        assert!(DECOMPOSER_CLARIFY.contains("ONE specific question"));
    }

    #[test]
    fn test_render_clarify_prompt() {
        let prompt = render_clarify_prompt("fix it", "clarity: missing what to fix");
        assert!(prompt.contains("User said: fix it"));
        assert!(prompt.contains("What is unclear: clarity: missing what to fix"));
        assert!(prompt.contains("Ask ONE question:"));
    }

    #[test]
    fn test_static_templates_are_not_empty() {
        for (name, template) in STATIC_TEMPLATES {
            assert!(
                !template.is_empty(),
                "static template {name} must not be empty"
            );
            assert!(
                !template.trim().is_empty(),
                "static template {name} must contain non-whitespace content"
            );
        }
    }
}
