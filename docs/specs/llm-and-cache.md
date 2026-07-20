# LLM, KV-Cache, and Why Transcripts Are Append-Only

Status: written 2026-07-18 with Nikita. Foundational background for
[`stream-model.md`](../concepts/stream-model.md) and [`fact-feed.md`](../concepts/fact-feed.md).
Also see [`deepseek-api.md`](deepseek-api.md) for the DeepSeek-specific message format.
This document explains the physics we build on: what an LLM call actually is,
what the KV-cache does, why rewriting history is forbidden, and how compaction
must work in IskIn transcripts.

## 1. What an LLM Actually Is (operationally)

Strip away the chat UI and an LLM is a **pure, stateless function**:

```
f(token_sequence) -> probability distribution over the next token
```

Generation is an autoregressive loop: sample a token, append it to the
sequence, call `f` again. That's all "thinking" is at the transport level.

Key consequences:

- **The model has no memory between calls.** Everything it "knows" for a given
  request lives in two places: the frozen weights, and the tokens of the
  prompt. Nothing else exists.
- **"Chat" is a client-side illusion.** Every turn, the client re-sends the
  *entire* transcript (system prompt + all messages) and the model predicts
  the continuation. The model never "remembers the previous message" — it
  re-reads it, every single time.
- **For IskIn this means: the transcript IS the stream's state.** The model is
  a stateless transition function applied to it (this is Layer 4 in
  [`architecture.md`](architecture.md), generalized: the "state" is the visible window of the
  transcript). Whoever controls the transcript controls the cognition.

## 2. What the KV-Cache Is

### Inside one request

Transformer attention computes, for every token at every layer, a **key** and
**value** vector. A naive implementation would recompute all of them for every
generated token — O(n²) work per token. Instead, the runtime caches the K/V
tensors of all previous tokens (the **KV-cache**), so each new token only
computes its own K/V and attends over the cache. This is why generating token
10,001 is cheap even though "the model re-reads everything": re-reading is a
cache lookup, not a recompute.

### Across requests: prefix caching

Providers (DeepSeek included — "context caching") extend this across API
calls: the KV-cache for a prompt **prefix** is persisted (RAM/disk). If the
next request starts with byte-for-byte the same token prefix, the provider
reuses the cached K/V instead of recomputing.

Effects:

- **Cost.** Cache-hit input tokens are typically 4–10× cheaper than cache-miss
  tokens (DeepSeek bills them as a separate line item).
- **Latency.** Prefill (time to first token) drops from "proportional to whole
  transcript" to "proportional to the new suffix".

### The one rule that matters

**The cache is valid only up to the first differing token.**

If request N+1 differs from request N at token position *i* — even by one
character — everything from *i* onward is a cache miss and gets recomputed at
full price. There is no "diff patching" of a KV-cache: attention at position
*i+1* depends on position *i*, so a change anywhere poisons everything after
it.

## 3. Why We Never Rewrite History

An agent loop naturally grows its transcript by **appending**: model output,
tool result, next model output. Under prefix caching this is the ideal access
pattern — every call reuses the entire previous transcript as a cache hit and
pays full price only for the new tail.

Now consider "smart" transcript editing between turns:

- deleting an old irrelevant message;
- fixing a typo in an earlier tool result;
- re-ranking / refreshing a fact block injected 20 messages ago;
- inserting a status line at the top;
- putting a current timestamp in the system prompt.

Every one of these moves the first-difference point toward the top of the
transcript and turns the whole remainder into a cache miss. A 100K-token
transcript re-billed at the cache-miss rate on **every turn** is the
difference between an affordable agent and a 10× more expensive, 10× slower
one. This is not a style preference; it is the economics of the transformer.

Hence the discipline:

- **Append-only.** A message, once in the transcript, is immutable. Facts that
  changed are *appended* as new messages, never patched into old ones
  (`fact-feed.md` already follows this: injections are new system messages).
- **Stable prefix.** The pinned context + system prompt at the top must be
  byte-for-byte identical across calls. No clocks, no random IDs, no
  "currently running: X" counters in the prefix. Anything volatile goes at the
  *bottom* of the prompt, after the stable bulk, where invalidation is cheap.
- **No reordering, no in-place summarizing, no message-level GC** during
  normal operation. Cleaning up the transcript is exclusively the job of
  compaction (below), which is a deliberate, rare event.

**Time in an append-only transcript (decided 2026-07-18).** Because messages
are immutable, any *relative* time rendered into a message ("just now",
"~1 hour old") silently rots as the transcript ages — true at write time,
wrong forever after, and unfixable without busting the cache. The compatible
scheme: every *appended message* carries its own absolute UTC timestamp, and
facts render absolute `recorded_at` stamps instead of relative ages. The
model infers "now" from the newest message's stamp and derives staleness by
comparison — old fact messages then correctly read as old, with zero edits to
history. (OpenClaw solves this identically: an envelope timestamp on each
message.) Details: `fact-feed.md` § Time and Staleness.

