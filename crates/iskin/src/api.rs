//! WebSocket API transport — transcript-based protocol (2026-08-04).
//! Single `/ws` endpoint. No broadcast — transcript is on disk.
//! WebUI requests what it needs, when it needs it.

use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use std::ops::ControlFlow;
use tokio::sync::mpsc;
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeDir;

use iskin_core::orchestrator::OrchestratorComponents;
use iskin_types::InboundUserMessage;

const CHANNEL_BUFFER: usize = 256;

// ── Protocol types ──────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ClientEnvelope {
    Send {
        session_id: String,
        text: String,
    },
    #[serde(rename = "transcript")]
    Transcript {
        session_id: String,
        #[serde(default)]
        #[allow(dead_code)]
        limit: Option<usize>,
    },
    #[serde(rename = "sessions")]
    Sessions,
}

// ── AppState ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct AppState {
    inbound: mpsc::Sender<InboundUserMessage>,
}

// ── Spawn ───────────────────────────────────────────────────────────────────

pub fn spawn_orchestrated_stream(components: OrchestratorComponents) -> AppState {
    let (inbound_tx, inbound_rx) = mpsc::channel(CHANNEL_BUFFER);

    tokio::spawn(async move {
        use iskin_core::stage_machine::{Stage, StageMachine, StageResult};
        use iskin_core::stages::Stage0;
        use iskin_session::SessionRegistry;
        use std::sync::Arc;
        use tokio::sync::RwLock;

        let registry = Arc::new(RwLock::new(SessionRegistry::new()));
        let llm = components.llm_caller.clone();
        let prompt = iskin_prompts::STAGE_0_DIALOGUE_PROMPT.to_string().clone();

        let mut machine = StageMachine::Stage0(Stage0::new(
            prompt,
            registry,
            None,
            inbound_rx,
            tokio::sync::mpsc::channel::<iskin_types::OutboundAgentMessage>(1).0,
            llm,
        ));

        loop {
            let result = match &mut machine {
                StageMachine::Stage0(s) => s.tick().await,
                StageMachine::Stage1(s) => s.tick().await,
                StageMachine::Stage2(s) => s.tick().await,
                StageMachine::Stage3(s) => s.tick().await,
                StageMachine::Stage4(s) => s.tick().await,
                StageMachine::Stage5(s) => s.tick().await,
                StageMachine::Done => break,
            };

            match result {
                StageResult::Running => {
                    tokio::task::yield_now().await;
                }
                StageResult::Advance(n) => {
                    iskin_logger::log!(iskin_logger::Level::Info, "Stage advancing to {n}");
                    break;
                }
            }
        }

        iskin_logger::log!(iskin_logger::Level::Info, "Stage machine stopped");
    });

    AppState {
        inbound: inbound_tx,
    }
}

// ── Router ──────────────────────────────────────────────────────────────────

pub fn build_router(state: AppState) -> Router {
    let webui_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("webui");
    let webui_dist = webui_root.join("dist");
    let serve_dir = ServeDir::new(&webui_dist)
        .fallback(ServeDir::new(&webui_dist).append_index_html_on_directories(true));
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        .route("/ws", get(websocket_upgrade))
        .fallback_service(serve_dir)
        .layer(cors)
        .with_state(state)
}

async fn websocket_upgrade(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

// ── WS handler ──────────────────────────────────────────────────────────────

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    loop {
        match socket.recv().await {
            Some(Ok(frame)) => {
                if handle_client_frame(frame, &mut socket, &state)
                    .await
                    .is_break()
                {
                    return;
                }
            }
            Some(Err(e)) => {
                iskin_logger::log!(iskin_logger::Level::Error, "ws: {e}");
                return;
            }
            None => return,
        }
    }
}

