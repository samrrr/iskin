//! Integration tests for the `request_state` / `state_snapshot` protocol
//! (Web UI state sync).
//!
//! Stream lifecycle events are fanned out through a broadcast channel with
//! no backlog, so clients that connect late or reconnect can never recover
//! past `stream_created` / `stream_status` frames from the fan-out alone.
//! The server therefore keeps a registry of every stream's latest lifecycle
//! and serves it on demand: the client sends `{"type":"request_state"}` and
//! receives `{"type":"state_snapshot","streams":{...}}`.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message as ClientFrame;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use iskin::api::{build_router, spawn_conversation_stream};
use iskin_types::{SessionState, StreamEvent, StreamEventStatus};

type ClientSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const RECV_TIMEOUT: Duration = Duration::from_secs(5);

/// Start a full server on an ephemeral port and return its `ws://` URL.
async fn start_test_server(state: iskin::api::AppState) -> String {
    let router = build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral test port");
    let local_addr = listener.local_addr().expect("read bound test address");
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("test server crashed");
    });
    format!("ws://{local_addr}/ws")
}

async fn connect_client(url: &str) -> ClientSocket {
    let (socket, _handshake_response) = connect_async(url).await.expect("ws connect failed");
    socket
}

async fn send_text(socket: &mut ClientSocket, payload: &str) {
    socket
        .send(ClientFrame::text(payload.to_string()))
        .await
        .expect("ws send failed");
}

/// Receive frames until one with `"type": "state_snapshot"` arrives,
/// skipping interleaved broadcast frames (stream events, messages).
async fn recv_state_snapshot(socket: &mut ClientSocket) -> serde_json::Value {
    loop {
        let frame = tokio::time::timeout(RECV_TIMEOUT, socket.next())
            .await
            .expect("timed out waiting for a state_snapshot frame")
            .expect("connection closed while waiting for a frame")
            .expect("ws transport error");
        if let ClientFrame::Text(text) = frame {
            let json: serde_json::Value =
                serde_json::from_str(text.as_str()).expect("server sent invalid JSON frame");
            if json["type"] == "state_snapshot" {
                return json;
            }
        }
    }
}

/// Request snapshots until `streams[stream_id].lifecycle == expected` or a
/// deadline passes. The registry tracker runs as a separate task, so a
/// broadcast event is not guaranteed to be reflected in the very next
/// snapshot — polling absorbs that scheduling gap deterministically.
async fn await_lifecycle(socket: &mut ClientSocket, stream_id: &str, expected: &str) {
    let deadline = tokio::time::Instant::now() + RECV_TIMEOUT;
    loop {
        send_text(socket, r#"{"type":"request_state"}"#).await;
        let snapshot = recv_state_snapshot(socket).await;
        let lifecycle = &snapshot["streams"][stream_id]["lifecycle"];
        if lifecycle == expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "stream '{stream_id}' never reached lifecycle '{expected}'; \
             last snapshot: {snapshot}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The two long-lived streams (Conversation, Main) are created at server
/// start — before any client can connect. They must appear in the snapshot
/// even when no stream event was ever broadcast.
#[tokio::test]
async fn snapshot_contains_long_lived_streams_before_any_events() {
    let url = start_test_server(spawn_conversation_stream()).await;
    let mut client = connect_client(&url).await;

    send_text(&mut client, r#"{"type":"request_state"}"#).await;
    let snapshot = recv_state_snapshot(&mut client).await;

    let conversation = &snapshot["streams"]["conversation"];
    assert_eq!(conversation["label"], "User Conversation");
    assert_eq!(conversation["stream_type"], "conversation");
    assert_eq!(conversation["lifecycle"], "pending");

    let main = &snapshot["streams"]["main"];
    assert_eq!(main["label"], "Main Session");
    assert_eq!(main["stream_type"], "main_session");
    assert_eq!(main["lifecycle"], "pending");
}

/// The registry mirrors lifecycle transitions: created → running →
/// completed, each visible through subsequent snapshots.
#[tokio::test]
async fn snapshot_tracks_lifecycle_transitions() {
    let state = spawn_conversation_stream();
    let events = state.stream_event_sender();
    let url = start_test_server(state).await;
    let mut client = connect_client(&url).await;

    events
        .send(StreamEvent::StreamCreated {
            stream_id: "impl_s1".to_string(),
            label: "Write main.rs".to_string(),
            stream_type: "implementation".to_string(),
            state: SessionState::Passive,
        })
        .expect("registry tracker must be subscribed");
    await_lifecycle(&mut client, "impl_s1", "created").await;

    events
        .send(StreamEvent::StreamStatus {
            stream_id: "impl_s1".to_string(),
            status: StreamEventStatus::Running,
            state: SessionState::Active,
        })
        .expect("registry tracker must be subscribed");
    await_lifecycle(&mut client, "impl_s1", "running").await;

    events
        .send(StreamEvent::StreamStatus {
            stream_id: "impl_s1".to_string(),
            status: StreamEventStatus::Completed {
                summary: "done".to_string(),
            },
            state: SessionState::Passive,
        })
        .expect("registry tracker must be subscribed");
    await_lifecycle(&mut client, "impl_s1", "completed").await;

    // Label and type from the creation event survive the status updates.
    send_text(&mut client, r#"{"type":"request_state"}"#).await;
    let snapshot = recv_state_snapshot(&mut client).await;
    assert_eq!(snapshot["streams"]["impl_s1"]["label"], "Write main.rs");
    assert_eq!(
        snapshot["streams"]["impl_s1"]["stream_type"],
        "implementation"
    );
}

/// A client that connects AFTER the events were broadcast — the exact bug
/// this protocol fixes — still recovers the current state via snapshot.
#[tokio::test]
async fn late_connecting_client_recovers_state_from_snapshot() {
    let state = spawn_conversation_stream();
    let events = state.stream_event_sender();
    let url = start_test_server(state).await;

    // Broadcast lifecycle events while NO client is connected; only the
    // server-side registry tracker observes them.
    events
        .send(StreamEvent::StreamCreated {
            stream_id: "impl_s2".to_string(),
            label: "Refactor".to_string(),
            stream_type: "implementation".to_string(),
            state: SessionState::Passive,
        })
        .expect("registry tracker must be subscribed");
    events
        .send(StreamEvent::StreamStatus {
            stream_id: "impl_s2".to_string(),
            status: StreamEventStatus::Failed {
                reason: "compile error".to_string(),
            },
            state: SessionState::Passive,
        })
        .expect("registry tracker must be subscribed");

    let mut client = connect_client(&url).await;
    await_lifecycle(&mut client, "impl_s2", "failed").await;
}

/// A `stream_status` for a stream whose `stream_created` was lost still
/// yields a best-effort registry entry (id as label, inferred type).
#[tokio::test]
async fn status_without_creation_registers_placeholder_entry() {
    let state = spawn_conversation_stream();
    let events = state.stream_event_sender();
    let url = start_test_server(state).await;
    let mut client = connect_client(&url).await;

    events
        .send(StreamEvent::StreamStatus {
            stream_id: "impl_orphan".to_string(),
            status: StreamEventStatus::Running,
            state: SessionState::Active,
        })
        .expect("registry tracker must be subscribed");
    await_lifecycle(&mut client, "impl_orphan", "running").await;

    send_text(&mut client, r#"{"type":"request_state"}"#).await;
    let snapshot = recv_state_snapshot(&mut client).await;
    assert_eq!(snapshot["streams"]["impl_orphan"]["label"], "impl_orphan");
    assert_eq!(
        snapshot["streams"]["impl_orphan"]["stream_type"],
        "implementation"
    );
}
