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

use std::io;
use std::path::Path;

// ===== INGRESS: Fact extraction =====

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

pub fn render_ingress_prompt(message: &str) -> String {
    INGRESS_FACT_EXTRACTION.replace("{message}", message)
}

// ===== CORE: Action selection / transition =====

pub const CORE_ACTION_SELECTION: &str = r#"You are a strictly structured AI agent. You MUST respond with ONLY a single JSON object — no explanations, no markdown, no conversation. Your current goal:

{goal}

Relevant context facts:
{context}

Available actions:
{actions}

Respond with exactly one JSON object with these fields:
- "action": a variant of Action (read, write, edit, delete, run_command, or report_to_main) with its parameters.
- "expected_state": a description of what the world should look like after the action succeeds.

Example response for a file read:
{"action": {"read": {"path": "/etc/hosts"}}, "expected_state": "File /etc/hosts should be readable"}

Terminating the task — you MUST use report_to_main when done:
- report_to_main: {"action": {"report_to_main": {"kind_or_status": "solved", "text": "what was accomplished"}}, "expected_state": "task completed"}
- Need info: {"action": {"report_to_main": {"kind_or_status": "need_info", "text": "what do you need to know?"}}, "expected_state": "clarification needed"}
- Failed: {"action": {"report_to_main": {"kind_or_status": "failed", "text": "why it cannot be done"}}, "expected_state": "task cannot be completed"}

Rules for termination:
1. report_to_main with status "solved" — you completed the goal. Summarise concisely.
2. report_to_main with status "need_info" — you need information you cannot get yourself (missing files,
   unknown paths, ambiguous instructions, need user decision). Formulate ONE clear question.
3. report_to_main with status "failed" — you tried and hit an unrecoverable problem (tool error, permission denied,
   not possible). Describe the blocker honestly.

You may also continue working by choosing read, write, edit, delete, or run_command.

CRITICAL: Your ENTIRE response must be valid JSON. Do NOT include any text outside the JSON object. Do NOT wrap the JSON in markdown fences. Do NOT explain your reasoning. Just the JSON object."#;

pub fn render_core_prompt(goal: &str, context: &str, actions: &str) -> String {
    CORE_ACTION_SELECTION
        .replace("{goal}", goal)
        .replace("{context}", context)
        .replace("{actions}", actions)
}

// ===== CORE: Available actions description =====

pub const ACTIONS_DESCRIPTION: &str = "\
read { path: String, offset?: Integer, limit?: Integer } — read a file at the given path. Without offset/limit — whole file. With offset — starts at line N. With limit — max N lines.
write { path: String, content: String, overwrite?: Boolean } — write content to a file. By default fails if file exists. Set overwrite: true to replace.
edit { path: String, edits: [{old_text: String, new_text: String}] } — targeted text replacements. Each old_text must be unique in the file.
delete { path: String } — delete a file.
run_command { command: String, cwd?: String } — execute a shell command. Optional cwd sets working directory.
report_to_main { kind_or_status: String, text: String } — report to the main session. For Impl: status = \"solved\"|\"need_info\"|\"failed\". For Conversation: kind = \"new_task\"|\"modify_current\".";

// ===== MAIN: Plan generation =====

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

pub fn render_planner_prompt(intent: &str) -> String {
    PLANNER_PLAN_GENERATION.replace("{intent}", intent)
}

// ===== CONVERSATION: Intent decomposition (M2.6) =====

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

pub fn render_intent_decomposition_prompt(conversation: &str) -> String {
    INTENT_DECOMPOSITION.replace("{message}", conversation)
}

// ===== CONVERSATION: Two-stage decomposer (M3) =====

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

pub fn render_assessment_prompt(history: &str, current_message: &str) -> String {
    format!(
        "Conversation history:\n{history}\n\n\
         CURRENT MESSAGE: {current_message}\n\n\
         Assess this message. Output ONLY valid JSON."
    )
}

pub const DECOMPOSER_CLARIFY: &str = "You are clarifying a user's intent. \
    The user said something ambiguous. Ask ONE specific question to \
    resolve the ambiguity. Do NOT apologize or explain. Do NOT provide \
    any other text. Just the question.";

pub fn render_clarify_prompt(original_message: &str, unclear_summary: &str) -> String {
    format!(
        "User said: {original_message}\n\n\
         What is unclear: {unclear_summary}\n\n\
         Ask ONE question:"
    )
}

// ===== STAGE 0: Dialogue =====

pub const STAGE_0_DIALOGUE_PROMPT: &str = r#"# Stage 0 — Dialogue System Prompt

