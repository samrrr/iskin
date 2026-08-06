//! Smoke test: binary starts → Stage 0 creates dialogue session.
//!
//! Starts the binary, connects via WebSocket, and verifies
//! the dialogue session appears in the global list.
//! No LLM calls — fast (<5 seconds).
//!
//! Run: `cargo test --test smoke_test`

mod common;

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value as JsonValue;
use tokio_tungstenite::tungstenite::Message as WsMsg;

#[tokio::test]
async fn stage0_creates_dialogue_session() {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    let port = common::find_free_port();
    let mut guard = common::ProcessGuard::start(port, &manifest);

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
                .map_or(false, |arr| arr.iter().any(|s| s["id"] == "dialogue"));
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

    // Request transcript — verify system prompt is present.
    let req = serde_json::json!({"type":"transcript","session_id":"dialogue"});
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

    let _ = ws.close(None).await;

    // ProcessGuard::drop kills and waits. No explicit cleanup needed.
    // But we can explicitly kill before the guard drops to get a clean
    // shutdown first.
    guard.kill_and_wait();
}
