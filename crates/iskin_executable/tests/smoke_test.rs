// Integration test: unwrap/expect is idiomatic here (a failing test should panic).
#![allow(clippy::unwrap_used, clippy::expect_used, unused_crate_dependencies)]

//! Smoke test: binary starts → Stage 0 creates dialogue session.
//!
//! Starts the binary, connects via WebSocket, and verifies
//! the dialogue session appears in the global list.
//! No LLM calls -- fast (<5 seconds).
//!
//! Run: `cargo test -p integration-test --test smoke_test`

mod common;

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value as JsonValue;
use tokio_tungstenite::tungstenite::Message as WsMsg;

#[tokio::test]
async fn stage0_creates_dialogue_session() {
    let port = common::find_free_port();
    let mut guard = common::ProcessGuard::start(port);

    // Give Stage 0 time to create the dialogue session.
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Connect via WebSocket.
    let url = format!("ws://127.0.0.1:{port}/ws");
    let (mut ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("ws connect");

    // Poll sessions until dialogue appears.
    let mut found = false;
    for attempt in 0..10 {
        ws.send(WsMsg::Text(r#"{"type":"sessions"}"#.into()))
            .await
            .expect("ws send");

        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("recv timeout")
            .expect("ws closed")
            .expect("ws error");
        if let WsMsg::Text(text) = frame {
            let v: JsonValue = serde_json::from_str(&text).expect("json");
            let has_dialogue = v["sessions"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|s| s["id"] == "stage0_dialogue"));
            if has_dialogue {
                found = true;
                break;
            }
        }
        if attempt < 9 {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    assert!(found, "dialogue session not found after 10 attempts");

    // Request transcript -- verify system prompt is present.
    let req = serde_json::json!({"type":"transcript","session_id":"stage0_dialogue"});
    ws.send(WsMsg::Text(req.to_string().into()))
        .await
        .expect("transcript send");

    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timeout")
        .expect("closed")
        .expect("error");
    let transcript: JsonValue = match frame {
        WsMsg::Text(t) => serde_json::from_str(&t).expect("json"),
        other => panic!("expected text, got: {other:?}"),
    };

    let entries = transcript["entries"]
        .as_array()
        .expect("entries must be array");
    assert!(!entries.is_empty(), "transcript is empty");
    assert_eq!(
        entries.len(),
        1,
        "expected exactly 1 entry (system prompt), got {}",
        entries.len()
    );

    let first = &entries[0];
    let variant_type = first["variant"]["type"].as_str().unwrap();
    assert_eq!(variant_type, "system", "first entry must be system prompt");

    let system_text = first["variant"]["text"].as_str().unwrap();
    assert!(!system_text.is_empty(), "system prompt must be non-empty");
    assert!(
        system_text.contains("stage"),
        "system prompt must mention 'stage'"
    );

    // ── Send a user message and verify it appears immediately ───
    let send_msg =
        serde_json::json!({"type":"send","session_id":"stage0_dialogue","text":"привет"});
    ws.send(WsMsg::Text(send_msg.to_string().into()))
        .await
        .expect("send message");

    // Give Stage0 one tick to process (push_and_persist is immediate).
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Request transcript again -- must now contain system + user.
    let req2 = serde_json::json!({"type":"transcript","session_id":"stage0_dialogue"});
    ws.send(WsMsg::Text(req2.to_string().into()))
        .await
        .expect("transcript2 send");

    let frame2 = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timeout2")
        .expect("closed2")
        .expect("error2");
    let transcript2: JsonValue = match frame2 {
        WsMsg::Text(t) => serde_json::from_str(&t).expect("json2"),
        other => panic!("expected text, got: {other:?}"),
    };

    let entries2 = transcript2["entries"]
        .as_array()
        .expect("entries2 must be array");

    eprintln!("Transcript entries after user message:");
    for (i, entry) in entries2.iter().enumerate() {
        let vt = entry["variant"]["type"].as_str().unwrap_or("?");
        let body = entry["variant"]["text"]
            .as_str()
            .unwrap_or(entry["variant"]["message"].as_str().unwrap_or("-"));
        eprintln!("  [{i}] {vt}: {body}");
    }

    // Must have at least 2 entries: system + user.
    assert!(
        entries2.len() >= 2,
        "expected at least 2 entries (system + user), got {}: {:?}",
        entries2.len(),
        entries2
            .iter()
            .map(|e| e["variant"]["type"].as_str().unwrap_or("?"))
            .collect::<Vec<_>>()
    );

    // Second entry must be the user message.
    let user_type = entries2[1]["variant"]["type"].as_str().unwrap();
    assert_eq!(user_type, "user", "entry 1 must be user, got: {user_type}");

    let user_text = entries2[1]["variant"]["text"].as_str().unwrap();
    assert_eq!(user_text, "привет", "user text must match");

    eprintln!("[OK] user message 'привет' appears in transcript immediately");

    let _ = ws.close(None).await;
    guard.kill_and_wait();
}