This also explains why we don't rebuild the prompt from scratch each step
(the pre-M2 `run_once` did exactly that): a freshly assembled prompt with
re-ranked facts is a near-total cache miss every call, *and* it destroys the
model's view of its own action history (the looping failure documented in
`fact-feed.md`). Transcript + append-only fixes both at once.

## 4. Compaction

### Why it must exist

The context window is finite and the transcript grows without bound. At some
point something must be dropped. There is no way around it — the only question
is how to drop with minimal damage.

### Why it's a discrete event, not a continuous process

Compaction edits the transcript above the tail, so by §3 it **invalidates the
prefix cache from the edit point down — i.e. almost entirely**. That's
unavoidable, so the design goal is to make it *rare and big*, not *frequent
and small*:

- Trigger at a high-water mark (e.g. ~80% of the window), not every turn.
- Free a large chunk at once (down to a low-water mark), so the newly
  established prefix then stays stable for many turns and re-earns its cache.
- Between compactions: strictly append-only.

One full-price prefill per compaction, amortized over the long cache-friendly
stretch that follows, is the cost model.

### What compaction does in IskIn

From `stream-model.md` / `fact-feed.md`, already decided:

1. **Pinned context never compacts.** The system-guaranteed context at the top
   of an implementation session (goal, injected files, project context) is immutable and
   survives every compaction. Compaction eats the transcript *middle*: oldest
   unpinned messages first.
2. **The recent tail survives.** The model needs its latest actions to reason
   about progress; compaction keeps a recent-token budget intact.
3. **Compaction is oblivious to consumers.** Transcript messages carry
   metadata (`fact_ids`: which facts this message mentions), and any state
   like "facts currently known to the stream" is **derived by scanning the
   surviving window**, never maintained incrementally. So compaction just
   drops old messages — no reporting contract, no eviction events, nothing to
   keep in sync. A fact whose carrier message fell out of the window vanishes
   from the next scan automatically and becomes eligible for re-injection
   (decided with Nikita, 2026-07-18; details in `fact-feed.md`).
4. **The UI is unaffected.** Compaction changes the *model's visible window*,
   never the stored stream history. The Web UI keeps showing the full
   transcript, including everything the model can no longer see.

### Drop vs. summarize

Two strategies for the messages being removed:

| Strategy | Cost | Risk |
|---|---|---|
| **Drop** — remove oldest unpinned messages outright | free | loses information silently |
| **Summarize** — replace the removed span with one LLM-written summary message | one extra LLM call | summary is lossy and its errors become "ground truth" |

IskIn has a structural advantage here that chat-loop agents lack: **the durable
outcomes of old messages are supposed to live in the world model as facts**
(Layer 7 records them; the feed re-injects them when relevant — and since
visibility is rescanned from the surviving window, re-injection after
compaction happens automatically). So dropped history is not gone, it is
*demoted* from verbatim transcript to structured memory. This makes plain
dropping much safer for us than for a history-only agent, and is exactly the
division of labor the architecture intends: transcript = short-term working
memory, world model = long-term memory.

Starting policy: **drop + LLM-summarize**. Dropped messages are replaced by a
single `Compaction` message whose text is generated by an **explicit LLM call**
with a summarization prompt. This gives the model a lossy but useful summary
of removed history at the cost of one extra inference per compaction. The
summary should cover: key decisions made, actions taken, outcomes achieved,
and any unresolved work. The current deterministic marker
(`"Compacted N messages..."`) is a temporary placeholder.

## 5. Normative Rules

- **R1 — Append-only transcripts.** No edits, deletions, or reordering of
  existing messages outside compaction.
- **R2 — Byte-stable prefix.** Pinned context and system prompt are identical
  across calls within a stream. Nothing volatile (time, counters, randomness)
  above the transcript tail.
- **R3 — Compaction is a discrete event.** High-water trigger, large step to a
  low-water mark, oldest-unpinned-first, pinned context and recent tail
  intact.
- **R4 — Derived state over maintained state.** Messages carry fact
  annotations (`fact_ids`); anything like "facts visible in this stream" is
  recomputed by scanning the current window, never tracked via events.
  Compaction stays oblivious: it drops messages and owes nobody a report.
- **R5 — New information is appended, never patched.** Updated facts,
  corrections, and status changes enter as new messages.
- **R7 — Absolute timestamps only.** Appended messages carry their own UTC
  stamp; rendered content never contains relative time ("just now",
  "~1 hour"), because immutable messages make relative time rot. The model
  derives staleness by comparing stamps against the newest message.
- **R6 — Model window ≠ stored history.** Storage and UI keep everything;
  compaction only shapes what the model sees.

## Open Questions

- Exact high/low-water marks (config keys, per stream type?) — Session's
  transcript is long-lived and may need different thresholds than short Impl
  streams.
- Should the `[compacted]` marker enumerate dropped tool calls ("you already
  read src/lib.rs twice") to further suppress looping?
- Do we ever need summarization, or do recorded facts + re-injection cover it?
  Revisit after real usage data.
- Surfacing provider cache metrics (hit/miss token counts per call) in stream
  telemetry to catch accidental cache-busting regressions early.
