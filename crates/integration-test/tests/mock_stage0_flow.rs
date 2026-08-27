// Integration test: unwrap/expect is idiomatic here (a failing test should panic).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_crate_dependencies,
    clippy::print_stderr,
    clippy::print_stdout
)]

//! Integration test: Stage 0 full flow with mock HTTP LLM server.
//!
//! Simulates a real user conversation across 3 turns:
//! 1. User: "Привет" → mock thinks + responds "Привет! Чем могу помочь?"
//! 2. User: "Hello World" → mock calls write tool, then responds
//! 3. User: "next stage" → mock calls advance_from_0_to_next_stage
//!
//! Starts a tiny HTTP server that mimics the DeepSeek chat-completions API,
//! returning pre-scripted responses in order. No real API tokens consumed.
//!
//! Uses polling (100ms intervals) instead of fixed sleeps — test finishes
//! as soon as iskin responds, typically under 2 seconds.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value as JsonValue};
use tokio_tungstenite::tungstenite::Message as WsMsg;

/// Pre-scripted mock response: the SSE body the mock server replies with.
///
/// The transport asks for `stream: true`, so the mock has to speak the same
/// wire format the real API does — a buffered JSON body would look like a
/// stream that closed before sending anything.
#[derive(Clone)]
struct MockResponse {
    sse_body: String,
}

/// Shared state for the mock server.
struct MockState {
    responses: Mutex<Vec<MockResponse>>,
}

async fn chat_completions(
    State(state): State<Arc<MockState>>,
    _body: String,
) -> axum::response::Response {
    let mut queue = state.responses.lock().unwrap();
    if queue.is_empty() {
        eprintln!("[mock-server] WARNING: no more responses, returning error");
        // 400 is non-retryable: the transport fails fast and the test's own
        // assertion reports the real problem instead of timing out three times.
        return (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": {"message": "mock: no more responses"}})),
        )
            .into_response();
    }
    let resp = queue.remove(0);
    eprintln!(
        "[mock-server] returning response, {} remaining",
        queue.len()
    );
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        resp.sse_body,
    )
        .into_response()
}

/// Wrap one delta object into an SSE data frame.
fn frame(delta: JsonValue) -> String {
    format!("data: {}\n\n", json!({"choices": [{"delta": delta}]}))
}

/// Terminating frames: `finish_reason`, then the `[DONE]` sentinel.
fn tail(finish_reason: &str) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"delta": {}, "finish_reason": finish_reason}]})
    )
}

/// Build a DeepSeek-compatible streamed text response with reasoning_content.
fn text_response(content: &str, reasoning: &str) -> String {
    let mut body = frame(json!({"role": "assistant"}));
    body.push_str(&frame(json!({"reasoning_content": reasoning})));
    // Split the content in two frames: the transport must join them back.
    let split_at = content
        .char_indices()
        .nth(content.chars().count() / 2)
        .map_or(content.len(), |(i, _)| i);
    body.push_str(&frame(json!({"content": &content[..split_at]})));
    body.push_str(&frame(json!({"content": &content[split_at..]})));
    body.push_str(&tail("stop"));
    body
}

/// Build a DeepSeek-compatible streamed tool-call response.
///
/// The arguments arrive in fragments, exactly as the real API sends them.
fn tool_call_response(tool_name: &str, arguments: &str) -> String {
    let mut body = frame(json!({"reasoning_content": format!("calling {tool_name}")}));
    body.push_str(&frame(json!({"tool_calls": [{
        "index": 0,
        "id": format!("call_{tool_name}"),
        "type": "function",
        "function": {"name": tool_name, "arguments": ""}
    }]})));
    let split_at = arguments
        .char_indices()
        .nth(arguments.chars().count() / 2)
        .map_or(arguments.len(), |(i, _)| i);
    for piece in [&arguments[..split_at], &arguments[split_at..]] {
        body.push_str(&frame(json!({"tool_calls": [{
            "index": 0,
            "function": {"arguments": piece}
        }]})));
    }
    body.push_str(&tail("tool_calls"));
    body
}