async fn handle_client_frame(
    frame: WsMessage,
    socket: &mut WebSocket,
    state: &AppState,
) -> ControlFlow<()> {
    let text = match frame {
        WsMessage::Text(t) => t,
        WsMessage::Close(_) => return ControlFlow::Break(()),
        WsMessage::Binary(_) => {
            let err = serde_json::json!({"type":"error","text":"binary not supported"});
            return send_json(socket, &err).await;
        }
        WsMessage::Ping(_) | WsMessage::Pong(_) => return ControlFlow::Continue(()),
    };

    let envelope: ClientEnvelope = match serde_json::from_str(&text) {
        Ok(e) => e,
        Err(e) => {
            let err = serde_json::json!({"type":"error","text":format!("invalid: {e}")});
            return send_json(socket, &err).await;
        }
    };

    match envelope {
        ClientEnvelope::Send { session_id, text } => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                let err = serde_json::json!({"type":"error","text":"text must be non-empty"});
                return send_json(socket, &err).await;
            }
            let inbound = InboundUserMessage {
                id: format!("msg_{}", uuid::Uuid::new_v4()),
                session_id,
                text: trimmed.to_string(),
                timestamp: chrono::Utc::now(),
            };
            if state.inbound.send(inbound).await.is_err() {
                let err = serde_json::json!({"type":"error","text":"orchestrator offline"});
                return send_json(socket, &err).await;
            }
            // No response sent — transcript is on disk.
            // WebUI will poll transcript to see the response.
            ControlFlow::Continue(())
        }
        ClientEnvelope::Transcript {
            session_id,
            limit: _,
        } => {
            // Read transcript from disk.
            match load_transcript(&session_id).await {
                Ok(entries) => {
                    let frame = serde_json::json!({
                        "type": "transcript",
                        "session_id": session_id,
                        "entries": entries,
                    });
                    send_json(socket, &frame).await
                }
                Err(_) => {
                    let frame = serde_json::json!({
                        "type": "transcript",
                        "session_id": session_id,
                        "entries": [],
                    });
                    send_json(socket, &frame).await
                }
            }
        }
        ClientEnvelope::Sessions => {
            let sessions = list_sessions().await;
            let frame = serde_json::json!({ "type": "sessions", "sessions": sessions });
            send_json(socket, &frame).await
        }
    }
}

async fn send_json(socket: &mut WebSocket, value: &JsonValue) -> ControlFlow<()> {
    let json = value.to_string();
    match socket.send(WsMessage::Text(json.into())).await {
        Ok(()) => ControlFlow::Continue(()),
        Err(e) => {
            iskin_logger::log!(iskin_logger::Level::Warning, "ws send: {e}");
            ControlFlow::Break(())
        }
    }
}

// ── Transcript loading ──────────────────────────────────────────────────────

async fn load_transcript(session_id: &str) -> Result<Vec<JsonValue>, String> {
    let storage = match iskin_config::try_storage_path() {
        Some(p) => p.clone(),
        None => return Ok(vec![]),
    };
    let sessions_dir = storage.join("sessions");

    // For now, scan for the session directory.
    let session_dir = sessions_dir.join(session_id);
    if !session_dir.is_dir() {
        return Ok(vec![]);
    }

    let index_path = session_dir.join("index.json");
    let index_json = tokio::fs::read_to_string(&index_path)
        .await
        .map_err(|e| format!("index.json: {e}"))?;
    let index: JsonValue = serde_json::from_str(&index_json).map_err(|e| format!("parse: {e}"))?;

    let latest = index["latest"].as_str().ok_or("no latest")?;
    let transcript_path = session_dir.join(latest);
    let content = tokio::fs::read_to_string(&transcript_path)
        .await
        .map_err(|e| format!("read: {e}"))?;
    let parsed: JsonValue =
        serde_json::from_str(&content).map_err(|_| "invalid JSON".to_string())?;

    let messages: Vec<JsonValue> = parsed["messages"].as_array().cloned().unwrap_or_default();

    // Prepend system prompt as the first entry if present.
    let mut entries = Vec::with_capacity(messages.len() + 1);
    if let Some(sp) = index["system_prompt"].as_str() {
        if !sp.is_empty() {
            entries.push(serde_json::json!({
                "variant": { "type": "system", "text": sp },
                "ts": null,
            }));
        }
    }
    entries.extend(messages);

    Ok(entries)
}

