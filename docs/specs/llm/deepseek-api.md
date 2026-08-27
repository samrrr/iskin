# DeepSeek API — Message Format Reference

Status: reference doc, 2026-07-20. Applies to `iskin_llm` (DeepSeek client).

This document captures DeepSeek V4 Flash API specifics relevant to IskIn's LLM transport layer.
Base format is OpenAI-compatible, with critical additions for thinking mode.

---

## 1. Basic Message Format

Standard OpenAI-compatible JSON array of `messages`:

```json
{
  "model": "deepseek-v4-flash",
  "messages": [
    {"role": "system", "content": "You are a helpful assistant."},
    {"role": "user", "content": "Hello!"},
    {"role": "assistant", "content": "Hi there!"},
    {"role": "user", "content": "What is 2+2?"}
  ]
}
```

This is the foundation for all other scenarios.

---

## 2. Thinking Mode — CRITICAL

DeepSeek V4 Flash supports thinking mode (`thinking`), where the model first
generates internal reasoning (`reasoning_content`), then the final answer
(`content`).

### The key rule

**If thinking mode is enabled, every assistant message in history MUST carry
its `reasoning_content` field.** Without it, multi-turn requests will fail
with HTTP 400.

### Request 1 (thinking enabled):

```json
{
  "model": "deepseek-v4-flash",
  "messages": [
    {"role": "user", "content": "Solve: 2+2*2?"}
  ],
  "thinking": {"type": "enabled"},
  "reasoning_effort": "high"
}
```

### Response 1:

```json
{
  "choices": [{
    "message": {
      "role": "assistant",
      "reasoning_content": "Multiplication first: 2*2=4, then addition: 2+4=6.",
      "content": "6"
    }
  }]
}
```

### Request 2 (continuation) — `reasoning_content` is **required**:

```json
{
  "model": "deepseek-v4-flash",
  "messages": [
    {"role": "user", "content": "Solve: 2+2*2?"},
    {
      "role": "assistant",
      "content": "6",
      "reasoning_content": "Multiplication first: 2*2=4, then addition: 2+4=6."
    },
    {"role": "user", "content": "Now add 3."}
  ],
  "thinking": {"type": "enabled"}
}
```

**Omitting `reasoning_content` in request 2 → HTTP 400.**

### IskIn consequence

The `ChatMessage` struct in `iskin_llm` must serialize `reasoning_content`
when present — the `ChatMessage` used for *requests* must differ from the one
used for *response parsing*, or the `skip_serializing_if` must be removed.

Currently (2026-07-20): `reasoning_content` is parsed from responses and
stored in `LlmResponse.thinking`, but the wire-format `ChatMessage` skips it
on serialization. Multi-turn transcripts with thinking-enabled sessions will
need to carry it through.

---

## 3. Tool Calling

DeepSeek V4 Flash supports OpenAI-style function calling. The message history
includes:

- Assistant message with `tool_calls`
- Tool response with `role: "tool"`

```json
{
  "model": "deepseek-v4-flash",
  "messages": [
    {"role": "user", "content": "Weather in Moscow?"},
    {
      "role": "assistant",
      "content": null,
      "tool_calls": [{
        "id": "call_1",
        "type": "function",
        "function": {
          "name": "get_weather",
          "arguments": "{\"city\":\"Moscow\"}"
        }
      }]
    },
    {
      "role": "tool",
      "tool_call_id": "call_1",
      "content": "{\"temp\": 5, \"condition\": \"cloudy\"}"
    }
  ],
  "tools": [
    {
      "type": "function",
      "function": {
        "name": "get_weather",
        "description": "Get current weather for a city",
        "parameters": {
          "type": "object",
          "properties": {
            "city": {"type": "string", "description": "City name"}
          },
          "required": ["city"]
        }
      }
    }
  ]
}
```

**With thinking mode:** assistant messages with `tool_calls` must also carry
`reasoning_content` if present.

---

## 4. System Prompt

A single `role: "system"` message at the start of the array:

```json
{"role": "system", "content": "You are a code assistant. Use tools when needed."}
```

---

## 5. Context Window

DeepSeek V4 Flash supports **1M tokens** context window. Messages are simply
appended to the end of the array — no special handling for long context.

However, see [`llm-and-cache.md`](llm-and-cache.md) for why IskIn uses
append-only transcripts and discrete compaction rather than rebuilding the
message array from scratch every turn.

---

## 6. Reasoning Effort Levels

| Level | `reasoning_effort` | Cost | Use in IskIn |
|---|---|---|---|
| Off | (omit `thinking`) | baseline | Impl sessions doing simple edits |
| High | `"high"` | moderate | Main session planning, decomposition |
| Max | `"max"` | highest | Complex multi-step reasoning |

Mapped to IskIn's `ThinkingLevel` enum in `iskin_types::config`:

```rust
pub enum ThinkingLevel {
    Off,    // no thinking toggle
    High,   // reasoning_effort: "high"
    Max,    // reasoning_effort: "max"
}
```

---

## 7. Conversation API (vs. Completions)

IskIn always uses the **Chat Completions** API:

```
POST https://api.deepseek.com/v1/chat/completions
```

The older `/v1/completions` endpoint is not used.

---

## 8. Retry & Error Handling

DeepSeek error semantics (as implemented in `iskin_llm`):

