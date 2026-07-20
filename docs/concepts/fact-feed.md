# Fact Feed — Incremental Fact Injection into Reasoning Streams

Status: designed with Nikita, 2026-07-18. NOT implemented.

## What

A system that drip-feeds relevant facts into a reasoning stream (Impl, and later
other stream types) **while it thinks**. The stream is not a stateless
prompt-rebuild loop — it is a persistent chat, and between the stream's
thinking/tool blocks the system inserts fact messages.

## Transcripts Are Mandatory (decided 2026-07-18)

**Every reasoning stream works on an accumulated transcript of its own actions.**
The stream's context is its message history: what it thought, which tools it
called, what they returned, plus the fact messages injected by the system.

This is a deliberate, settled decision, not an implementation convenience:

- A facts-only context (no transcript) makes the system **loop**: the model
  cannot see that it already tried X and Y just now and that they led nowhere,
  so it tries them again. The model needs its own action history to reason
  about progress.
- We are almost certainly not moving away from the transcript model — current
  LLMs are trained on chat transcripts and will not work reliably at the end of
  a task without one.
- So the design is: **transcript as the working context** + **facts drip-fed
  into it** — not one or the other.

What the model sees vs. what the UI shows:

- **The model** receives only the *visible window*: the transcript compacted
  from the top (oldest messages dropped/summarized first), pinned context
  always intact.
- **The Web UI** shows the stream's chat **in full** — nothing is hidden from
  the user by compaction. Injected fact messages are rendered in the UI too,
  so the user can see exactly which facts the system pushed and when.

Target picture of a stream transcript:

```
[pinned context — uncompressable, top of window]
[stream goal]
model: thinking block → tool call (read_file src/lib.rs)
tool: result
system @ 2026-07-18 00:35 UTC: RELEVANT FACTS:
  - [environment] clang is not installed on this machine (conf 0.9, rec 2026-07-16 21:04)
  - [project] iskin_tools enforces resolve_safe path checks (conf 1.0, rec 2026-07-17 23:12)
  - [project] tests live in crates/iskin/tests/ (conf 0.8, rec 2026-07-08 14:30)
  ... up to 10 facts ...
model: next thinking block → tool call
tool: result
system @ 2026-07-18 00:41 UTC: RELEVANT FACTS:
  - [experience] last cargo build failed on missing import (conf 0.7, rec 2026-07-17 23:58)
  ... only facts NOT injected before ...
```

## Rules

1. **Injection point:** after every completed thinking block + tool call, before
   the next LLM call. One fact message per injection point.
2. **Batch size:** up to N facts per injection (config, default 10). Fewer is
   fine; zero → no fact message inserted at all.
3. **Each fact appears at most once in the *current context window*, not once
   per stream lifetime — and this is derived state, not maintained state
   (decided with Nikita, 2026-07-18).** Every transcript message carries a
   metadata array `fact_ids: Vec<FactId>` — which facts this message mentions
   (for injected fact messages: exactly the facts in the batch). The set of
   facts known to the stream *right now* is computed by **scanning the
   messages of the current visible window** and unioning their `fact_ids`.
   There is no separately maintained `injected` set and no synchronization
   contract: compaction simply drops old messages and neither knows nor cares
   about facts. A fact whose only carrier message fell out of the window
   disappears from the scan result automatically and becomes eligible for
   re-injection. Single source of truth (the transcript itself), self-healing
   on every rescan — strictly more stable than event-driven eviction.
   (Open question: re-inject when the fact's statement/confidence changed
   materially since injection.)
4. **Relevance is dynamic, not goal-static.** Selection matches facts against
   what the model was thinking about *recently* — the last thinking block,
   the last tool calls and their arguments/results, the entities they touched —
   not just the fixed leaf goal. The goal contributes, but the recent window
   dominates.
5. **Facts cover environment, project, files, procedures** — whatever the world
   model holds, filtered by relevance.

## Fact Rendering

One line per fact:

```
- [<type>] <statement> (conf <0.0–1.0>, rec <recorded_at, UTC, minute precision>)
```

- **Type** — where the fact belongs: project / environment / experience /
  rule / instruction / belief. Derived from `FactKind` (+ `FactSource` for the
  project-vs-environment split: `EnvObserved` → environment). Exact mapping TBD.
- **Confidence** — the stored 0.0–1.0 value, rendered as-is.
- **Absolute `recorded_at` timestamp, never relative age (decided with
  Nikita, 2026-07-18).** An earlier draft rendered coarse relative age
  ("just now", "~1 hour") — rejected: messages are immutable (append-only),
  so a relative age is true at write time and silently wrong ever after, and
  we cannot go back and update "just now" in an old message. Absolute stamps
  never rot.

## Time and Staleness