async fn list_sessions() -> Vec<JsonValue> {
    let storage = match iskin_config::try_storage_path() {
        Some(p) => p.clone(),
        None => return vec![],
    };
    let sessions_dir = storage.join("sessions");
    let mut entries = match tokio::fs::read_dir(&sessions_dir).await {
        Ok(e) => e,
        Err(_) => return vec![],
    };

    let mut sessions = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let id = name.to_string_lossy().to_string();
        if id.starts_with('.') {
            continue;
        }
        // Try reading index.json for metadata.
        let kind = if entry.path().join("index.json").exists() {
            // Default label — UI will request transcript for details.
            "session"
        } else {
            "unknown"
        };
        sessions.push(serde_json::json!({ "id": id, "kind": kind, "label": id }));
    }
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "[api] list_sessions: {}",
        sessions.len()
    );
    sessions
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message as ClientFrame;
    use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

    type ClientSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
    const TIMEOUT: Duration = Duration::from_secs(5);

    fn test_state() -> AppState {
        let (inbound_tx, _) = mpsc::channel(1);
        AppState {
            inbound: inbound_tx,
        }
    }

    async fn start_server(state: AppState) -> String {
        let router = build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("ws://{addr}/ws")
    }

    async fn connect(url: &str) -> ClientSocket {
        let (socket, _) = connect_async(url).await.unwrap();
        socket
    }

    async fn send_text(s: &mut ClientSocket, payload: &str) {
        s.send(ClientFrame::text(payload)).await.unwrap();
    }

    async fn recv_json(s: &mut ClientSocket) -> JsonValue {
        loop {
            let frame = tokio::time::timeout(TIMEOUT, s.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let ClientFrame::Text(text) = frame {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn sessions_returns_list() {
        let url = start_server(test_state()).await;
        let mut client = connect(&url).await;

        send_text(&mut client, r#"{"type":"sessions"}"#).await;
        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "sessions");
    }

    #[tokio::test]
    async fn send_empty_text_returns_error() {
        let url = start_server(test_state()).await;
        let mut client = connect(&url).await;

        send_text(
            &mut client,
            r#"{"type":"send","session_id":"x","text":"  "}"#,
        )
        .await;
        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "error");
    }

    #[tokio::test]
    async fn invalid_json_returns_error() {
        let url = start_server(test_state()).await;
        let mut client = connect(&url).await;

        send_text(&mut client, "not json").await;
        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "error");
    }

    #[tokio::test]
    async fn transcript_request_returns_frame() {
        let url = start_server(test_state()).await;
        let mut client = connect(&url).await;

        send_text(&mut client, r#"{"type":"transcript","session_id":"test"}"#).await;
        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "transcript");
        assert_eq!(frame["session_id"], "test");
    }

    #[test]
    fn client_envelope_parses_send() {
        let e: ClientEnvelope =
            serde_json::from_str(r#"{"type":"send","session_id":"abc","text":"hi"}"#).unwrap();
        let ClientEnvelope::Send { session_id, text } = e else {
            panic!()
        };
        assert_eq!(session_id, "abc");
        assert_eq!(text, "hi");
    }

    #[test]
    fn client_envelope_parses_transcript() {
        let e: ClientEnvelope =
            serde_json::from_str(r#"{"type":"transcript","session_id":"abc","limit":50}"#).unwrap();
        let ClientEnvelope::Transcript { session_id, limit } = e else {
            panic!()
        };
        assert_eq!(session_id, "abc");
        assert_eq!(limit, Some(50));
    }

    #[test]
    fn client_envelope_parses_sessions() {
        let e: ClientEnvelope = serde_json::from_str(r#"{"type":"sessions"}"#).unwrap();
        assert!(matches!(e, ClientEnvelope::Sessions));
    }
}
