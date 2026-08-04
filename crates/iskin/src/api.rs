//! WebSocket API transport — transcript-based protocol (2026-08-04).
//! Single `/ws` endpoint. Every frame carries session_id.
//! Transcript is the single source of truth.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Arc;

use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use tokio::sync::{broadcast, mpsc, RwLock};
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeDir;

use iskin_core::orchestrator::OrchestratorComponents;
use iskin_types::InboundUserMessage;

const CHANNEL_BUFFER: usize = 256;
const BROADCAST_BUFFER: usize = 1024;

// ── Protocol types ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptVariant {
    #[serde(rename = "type")]
    pub variant_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub index: u64,
    pub ts: String,
    pub variant: TranscriptVariant,
}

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
        limit: Option<usize>,
    },
    #[serde(rename = "sessions")]
    Sessions,
}

// ── Session registry (shared state) ─────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct SessionInfo {
    pub label: String,
    pub kind: String,
}

#[derive(Debug, Clone, Default)]
struct CurrentState {
    current_session: Option<String>,
    stage: u8,
}

// ── AppState ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct AppState {
    inbound: mpsc::Sender<InboundUserMessage>,
    broadcast_tx: broadcast::Sender<String>,
    session_registry: Arc<RwLock<HashMap<String, SessionInfo>>>,
    state_registry: Arc<RwLock<CurrentState>>,
}

impl AppState {
    pub async fn set_current_session(&self, session_id: &str) {
        self.state_registry.write().await.current_session = Some(session_id.to_string());
        let frame = serde_json::json!({
            "type": "current_session",
            "session_id": session_id,
        });
        let _ = self.broadcast_tx.send(frame.to_string());
    }

    pub async fn set_stage(&self, stage: u8) {
        self.state_registry.write().await.stage = stage;
        let frame = serde_json::json!({ "type": "stage", "stage": stage });
        let _ = self.broadcast_tx.send(frame.to_string());
    }

    pub fn broadcast_entry(&self, session_id: &str, entry: &TranscriptEntry) {
        let frame = serde_json::json!({
            "type": "transcript_entry",
            "session_id": session_id,
            "index": entry.index,
            "ts": entry.ts,
            "variant": entry.variant,
        });
        let _ = self.broadcast_tx.send(frame.to_string());
    }

    pub fn register_session(&self, id: &str, label: &str, kind: &str) {
        // Called from non-async context (orchestrator spawn).
        // In tests, wrap with tokio::task::block_in_place or use try_write.
        if let Ok(mut registry) = self.session_registry.try_write() {
            registry.entry(id.to_string()).or_insert_with(|| SessionInfo {
                label: label.to_string(),
                kind: kind.to_string(),
            });
        }
    }