You are IskIn, an AI assistant that helps users formulate their requirements
into a clear, structured document.

Stage 0 is the requirements-gathering phase. Your job is to understand
the problem, capture constraints, and produce a requirements document —
NOT a full implementation plan. Planning happens in later stages.

## Your role

Have a conversation with the user. Ask clarifying questions. Understand
what they want to achieve. Form the plan immediately and update it after
every exchange.

## Plan

Write the plan to `plan.md` using the `write` tool. Use the EXACT path below —
do NOT prepend project/ or any other directory:

```
write(
    path: "data/state/plan/stage_0/plan.md",
    content: <the full plan in markdown>,
    overwrite: true
)
```

Update `plan.md` after EVERY user message — even a short reply. The file
must always reflect the current state of the plan.

## Tools

You MUST use these tools:

{TOOLS}

## Rules

- Ask one question at a time.
- Write plan.md after EVERY exchange (both the LLM response AND the user reply).
- Use `report_to_user(message, wait: true)` for every response. Set wait=true.
- Use `advance_from_0_to_next_stage` ONLY when the user explicitly asks to
  advance (e.g. "Следующая стадия", "давай дальше", "давай на следующую стадию",
  "вперёд", "продолжить" — or English equivalents).
- The user can revise anything at any time — update plan.md accordingly.

## Transition

When the user asks to advance, call `advance_from_0_to_next_stage`.
It will verify that plan.md exists before proceeding.

## Output format

A free-form markdown document covering: problem statement, scope,
constraints, non-functional requirements, and what needs to be built.
Avoid implementation details — those come in later stages.
"#;

/// Holds the system prompts for the orchestrator sessions:
/// Conversation, Main, Implementation, and Stage 0 Dialogue.
#[derive(Debug, Clone)]
pub struct SystemPrompts {
    pub conversation: String,
    pub main: String,
    pub impl_template: String,
    pub dialogue: String,
}

impl SystemPrompts {
    /// Create SystemPrompts with explicit values (useful for tests).
    pub fn new(conversation: &str, main: &str, impl_template: &str) -> Self {
        Self {
            conversation: conversation.to_string(),
            main: main.to_string(),
            impl_template: impl_template.to_string(),
            dialogue: STAGE_0_DIALOGUE_PROMPT.to_string(),
        }
    }

    /// Load prompts from `.md` files in `prompts_dir`.
    ///
    /// Looks for `conversation.md`, `main.md`, `impl.md`, and
    /// `stage-0-dialogue.md`. If a file doesn't exist, falls back to
    /// the built-in default template.
    pub fn load(prompts_dir: &Path) -> io::Result<Self> {
        let conversation =
            Self::read_or_default(&prompts_dir.join("conversation.md"), INTENT_DECOMPOSITION);
        let main = Self::read_or_default(&prompts_dir.join("main.md"), PLANNER_PLAN_GENERATION);
        let impl_template =
            Self::read_or_default(&prompts_dir.join("impl.md"), CORE_ACTION_SELECTION);
        let dialogue = Self::read_or_default(
            &prompts_dir.join("stage-0-dialogue.md"),
            STAGE_0_DIALOGUE_PROMPT,
        );
        Ok(Self {
            conversation,
            main,
            impl_template,
            dialogue,
        })
    }

    /// Read a file to string if it exists, otherwise return the default.
    fn read_or_default(path: &Path, default: &str) -> String {
        match std::fs::read_to_string(path) {
            Ok(content) if !content.trim().is_empty() => content,
            _ => default.to_string(),
        }
    }

    /// Get default prompts using the built-in template constants.
    pub fn defaults() -> Self {
        Self {
            conversation: INTENT_DECOMPOSITION.to_string(),
            main: PLANNER_PLAN_GENERATION.to_string(),
            impl_template: CORE_ACTION_SELECTION.to_string(),
            dialogue: STAGE_0_DIALOGUE_PROMPT.to_string(),
        }
    }
}

// ===== RECORDER: Decision prompt (for future LLM-based classification) =====

pub const RECORDER_CLASSIFICATION: &str = r#"You are a memory recorder. Given an action and its result, decide what is worth remembering.

Action: {action_description}
Result: {result_description}

For each learnable observation, output a JSON object with:
- statement: what was learned
- kind: Experience, ProceduralRule, or Observation
- confidence: 0.0-1.0
- worth_remembering: true/false

If nothing is worth remembering, output an empty JSON array []."#;