async fn start_mock_server() -> (u16, Arc<MockState>) {
    let responses = vec![
        // Turn 1: "Привет" → thinking + text
        MockResponse {
            sse_body: text_response(
                "Привет! Чем могу помочь?",
                "The user said hello. I should greet back and ask what they need.",
            ),
        },
        // Turn 2: write tool call
        MockResponse {
            sse_body: tool_call_response(
                "write",
                r#"{"path":"hello.txt","content":"Hello World"}"#,
            ),
        },
        // After tool result -- confirm
        MockResponse {
            sse_body: text_response(
                "Я создал файл hello.txt с содержимым «Hello World».",
                "The write tool succeeded. I should confirm the result.",
            ),
        },
        // Turn 3: advance_from_0_to_next_stage
        MockResponse {
            sse_body: tool_call_response("advance_from_0_to_next_stage", "{}"),
        },
        // After advance -- final message
        MockResponse {
            sse_body: text_response(
                "Отлично! Переходим к Stage 1.",
                "The user approved. Stage transition confirmed.",
            ),
        },
    ];

    let state = Arc::new(MockState {
        responses: Mutex::new(responses),
    });

    let app = Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });

    eprintln!("[mock-server] listening on port {port}");
    (port, state)
}

fn dump_transcript(label: &str, entries: &[JsonValue]) {
    eprintln!("=== {label} ({len} entries) ===", len = entries.len());
    for (i, e) in entries.iter().enumerate() {
        let v = &e["variant"];
        let t = v["type"].as_str().unwrap_or("?");
        let txt = v["text"].as_str().unwrap_or("");
        let tc = &v["tool_calls"];
        if tc.is_array() && !tc.as_array().unwrap().is_empty() {
            let names: Vec<&str> = tc
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|call| call["function"]["name"].as_str())
                .collect();
            eprintln!("  [{i}] {t}: {:.80} | tool_calls={names:?}", txt);
        } else if t == "tool_result" {
            let ok = v["ok"].as_bool().unwrap_or(false);
            let out = v["output"].as_str().unwrap_or("");
            eprintln!("  [{i}] {t}: ok={ok} {:.80}", out);
        } else {
            eprintln!("  [{i}] {t}: {:.80}", txt);
        }
    }
}