- **Every injected fact message is stamped with its injection time**
  (`system @ <UTC timestamp>: RELEVANT FACTS:`); the same convention applies
  to other appended message types (user input, tool results).
- **The model infers "now" from the newest message's timestamp** and derives
  staleness by comparing stamps: a fact message that has drifted deep into
  the transcript reads as correspondingly old — automatically, with zero
  edits to history. This is the same solution OpenClaw uses (an envelope
  timestamp on every message).
- **No current-time field anywhere in the stable prefix** (pinned context,
  system prompt) — that would bust the KV-cache every call (see
  `llm-and-cache.md` R2). Time enters the transcript only inside appended
  messages.

## Selection Sketch

**No definitive selection algorithm is decided yet.** For now (decided
2026-07-18) selection is done by an LLM call, with code doing the actual
search:

1. After the model finishes a thinking block + tool call, take the **tail of
   the transcript, roughly the last 2 KB** (config).
2. Call a cheap LLM with a **very short system prompt**: "here is what the
   model has been doing; produce a search query — keywords — for facts that
   could help it next".
3. **Code** runs that query against the fact store (keyword/text match; BM25
   via tantivy when it lands, simple token overlap first) and ranks candidates
   by relevance.
4. Facts already visible (present in the `visible_facts` scan of the current
   window) are struck from the list.
5. Up to `batch_size` (default 10) of the remaining facts are appended to the
   transcript as a fact message.

This is explicitly an interim mechanism: the LLM-generated query step may later
be replaced by something deterministic (entity overlap from tool-call
arguments, embeddings, graph traversal), but that replacement is an open
question, not a plan.

Per stream, a `FactFeed` object (stateless w.r.t. injected facts — the
visible set is recomputed from message metadata each time):

```
FactFeed {
    batch_size: usize,          // config, default 10
}

fn visible_facts(window: &[Message]) -> HashSet<FactId>   // scan + union fact_ids
fn next_batch(transcript_tail, goal, store, graph, visible) -> Vec<Fact>
```

Supporting signals the ranking can also use (existing `PushSelector` machinery:
fresh / trusted / hot / best, plus entity graph):

- entity overlap: entities referenced by recent tool calls (file paths, hosts,
  programs) mapped to `EntityId` → facts bound to those entities and their
  graph neighbors score up (P25 — facts bind to entities);
- facts already visible in the window are excluded before ranking.

## What This Changes Architecturally

The current Impl pipeline (`AgentCore::run_once`) rebuilds the whole prompt each
step: goal + ranked facts + actions. There is no chat continuity, and the same
facts may be re-selected every step.

The Fact Feed model requires implementation sessions to become **persistent chats**:

- messages accumulate (thinking, tool results, fact injections);
- pinned context (M2.5) stays at the top, uncompressable — unchanged;
- fact injections arrive as system messages between turns;
- the ranked-facts block inside the initial prompt shrinks or disappears —
  facts arrive through the feed instead.

This aligns with the stream model (see `stream-model.md`): an implementation session is
"like a chat agent" with a system-guaranteed context, not a stateless loop.

## Config

| Key | Meaning | Default |
|---|---|---|
| `fact_feed.batch_size` | max facts per injection | 10 |
| `fact_feed.tail_bytes` | transcript tail given to the query-LLM | ~2 KB |
| `fact_feed.min_score` | relevance floor — below it, inject fewer than batch_size | TBD |

## Open Questions

- **How to select the needed facts — no definitive answer.** The LLM-query
  interim mechanism above is a placeholder; candidate replacements:
  deterministic entity-overlap scoring, embeddings, graph traversal, or a
  hybrid. Revisit after real usage data.
- Re-injection policy when a fact is updated (new confidence / contradiction
  resolved) after it was already shown.
- Does Session get a feed too? Session never acts, but planning benefits from
  corrective facts (M3 Tribunal blocks actions through exactly this channel).
- **Compaction itself is not implemented anywhere yet** (2026-07-18 audit:
  only mentioned in comments/docs; the current `run_once` rebuilds the prompt
  each step, there is no accumulated transcript at all, and nothing handles
  hitting the model context limit). Persistent-chat implementation sessions make
  compaction a real prerequisite. Thanks to per-message `fact_ids` metadata it
  needs no fact-awareness at all: drop messages, done — the next
  `visible_facts` scan reflects the new window.
- Token budget: 10 facts × every tool call grows the transcript; need a cap or
  compaction rule for old fact messages.
- Whether `touch` (hot-score bump) should count feed injections, initial-prompt
  selections, or both.

## See also

- [LLM & KV-cache](../specs/llm-and-cache.md) — append-only rule, prefix caching,
  compaction rules, and why fact visibility is derived from message metadata.
