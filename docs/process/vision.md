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

**Problems with the chat loop:**

- **Context pollution.** History grows, compaction loses critical details, LLM can't distinguish signal from noise.
- **No learning from mistakes.** Errors are buried in 40K tokens of history; the agent makes the same mistake next session.
- **No verification.** LLM says "done" → agent believes it. No state check, no expected outcome comparison.
- **Single thread of reasoning.** One linear conversation. No parallel exploration, no hypothesis testing.
- **Memory is pull-based.** LLM decides what to query — but it doesn't know what it doesn't know.
- **No world model.** The agent has no structured representation of what it knows, what it believes, and with what confidence.

## What

IskIn replaces the chat loop with a **designed cognitive architecture** of 7 layers:

1. Messages → structured **facts** (not raw history)
2. **World model** with entities, relations, temporal decay, contradiction resolution
3. **Push-based memory** — system injects relevant facts, LLM never searches
4. LLM as a **state transition function** — typed input/output, not a chatbot
5. **Parallel reasoning streams** — multiple LLM calls on independent sub-tasks
6. **Monitor LLMs** — separate calls watch each stream, decide merge/continue/kill
7. **Memory recording** — after every action, classify and store what's worth remembering

Full architecture dive: [`architecture.md`](../specs/architecture.md).

## Principles

- **LLM is a component, not the architecture.** The system is designed; the LLM executes within it.
- **Deterministic where possible.** Type system, validation, state machines — not "LLM will figure it out."
- **Push, don't pull.** The system provides context; the LLM doesn't search for it.
- **Verify, don't trust.** Every action has an expected outcome. If state doesn't match — flag, don't continue.
- **Learn once, remember forever.** A mistake made is a fact stored. A solution found is a procedure saved.

## Implementation

**Pure Rust.** Decided 2026-07-16 (see [`decisions.md`](decisions.md)). No Python sidecars.

Workspace layout and component map: [`architecture.md`](../specs/architecture.md).

## References

See research session 2026-07-15 in `memory/2026-07-15.md` for:
- Existing component projects (Engram, MemoryOS, NEXUS, SUBIT-64, Agento, Hindsight)
- DeepSeek shared chat analysis of agent architectures

The original "assembly strategy" (LangGraph + existing Python components) from that session is superseded by the Rust decision.