| Status | Meaning | Retry? |
|---|---|---|
| 2xx | Success | — |
| 400 | Bad request (e.g. missing `reasoning_content`) | ❌ Fail immediately |
| 401 | Invalid API key | ❌ Fail immediately |
| 429 | Rate limited | ✅ Retry with backoff |
| 5xx | Server error | ✅ Retry with backoff |

Retry policy: 3 attempts, 10s + [0–1s] jitter between attempts.
After exhaustion → `IskinError::Unavailable`.

---

## 9. Python Reference

```python
from openai import OpenAI

client = OpenAI(
    api_key="YOUR_API_KEY",
    base_url="https://api.deepseek.com"
)

messages = [
    {"role": "system", "content": "You are a math assistant."},
    {"role": "user", "content": "What is 2+2*2?"}
]

# First request
response = client.chat.completions.create(
    model="deepseek-v4-flash",
    messages=messages,
    thinking={"type": "enabled"},
    reasoning_effort="high"
)

msg = response.choices[0].message
# Must preserve reasoning_content for next turn
messages.append({
    "role": "assistant",
    "content": msg.content,
    "reasoning_content": msg.reasoning_content
})

# Second request — continues the conversation
messages.append({"role": "user", "content": "Now add 3."})

response2 = client.chat.completions.create(
    model="deepseek-v4-flash",
    messages=messages,
    thinking={"type": "enabled"}
)
```

---

## 10. Streaming Transport — Why `stream: true` Is Not Optional

`iskin_llm` sends **every** request with `stream: true` and reassembles the
event stream into a complete response before returning. Streaming is a
transport detail: `LlmCaller::call` still returns one whole `LlmResponse`, and
nothing above `iskin_llm` knows the difference.

### The reason is timeouts, not live output

With `stream: false` DeepSeek sends the response **headers immediately** and
then withholds the body until generation is finished. Two consequences:

- `HTTP 200` in the log proves only that TLS and auth worked. It says nothing
  about whether the model is making progress.
- Any *overall* deadline on the call is a bet on how long the model will think.
  A healthy 90-second generation and a dead connection look identical: silence.

That bet was lost in production: a 60-second overall deadline (`ureq`'s
`AgentBuilder::timeout`, which covers reading the body) killed Stage 1's dedup
call every single time, because dedup asks the model to reproduce ~10 KB of
markdown. On Windows the failure surfaced as `os error 10060` — the OS-level
socket read timeout that `ureq`'s deadline mechanism installs — which looks
exactly like a network fault and is not one.

### Timeout model

| Bound | Value | What it protects against |
|---|---|---|
| `timeout_connect` | 20 s | unreachable host |
| `timeout_write` | 60 s | stalled request upload |
| `timeout_read` (idle) | 180 s | dead connection — **reset by every frame**, including keep-alive comments |
| hard cap in the read loop | 15 min | a stream that trickles forever |

`AgentBuilder::timeout` must **never** be set: it takes precedence over the
other two and reintroduces the overall deadline.

### Wire format

One frame per line; frames are separated by blank lines:

```text
data: {"choices":[{"delta":{"role":"assistant"}}]}
data: {"choices":[{"delta":{"reasoning_content":"let me "}}]}
data: {"choices":[{"delta":{"content":"Hel"}}]}
data: {"choices":[{"delta":{"content":"lo"}}]}
: keep-alive
data: {"choices":[{"delta":{},"finish_reason":"stop"}]}
data: [DONE]
```

- `content` and `reasoning_content` are **fragments** to be concatenated.
- `: ` starts a comment (keep-alive) — ignored, but it resets the idle timeout.
- A frame with `"choices": []` (usage-only) is legal and not an error.
- An error can arrive **after** a 200, as a frame with an `error` object.
- A stream that ends without `[DONE]` is treated as a failure: a truncated
  completion must never be handed to the caller as if it were whole.

### Tool calls arrive fragmented

This is the part that needs real code. `id`, `type` and `name` come once, in
the call's first frame; `arguments` stream in as string pieces; every frame
carries the call's `index`:

```text
data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read","arguments":""}}]}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\""}}]}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":": \"src/main.rs\"}"}}]}}]}
```

Rules `stream.rs` follows:

- accumulate by `index` (a `BTreeMap`), so the final order is the model's order
  and not the arrival order — frames for parallel calls interleave;
- identity fields are set once and never overwritten with a later empty string;
- a call whose `name` never arrived is dropped: it cannot be executed, and
  keeping it would surface as `unknown tool ""` far from the cause;
- a call with no `arguments` at all becomes `{}`, so it still deserializes.

### Concurrency

The HTTP call is blocking (`ureq`), so it runs on
`tokio::task::spawn_blocking` and the retry backoff uses `tokio::time::sleep`.
A slow completion parks a blocking thread, not a runtime worker — Stage 1 and
Stage 5 run several sessions in parallel, and blocking workers starved timers
and the Web UI.

### Mocking it in tests

A mock API server has to speak SSE. A buffered JSON body now looks like a
stream that closed before sending anything (see
`integration-test/tests/mock_stage0_flow.rs`, which fragments both content and
tool-call arguments on purpose).

---

## 11. Request/Response Type Split

Requests use `RequestChatMessage`, which **always** serializes
`reasoning_content` when present — required for multi-turn thinking mode
(section 2). Responses are decoded from stream deltas by `iskin_llm::stream`;
there is no buffered-response type any more, because the transport never
receives a buffered response.

---

## See Also

- [`llm-and-cache.md`](llm-and-cache.md) — KV-cache physics, append-only rule
- [`architecture.md`](../runtime/architecture.md) — LLM as state transition function
