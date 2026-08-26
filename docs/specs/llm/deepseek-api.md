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

## 10. Implementation Gap in iskin_llm

As of 2026-07-20, `iskin_llm::ChatMessage` is used for both serialization and
deserialization. It has:

```rust
#[serde(default, skip_serializing_if = "Option::is_none")]
reasoning_content: Option<String>,
```

This is correct for *response parsing* (the field may be absent) but
**incorrect for request serialization** — when thinking mode is on,
`reasoning_content` MUST be sent back for every assistant message in
multi-turn history.

**Action needed:** Either:
- (A) Split into `RequestChatMessage` (always serializes `reasoning_content`)
  and `ResponseChatMessage` (deserializes it optionally), or
- (B) Remove `skip_serializing_if` and always send `reasoning_content: null`
  when absent (needs API confirmation that null is accepted).

Additionally, the current `build_chat_completion_request_body` only sends a
single user message. Multi-turn transcripts (as built by the session model in
`iskin_core`) will need the full message array passed through.

---

## See Also

- [`llm-and-cache.md`](llm-and-cache.md) — KV-cache physics, append-only rule
- [`architecture.md`](../runtime/architecture.md) — LLM as state transition function