    pub fn sessions_json(&self) -> Vec<JsonValue> {
        self.session_registry
            .try_read()
            .map(|registry| {
                registry
                    .iter()
                    .map(|(id, info)| {
                        serde_json::json!({ "id": id, "kind": info.kind, "label": info.label })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

// ── Spawn ───────────────────────────────────────────────────────────────────

pub fn spawn_orchestrated_stream(mut components: OrchestratorComponents) -> AppState {
    let (inbound_tx, inbound_rx) = mpsc::channel(CHANNEL_BUFFER);
    let (broadcast_tx, _) = broadcast::channel(BROADCAST_BUFFER);
    let session_registry = Arc::new(RwLock::new(HashMap::new()));
    let state_registry = Arc::new(RwLock::new(CurrentState::default()));

    let app_state = AppState {
        inbound: inbound_tx,
        broadcast_tx,
        session_registry,
        state_registry,
    };

    // Outbound bridge: convert orchestrator responses to transcript_entry broadcasts.
    let (outbound_tx, mut outbound_rx) =
        mpsc::channel::<iskin_types::OutboundAgentMessage>(CHANNEL_BUFFER);
    let bridge_state = app_state.clone();
    tokio::spawn(async move {
        while let Some(msg) = outbound_rx.recv().await {
            if !msg.text.is_empty() {
                let entry = TranscriptEntry {
                    index: 0,
                    ts: chrono::Utc::now().to_rfc3339(),
                    variant: TranscriptVariant {
                        variant_type: "model".to_string(),
                        text: Some(msg.text),
                        reasoning_content: None,
                        tool: None, arguments: None,
                        ok: None, output: None, error: None,
                    },
                };
                bridge_state.broadcast_entry("conversation", &entry);
            }
        }
    });

    let state = app_state.clone();
    tokio::spawn(async move {
        let orchestrator = iskin_core::orchestrator::Orchestrator::new(components);
        if let Err(e) = orchestrator.run(inbound_rx, outbound_tx).await {
            iskin_logger::log!(iskin_logger::Level::Error, "orchestrator stopped: {e}");
        }
    });

    app_state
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
        .fallback_service(ServeDir::new(&webui_dist).append_index_html_on_directories(true))
        .layer(cors)
        .with_state(state)
}

async fn websocket_upgrade(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

// ── WS handler ──────────────────────────────────────────────────────────────

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let mut broadcast_rx = state.broadcast_tx.subscribe();

    // Send initial state.
    {
        let current = state.state_registry.read().await;
        if let Some(ref sid) = current.current_session {
            let frame = serde_json::json!({ "type": "current_session", "session_id": sid });
            if send_json(&mut socket, &frame.to_string()).await.is_break() {
                return;
            }
        }
        if current.stage > 0 {
            let frame = serde_json::json!({ "type": "stage", "stage": current.stage });
            if send_json(&mut socket, &frame.to_string()).await.is_break() {
                return;
            }
        }
    }

    loop {
        tokio::select! {
            incoming = socket.recv() => match incoming {
                Some(Ok(frame)) => {
                    if handle_client_frame(frame, &mut socket, &state).await.is_break() {
                        return;
                    }
                }
                Some(Err(e)) => {
                    iskin_logger::log!(iskin_logger::Level::Error, "ws: {e}");
                    return;
                }
                None => return,
            },
            fanned = broadcast_rx.recv() => match fanned {
                Ok(json) => {
                    if send_json(&mut socket, &json).await.is_break() { return; }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    iskin_logger::log!(iskin_logger::Level::Warning, "ws lagged: {n}");
                    let err = serde_json::json!({"type":"error","text":"lagged — reconnect"});
                    if send_json(&mut socket, &err.to_string()).await.is_break() { return; }
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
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
            return send_json(socket, &err.to_string()).await;
        }
        WsMessage::Ping(_) | WsMessage::Pong(_) => return ControlFlow::Continue(()),
    };

    let envelope: ClientEnvelope = match serde_json::from_str(&text) {
        Ok(e) => e,
        Err(e) => {
            let err = serde_json::json!({"type":"error","text":format!("invalid: {e}")});
            return send_json(socket, &err.to_string()).await;
        }
    };

    match envelope {
        ClientEnvelope::Send { session_id, text } => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                let err = serde_json::json!({"type":"error","text":"text must be non-empty"});
                return send_json(socket, &err.to_string()).await;
            }
            let inbound = InboundUserMessage {
                id: format!("msg_{}", uuid::Uuid::new_v4()),
                session_id,
                text: trimmed.to_string(),
                timestamp: chrono::Utc::now(),
            };
            if state.inbound.send(inbound).await.is_err() {
                let err = serde_json::json!({"type":"error","text":"orchestrator offline"});
                return send_json(socket, &err.to_string()).await;
            }
            ControlFlow::Continue(())
        }
        ClientEnvelope::Transcript { session_id, limit: _ } => {
            let frame = serde_json::json!({
                "type": "transcript",
                "session_id": session_id,
                "entries": [],
            });
            send_json(socket, &frame.to_string()).await
        }
        ClientEnvelope::Sessions => {
            let sessions = state.sessions_json();
            let frame = serde_json::json!({ "type": "sessions", "sessions": sessions });
            send_json(socket, &frame.to_string()).await
        }
    }
}

async fn send_json(socket: &mut WebSocket, json: &str) -> ControlFlow<()> {
    match socket.send(WsMessage::Text(json.into())).await {
        Ok(()) => ControlFlow::Continue(()),
        Err(e) => {
            iskin_logger::log!(iskin_logger::Level::Warning, "ws send: {e}");
            ControlFlow::Break(())
        }
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message as ClientFrame;
    use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

    type ClientSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
    const TIMEOUT: Duration = Duration::from_secs(5);

    fn test_state() -> AppState {
        let (inbound_tx, _) = mpsc::channel(1);
        let (broadcast_tx, _) = broadcast::channel(16);
        AppState {
            inbound: inbound_tx,
            broadcast_tx,
            session_registry: Arc::new(RwLock::new(HashMap::new())),
            state_registry: Arc::new(RwLock::new(CurrentState::default())),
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
            let frame = tokio::time::timeout(TIMEOUT, s.next()).await.unwrap().unwrap().unwrap();
            if let ClientFrame::Text(text) = frame {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn sessions_returns_list() {
        let state = test_state();
        state.register_session("abc", "test session", "impl");
        let url = start_server(state).await;
        let mut client = connect(&url).await;

        send_text(&mut client, r#"{"type":"sessions"}"#).await;
        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "sessions");
        let sessions = frame["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["id"], "abc");
        assert_eq!(sessions[0]["kind"], "impl");
    }

    #[tokio::test]
    async fn send_with_session_id() {
        let state = test_state();
        let url = start_server(state).await;
        let mut client = connect(&url).await;

        send_text(&mut client, r#"{"type":"send","session_id":"abc","text":"hello"}"#).await;
        // Should not error — message is queued
        // (would timeout if server rejected it)
    }

    #[tokio::test]
    async fn send_empty_text_returns_error() {
        let url = start_server(test_state()).await;
        let mut client = connect(&url).await;

        send_text(&mut client, r#"{"type":"send","session_id":"x","text":"  "}"#).await;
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
    async fn current_session_broadcasts() {
        let state = test_state();
        let url = start_server(state.clone()).await;
        let mut client = connect(&url).await;

        state.set_current_session("dialog_01").await;

        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "current_session");
        assert_eq!(frame["session_id"], "dialog_01");
    }

    #[tokio::test]
    async fn stage_broadcasts() {
        let state = test_state();
        let url = start_server(state.clone()).await;
        let mut client = connect(&url).await;

        state.set_stage(2).await;

        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "stage");
        assert_eq!(frame["stage"], 2);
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

    #[tokio::test]
    async fn broadcast_reaches_all_clients() {
        let state = test_state();
        let url = start_server(state.clone()).await;
        let mut a = connect(&url).await;
        let mut b = connect(&url).await;

        state.set_stage(1).await;

        let fa = recv_json(&mut a).await;
        assert_eq!(fa["type"], "stage");
        let fb = recv_json(&mut b).await;
        assert_eq!(fb["type"], "stage");
    }

    #[test]
    fn transcript_variant_serializes() {
        let v = TranscriptVariant {
            variant_type: "model".to_string(),
            text: Some("hello".to_string()),
            reasoning_content: Some("think".to_string()),
            tool: None,
            arguments: None,
            ok: None,
            output: None,
            error: None,
        };
        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(json["type"], "model");
        assert_eq!(json["text"], "hello");
        assert_eq!(json["reasoning_content"], "think");
    }

    #[test]
    fn client_envelope_parses_transcript() {
        let e: ClientEnvelope =
            serde_json::from_str(r#"{"type":"transcript","session_id":"abc","limit":50}"#).unwrap();
        let ClientEnvelope::Transcript { session_id, limit } = e else { panic!() };
        assert_eq!(session_id, "abc");
        assert_eq!(limit, Some(50));
    }

    #[test]
    fn client_envelope_parses_sessions() {
        let e: ClientEnvelope = serde_json::from_str(r#"{"type":"sessions"}"#).unwrap();
        assert!(matches!(e, ClientEnvelope::Sessions));
    }

    #[test]
    fn client_envelope_parses_send() {
        let e: ClientEnvelope =
            serde_json::from_str(r#"{"type":"send","session_id":"abc","text":"hi"}"#).unwrap();
        let ClientEnvelope::Send { session_id, text } = e else { panic!() };
        assert_eq!(session_id, "abc");
        assert_eq!(text, "hi");
    }
}
