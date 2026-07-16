# IskIn — New-Generation AI Agent

## Why

All shipping agents (OpenClaw, Claude Code, Copilot, Devin, Cursor) share the same architecture under the hood:

```
while (!done) {
    messages = build_context(history, summary, system_prompt);
    response = llm.chat(messages);
    if (response.has_tool_calls()) {
        execute_tools(response.tool_calls);
        history.append(response, tool_results);
    } else {
        done = true;
    }
}
```

This is not engineering. It is a chat loop with tools. The LLM is used as the entire cognitive architecture rather than as one component within a designed system.

Problems with the chat loop:
- **Context pollution.** History grows, compaction loses critical details, LLM can't distinguish signal from noise.
- **No learning from mistakes.** Errors are buried in 40K tokens of history; the agent makes the same mistake next session.
- **No verification.** LLM says "done" → agent believes it. No state check, no expected outcome comparison.
- **Single thread of reasoning.** One linear conversation. No parallel exploration, no hypothesis testing.
- **Memory is pull-based.** LLM decides what to query — but it doesn't know what it doesn't know.
- **No world model.** The agent has no structured representation of what it knows, what it believes, and with what confidence.

## What

IskIn replaces the chat loop with a cognitive architecture:

### 1. Messages → Facts (not history)
Raw input is parsed into structured facts: entities, relations, state changes. LLM output is parsed the same way. The chat transcript is ephemeral — facts persist.

### 2. World Model / Belief State
A structured, queryable model of what the agent knows: facts with temporal decay, confidence scores, and explicit contradictions. "The user is in Saint Petersburg" is not a sentence in a chat log — it is a fact in a store with a confidence of 1.0, last confirmed on date X.

### 3. Push-Based Memory (not pull)
The system determines what facts are relevant to the current goal and provides them to the LLM. The LLM does not search memory — memory is injected into its input by the system. This eliminates the "LLM doesn't know what to ask for" problem.

### 4. LLM as a State Transition Function
Input: relevant facts + current goal + available actions.
Output: chosen action + expected new state.
The LLM does not chat. It advances the system toward a goal.

### 5. Parallel Reasoning Streams
Multiple LLM calls run in parallel on different sub-tasks. Each stream has its own context, its own sub-goal, its own state.

### 6. Monitor LLMs
Separate LLM calls watch each reasoning stream. They receive stream state and decide: merge (useful result), continue (in progress), kill (stuck, looping, hallucinating).

### 7. Memory Recording Layer
After every action, a separate LLM call evaluates: "Is there anything in this action+result that should be remembered long-term?" Facts are classified, tagged with confidence, and stored — or discarded. The agent builds procedural memory from experience.

## Principles

- **LLM is a component, not the architecture.** The system is designed; the LLM executes within it.
- **Deterministic where possible.** Type system, validation, state machines — not "LLM will figure it out."
- **Push, don't pull.** The system provides context; the LLM doesn't search for it.
- **Verify, don't trust.** Every action has an expected outcome. If state doesn't match expectation — flag, don't continue.
- **Learn once, remember forever.** A mistake made is a fact stored. A solution found is a procedure saved.

## Implementation

**The project is written in pure Rust.** Decided 2026-07-16 (see `docs/decisions.md`). No Python sidecars, no external orchestration frameworks. Reference projects (Engram, MemoryOS, NEXUS, SUBIT-64, Agento, Hindsight) are idea and schema sources only — their code is not used.

Component map and workspace layout: `docs/architecture.md`.

## References

See research session 2026-07-15 in `memory/2026-07-15.md` for:
- Existing component projects (Engram, MemoryOS, NEXUS, SUBIT-64, Agento, Hindsight)
- DeepSeek shared chat analysis of agent architectures

Note: the original "assembly strategy" (LangGraph + existing Python components) from that session is superseded by the Rust decision.