/// Poll transcript until it has strictly more entries than `min_count`,
/// or until `poll_timeout` expires.
async fn poll_transcript_growth<S>(
    ws: &mut S,
    min_count: usize,
    poll_timeout: Duration,
) -> Vec<JsonValue>
where
    S: StreamExt<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>>
        + Unpin
        + SinkExt<WsMsg>,
    <S as futures_util::Sink<WsMsg>>::Error: std::fmt::Debug,
{
    let start = std::time::Instant::now();
    loop {
        let req = json!({"type":"transcript","session_id":"stage0_dialogue","limit":200});
        ws.send(WsMsg::Text(req.to_string().into())).await.unwrap();

        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("transcript read timeout")
            .expect("ws closed")
            .expect("ws error");
        let v: JsonValue = match frame {
            WsMsg::Text(t) => serde_json::from_str(&t).expect("json"),
            other => panic!("expected text frame, got: {other:?}"),
        };
        let entries: Vec<JsonValue> = v["entries"].as_array().cloned().unwrap_or_default();
        if entries.len() > min_count {
            return entries;
        }
        if start.elapsed() >= poll_timeout {
            panic!("transcript did not grow past {min_count} entries within {poll_timeout:?}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Poll sessions until `dialogue` appears, or `poll_timeout` expires.
async fn poll_dialogue_session<S>(ws: &mut S, poll_timeout: Duration)
where
    S: StreamExt<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>>
        + Unpin
        + SinkExt<WsMsg>,
    <S as futures_util::Sink<WsMsg>>::Error: std::fmt::Debug,
{
    let start = std::time::Instant::now();
    loop {
        ws.send(WsMsg::Text(r#"{"type":"sessions"}"#.into()))
            .await
            .unwrap();

        let frame = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("sessions read timeout")
            .expect("ws closed")
            .expect("ws error");
        if let WsMsg::Text(text) = &frame {
            let v: JsonValue = serde_json::from_str(text).expect("json");
            if v["sessions"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|s| s["id"] == "stage0_dialogue"))
            {
                return;
            }
        }
        if start.elapsed() >= poll_timeout {
            panic!("dialogue session not found within {poll_timeout:?}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn mock_stage0_three_turn_dialogue() {
    // ── Start mock LLM server ──────────────────────────────────────
    let (mock_port, _mock_state) = start_mock_server().await;
    let mock_url = format!("http://127.0.0.1:{mock_port}");

    // Give the server a moment to bind.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // ── Start iskin binary pointing at mock server ─────────────────
    let port = common::find_free_port();
    let mut guard = common::ProcessGuard::start_with_llm_base(
        port,
        r#"{"provider":"deepseek","api_key":"sk-mock"}"#,
        Some(&mock_url),
    );

    // ── Connect WebSocket ──────────────────────────────────────────
    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("ws connect");

    // Wait for dialogue session via polling (up to 10s).
    poll_dialogue_session(&mut ws, Duration::from_secs(10)).await;

    // ── Helpers ────────────────────────────────────────────────────
    let send_msg = |text: &str| -> JsonValue {
        json!({"type":"send","session_id":"stage0_dialogue","text": text})
    };

    // ── Turn 1: "Привет" ───────────────────────────────────────────
    let pre_t1_count = poll_transcript_growth(&mut ws, 0, Duration::from_secs(10))
        .await
        .len();
    ws.send(WsMsg::Text(send_msg("Привет").to_string().into()))
        .await
        .expect("send Привет");
    let e1 = poll_transcript_growth(&mut ws, pre_t1_count, Duration::from_secs(10)).await;
    dump_transcript("After turn 1 (Привет)", &e1);

    // ── Turn 2: write tool call ────────────────────────────────────
    let pre_t2 = e1.len();
    ws.send(WsMsg::Text(
        send_msg("Создай файл hello.txt с Hello World")
            .to_string()
            .into(),
    ))
    .await
    .expect("send hello world");
    let e2 = poll_transcript_growth(&mut ws, pre_t2, Duration::from_secs(10)).await;
    dump_transcript("After turn 2 (write)", &e2);

    // ── Turn 3: advance ────────────────────────────────────────────
    let pre_t3 = e2.len();
    ws.send(WsMsg::Text(
        send_msg("Всё готово, давай дальше").to_string().into(),
    ))
    .await
    .expect("send advance");
    let e3 = poll_transcript_growth(&mut ws, pre_t3, Duration::from_secs(10)).await;
    dump_transcript("After turn 3 (advance)", &e3);

    // ── Assertions ─────────────────────────────────────────────────
    let variant_types: Vec<&str> = e3
        .iter()
        .map(|e| e["variant"]["type"].as_str().unwrap_or("?"))
        .collect();

    assert!(
        variant_types.contains(&"user"),
        "transcript must contain user messages"
    );
    assert!(
        variant_types.contains(&"model_message"),
        "transcript must contain model_message (live view fix)"
    );
    assert!(
        variant_types.contains(&"model_thinking"),
        "transcript must contain model_thinking"
    );
    assert!(
        variant_types.contains(&"model_tool_calls"),
        "transcript must contain model_tool_calls"
    );

    // Verify user message text.
    let user_texts: Vec<&str> = e3
        .iter()
        .filter(|e| e["variant"]["type"].as_str() == Some("user"))
        .map(|e| e["variant"]["text"].as_str().unwrap_or(""))
        .collect();
    eprintln!("User texts: {user_texts:?}");
    assert!(
        user_texts.iter().any(|t| t.contains("Привет")),
        "must contain Привет message"
    );

    // Verify model_message entries have non-empty text.
    let model_texts: Vec<&str> = e3
        .iter()
        .filter(|e| e["variant"]["type"].as_str() == Some("model_message"))
        .map(|e| e["variant"]["text"].as_str().unwrap_or(""))
        .collect();
    eprintln!("Model message texts: {model_texts:?}");
    assert!(
        !model_texts.is_empty(),
        "must have at least one model_message"
    );

    let _ = ws.close(None).await;
    guard.kill_and_wait();

    eprintln!("=== mock_stage0_three_turn_dialogue: PASSED ===");
}