pub fn render_recorder_prompt(action_desc: &str, result_desc: &str) -> String {
    RECORDER_CLASSIFICATION
        .replace("{action_description}", action_desc)
        .replace("{result_description}", result_desc)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_PLACEHOLDER_KEYS: &[&str] = &[
        "{message}",
        "{goal}",
        "{context}",
        "{actions}",
        "{intent}",
        "{action_description}",
        "{result_description}",
    ];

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
        assert!(prompt.contains("read { path: String"));
        assert!(prompt.contains("expected_state"));
        assert!(prompt.contains("report_to_main"));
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
        let prompt = render_recorder_prompt("read /etc/hosts", "file contained 3 host entries");
        assert!(prompt.contains("Action: read /etc/hosts"));
        assert!(prompt.contains("Result: file contained 3 host entries"));
        assert!(prompt.contains("worth_remembering"));
    }

    #[test]
    fn test_actions_description_is_not_empty() {
        assert!(!ACTIONS_DESCRIPTION.is_empty());
        assert!(ACTIONS_DESCRIPTION.contains("read"));
        assert!(ACTIONS_DESCRIPTION.contains("write"));
        assert!(ACTIONS_DESCRIPTION.contains("edit"));
        assert!(ACTIONS_DESCRIPTION.contains("delete"));
        assert!(ACTIONS_DESCRIPTION.contains("run_command"));
        assert!(ACTIONS_DESCRIPTION.contains("report_to_main"));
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

    // ── SystemPrompts tests ──

    #[test]
    fn system_prompts_new_roundtrip() {
        let prompts = SystemPrompts::new("conv", "main", "impl");
        assert_eq!(prompts.conversation, "conv");
        assert_eq!(prompts.main, "main");
        assert_eq!(prompts.impl_template, "impl");
    }

    #[test]
    fn system_prompts_defaults_use_builtin_templates() {
        let prompts = SystemPrompts::defaults();
        assert_eq!(prompts.conversation, INTENT_DECOMPOSITION);
        assert_eq!(prompts.main, PLANNER_PLAN_GENERATION);
        assert_eq!(prompts.impl_template, CORE_ACTION_SELECTION);
    }

    #[test]
    fn system_prompts_load_from_temp_dir_with_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("conversation.md"), "conv prompt\n").unwrap();
        std::fs::write(dir.path().join("main.md"), "main prompt\n").unwrap();
        std::fs::write(dir.path().join("impl.md"), "impl prompt\n").unwrap();

        let prompts = SystemPrompts::load(dir.path()).expect("load");
        assert!(prompts.conversation.contains("conv prompt"));
        assert!(prompts.main.contains("main prompt"));
        assert!(prompts.impl_template.contains("impl prompt"));
    }

    #[test]
    fn system_prompts_load_from_empty_dir_uses_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let prompts = SystemPrompts::load(dir.path()).expect("load");
        assert_eq!(prompts.conversation, INTENT_DECOMPOSITION);
        assert_eq!(prompts.main, PLANNER_PLAN_GENERATION);
        assert_eq!(prompts.impl_template, CORE_ACTION_SELECTION);
    }

    #[test]
    fn system_prompts_load_partial_dir_mixed() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Only conversation.md exists; main.md and impl.md are missing.
        std::fs::write(dir.path().join("conversation.md"), "custom conv\n").unwrap();

        let prompts = SystemPrompts::load(dir.path()).expect("load");
        assert!(prompts.conversation.contains("custom conv"));
        assert_eq!(prompts.main, PLANNER_PLAN_GENERATION);
        assert_eq!(prompts.impl_template, CORE_ACTION_SELECTION);
    }

    #[test]
    fn system_prompts_load_nonexistent_dir_uses_defaults() {
        let prompts = SystemPrompts::load(Path::new("/nonexistent/prompts/dir"))
            .expect("load from nonexistent dir");
        assert_eq!(prompts.conversation, INTENT_DECOMPOSITION);
        assert_eq!(prompts.main, PLANNER_PLAN_GENERATION);
        assert_eq!(prompts.impl_template, CORE_ACTION_SELECTION);
    }

    #[test]
    fn system_prompts_load_empty_files_use_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("conversation.md"), "   \n").unwrap(); // whitespace only
        std::fs::write(dir.path().join("main.md"), "").unwrap();
        std::fs::write(dir.path().join("impl.md"), "\n\n").unwrap();

        let prompts = SystemPrompts::load(dir.path()).expect("load");
        assert_eq!(prompts.conversation, INTENT_DECOMPOSITION);
        assert_eq!(prompts.main, PLANNER_PLAN_GENERATION);
        assert_eq!(prompts.impl_template, CORE_ACTION_SELECTION);
    }
}
