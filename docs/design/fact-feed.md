# Fact Feed — Incremental Fact Injection into Reasoning Streams

Status: designed with Nikita, 2026-07-18. NOT implemented.

## What

A system that drip-feeds relevant facts into a reasoning stream (Impl, and later
other stream types) **while it thinks**. The stream is not a stateless
prompt-rebuild loop — it is a persistent chat, and between the stream's
thinking/tool blocks the system inserts fact messages.

Target picture of a stream transcript:

```
[pinned context — uncompressable, top of window]
[stream goal]
model: thinking block → tool call (read_file src/lib.rs)
tool: result
system: RELEVANT FACTS:
  - [environment] clang is not installed on this machine (conf 0.9, ~2 days old)
  - [project] iskin_tools enforces resolve_safe path checks (conf 1.0, ~1 hour old)
  - [project] tests live in crates/iskin/tests/ (conf 0.8, ~10 days old)
  ... up to 10 facts ...
model: next thinking block → tool call
tool: result
system: RELEVANT FACTS:
  - [experience] last cargo build failed on missing import (conf 0.7, ~1 hour old)
  ... only facts NOT injected before ...
```

## Rules

1. **Injection point:** after every completed thinking block + tool call, before
   the next LLM call. One fact message per injection point.
2. **Batch size:** up to N facts per injection (config, default 10). Fewer is
   fine; zero → no fact message inserted at all.
3. **Each fact appears at most once in the *current context window*, not once
   per stream lifetime.** The stream keeps an `injected: HashSet<FactId>` that
   mirrors which fact messages are *still visible* in the transcript. When
   compaction drops old messages, every fact that lived only in the dropped
   messages is **evicted from the set** and becomes eligible for re-injection.
   Otherwise a fact mentioned once at the start would be suppressed forever —
   no matter how important — purely because the set remembers a message the
   model can no longer see. Invariant: `injected` ≡ facts currently present in
   the visible window. (Open question: re-inject when the fact's
   statement/confidence changed materially since injection.)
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
- [<type>] <statement> (conf <0.0–1.0>, <coarse age>)
```

- **Type** — where the fact belongs: project / environment / experience /
  rule / instruction / belief. Derived from `FactKind` (+ `FactSource` for the
  project-vs-environment split: `EnvObserved` → environment). Exact mapping TBD.
- **Confidence** — the stored 0.0–1.0 value, rendered as-is.
- **Coarse age** — bucketed, precision explicitly unimportant; the model only
  needs a feel for staleness:
  `just now` (<10 min) / `~1 hour` / `~N hours` / `~1 day` / `~N days` /
  `~1 week` / `~1 month` / `~N months` / `~1 year+`.
  Computed from `recorded_at`.

## Selection Sketch

Per stream, a `FactFeed` object:

```
FactFeed {
    injected: HashSet<FactId>,
    batch_size: usize,          // config, default 10
}

fn next_batch(recent_window, goal, store, graph) -> Vec<Fact>
```

Scoring reuses the existing `PushSelector` machinery (fresh / trusted / hot /
best) as a base, plus a **recency-relevance** component:

- entity overlap: entities referenced by recent tool calls (file paths, hosts,
  programs) mapped to `EntityId` → facts bound to those entities and their
  graph neighbors score up (P25 — facts bind to entities);
- text match of fact statements against the recent window (BM25 via tantivy
  when it lands; first iteration can use simple token overlap);
- already-injected facts are excluded before ranking.

Deterministic given identical input, same as the current selector.

## What This Changes Architecturally

The current Impl pipeline (`AgentCore::run_once`) rebuilds the whole prompt each
step: goal + ranked facts + actions. There is no chat continuity, and the same
facts may be re-selected every step.

The Fact Feed model requires Impl streams to become **persistent chats**:

- messages accumulate (thinking, tool results, fact injections);
- pinned context (M2.5) stays at the top, uncompressable — unchanged;
- fact injections arrive as system messages between turns;
- the ranked-facts block inside the initial prompt shrinks or disappears —
  facts arrive through the feed instead.

This aligns with the stream model (see `stream-model.md`): an Impl stream is
"like a chat agent" with a system-guaranteed context, not a stateless loop.

## Config

| Key | Meaning | Default |
|---|---|---|
| `fact_feed.batch_size` | max facts per injection | 10 |
| `fact_feed.recent_window` | how many recent messages/tool results feed relevance | TBD |
| `fact_feed.min_score` | relevance floor — below it, inject fewer than batch_size | TBD |

## Open Questions

- Re-injection policy when a fact is updated (new confidence / contradiction
  resolved) after it was already shown.
- Does Main get a feed too? Main never acts, but planning benefits from
  corrective facts (M3 Tribunal blocks actions through exactly this channel).
- **Compaction itself is not implemented anywhere yet** (2026-07-18 audit:
  only mentioned in comments/docs; the current `run_once` rebuilds the prompt
  each step, there is no accumulated transcript at all, and nothing handles
  hitting the model context limit). Persistent-chat Impl streams make
  compaction a real prerequisite, and it must report *which messages were
  dropped* so the feed can evict their facts from `injected`.
- Token budget: 10 facts × every tool call grows the transcript; need a cap or
  compaction rule for old fact messages.
- Whether `touch` (hot-score bump) should count feed injections, initial-prompt
  selections, or both.
