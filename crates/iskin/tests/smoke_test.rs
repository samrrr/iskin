//! Smoke test: binary starts → Stage 0 creates dialogue session.
//!
//! Starts the binary, connects via WebSocket, and verifies
//! the dialogue session appears in the global list.
//! No LLM calls — fast (<5 seconds).
//!
//! Run: `cargo test --test smoke_test`

use std::fs;
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value as JsonValue;
use tokio_tungstenite::tungstenite::Message as WsMsg;

const START_TIMEOUT: Duration = Duration::from_secs(30);

fn find_free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[tokio::test]
async fn stage0_creates_dialogue_session() {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config_dir = manifest.join("data").join("config");
    let api_json = config_dir.join("api.json");

    let real_exists = api_json.exists();
    if !real_exists {
        let _ = fs::create_dir_all(&config_dir);
        fs::write(&api_json, r#"{"api_key":"sk-test"}"#).unwrap();
    }

    let port = find_free_port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_iskin"))
        .arg("--port")
        .arg(port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn iskin");

    // Wait for port.
    let start = Instant::now();
    let mut bound = false;
    while start.elapsed() < START_TIMEOUT {
        if let Ok(Some(status)) = child.try_wait() {
            child.kill().ok(); child.wait().ok();
            if !real_exists { fs::remove_file(&api_json).ok(); }
            panic!("iskin exited with {status} before binding port");
        }
        if TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            bound = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !bound {
        child.kill().ok(); child.wait().ok();
        if !real_exists { fs::remove_file(&api_json).ok(); }
        panic!("port not open after {START_TIMEOUT:?}");
    }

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
        ws.send(WsMsg::Text(r#"{"type":"sessions"}"#.into())).await.expect("ws send");

        let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await.expect("recv timeout")
            .expect("ws closed")
            .expect("ws error");
        if let WsMsg::Text(text) = frame {
            let v: JsonValue = serde_json::from_str(&text).expect("json");
            let has_dialogue = v["sessions"].as_array().map_or(false, |arr| {
                arr.iter().any(|s| s["id"] == "dialogue")
            });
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
    ws.send(WsMsg::Text(req.to_string().into())).await.expect("transcript send");

    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await.expect("timeout")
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
    assert!(entries.len() >= 1, "expected at least system prompt, got {} entries", entries.len());

    let first = &entries[0];
    let variant_type = first["variant"]["type"].as_str().unwrap();
    assert_eq!(variant_type, "system", "first entry must be system prompt");

    let system_text = first["variant"]["text"].as_str().unwrap();
    assert!(!system_text.is_empty(), "system prompt must be non-empty");
    assert!(system_text.contains("stage"), "system prompt must mention 'stage'");

    // Second entry (if present) should be the LLM error message
    // — worker fires immediately, dummy API key fails.
    if entries.len() >= 2 {
        let second = &entries[1];
        assert!(
            matches!(second["variant"]["type"].as_str(), Some("model") | Some("error")),
            "second entry should be model/error response, got: {second:?}"
        );
    }

    let _ = ws.close(None).await;
    child.kill().ok(); child.wait().ok();
    if !real_exists { fs::remove_file(&api_json).ok(); }
}
