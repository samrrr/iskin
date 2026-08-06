//! Integration test: Stage 0 full flow with mock HTTP LLM server.
//!
//! Simulates a real user conversation across 3 turns:
//! 1. User: "Привет" → mock thinks + responds "Привет! Чем могу помочь?"
//! 2. User: "Hello World" → mock calls write tool, then responds
//! 3. User: "next stage" → mock calls advance_from_0_to_next_stage
//!
//! Starts a tiny HTTP server that mimics the DeepSeek chat-completions API,
//! returning pre-scripted responses in order. No real API tokens consumed.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::routing::post;
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value as JsonValue};
use tokio_tungstenite::tungstenite::Message as WsMsg;

/// Pre-scripted mock response that the mock server returns.
#[derive(Clone)]
struct MockResponse {
    body: JsonValue,
}

/// Shared state for the mock server.
struct MockState {
    responses: Mutex<Vec<MockResponse>>,
}

async fn chat_completions(
    State(state): State<Arc<MockState>>,
    _body: String,
) -> axum::response::Json<JsonValue> {
    let mut queue = state.responses.lock().unwrap();
    if queue.is_empty() {
        eprintln!("[mock-server] WARNING: no more responses, returning error");
        return axum::response::Json(json!({
            "error": {"message": "mock: no more responses"}
        }));
    }
    let resp = queue.remove(0);
    eprintln!(
        "[mock-server] returning response, {} remaining",
        queue.len()
    );
    axum::response::Json(resp.body)
}

/// Read a text frame from the WebSocket and parse as JSON.
macro_rules! read_frame {
    ($ws:expr) => {{
        let frame = tokio::time::timeout(Duration::from_secs(5), $ws.next())
            .await
            .expect("timeout")
            .expect("closed")
            .expect("error");
        match frame {
            WsMsg::Text(t) => serde_json::from_str::<JsonValue>(&t).expect("json"),
            other => panic!("expected text frame, got: {other:?}"),
        }
    }};
}

/// Build a DeepSeek-compatible text response with reasoning_content.
fn text_response(content: &str, reasoning: &str) -> JsonValue {
    json!({
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": content,
                "reasoning_content": reasoning,
                "tool_calls": null
            },
            "finish_reason": "stop"
        }]
    })
}

/// Build a DeepSeek-compatible tool-call response.
fn tool_call_response(tool_name: &str, arguments: &str) -> JsonValue {
    json!({
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": "",
                "reasoning_content": format!("calling {tool_name}"),
                "tool_calls": [{
                    "id": format!("call_{tool_name}"),
                    "type": "function",
                    "function": {
                        "name": tool_name,
                        "arguments": arguments
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    })
}

async fn start_mock_server() -> (u16, Arc<MockState>) {
    let responses = vec![
        // Turn 1: "Привет" → thinking + text
        MockResponse {
            body: text_response(
                "Привет! Чем могу помочь?",
                "The user said hello. I should greet back and ask what they need.",
            ),
        },
        // Turn 2: write tool call
        MockResponse {
            body: tool_call_response("write", r#"{"path":"hello.txt","content":"Hello World"}"#),
        },
        // After tool result -- confirm
        MockResponse {
            body: text_response(
                "Я создал файл hello.txt с содержимым «Hello World».",
                "The write tool succeeded. I should confirm the result.",
            ),
        },
        // Turn 3: advance_from_0_to_next_stage
        MockResponse {
            body: tool_call_response("advance_from_0_to_next_stage", "{}"),
        },
        // After advance -- final message
        MockResponse {
            body: text_response(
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
                .filter_map(|tc| tc["function"]["name"].as_str())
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

    // Give Stage 0 time to create the dialogue session.
    tokio::time::sleep(Duration::from_secs(2)).await;

    // ── Connect WebSocket ──────────────────────────────────────────
    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("ws connect");

    // Wait for dialogue session.
    let mut found = false;
    for _attempt in 0..15 {
        ws.send(WsMsg::Text(r#"{"type":"sessions"}"#.into()))
            .await
            .expect("ws send");
        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timeout")
            .expect("closed")
            .expect("error");
        if let WsMsg::Text(text) = frame {
            let v: JsonValue = serde_json::from_str(&text).expect("json");
            if v["sessions"]
                .as_array()
                .map_or(false, |arr| arr.iter().any(|s| s["id"] == "dialogue"))
            {
                found = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(found, "dialogue session not found");

    // ── Helpers ────────────────────────────────────────────────────
    let send_msg =
        |text: &str| -> JsonValue { json!({"type":"send","session_id":"dialogue","text": text}) };
    let request_transcript =
        || -> JsonValue { json!({"type":"transcript","session_id":"dialogue","limit":200}) };

    // ── Turn 1: "Привет" ───────────────────────────────────────────
    ws.send(WsMsg::Text(send_msg("Привет").to_string().into()))
        .await
        .expect("send Привет");
    tokio::time::sleep(Duration::from_secs(4)).await;

    ws.send(WsMsg::Text(request_transcript().to_string().into()))
        .await
        .expect("transcript 1");
    let t1 = read_frame!(&mut ws);
    let e1 = t1["entries"].as_array().expect("entries");
    dump_transcript("After turn 1 (Привет)", e1);

    // ── Turn 2: write tool call ────────────────────────────────────
    ws.send(WsMsg::Text(
        send_msg("Создай файл hello.txt с Hello World")
            .to_string()
            .into(),
    ))
    .await
    .expect("send hello world");
    tokio::time::sleep(Duration::from_secs(4)).await;

    ws.send(WsMsg::Text(request_transcript().to_string().into()))
        .await
        .expect("transcript 2");
    let t2 = read_frame!(&mut ws);
    let e2 = t2["entries"].as_array().expect("entries");
    dump_transcript("After turn 2 (write)", e2);

    // ── Turn 3: advance ────────────────────────────────────────────
    ws.send(WsMsg::Text(
        send_msg("Всё готово, давай дальше").to_string().into(),
    ))
    .await
    .expect("send advance");
    tokio::time::sleep(Duration::from_secs(4)).await;

    ws.send(WsMsg::Text(request_transcript().to_string().into()))
        .await
        .expect("transcript 3");
    let t3 = read_frame!(&mut ws);
    let e3 = t3["entries"].as_array().expect("entries");
    dump_transcript("After turn 3 (advance)", e3);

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
