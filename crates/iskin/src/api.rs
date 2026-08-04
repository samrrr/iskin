//! WebSocket API transport — a single `/ws` endpoint.
//!
//! **Single source of truth:** the session transcript. Live chat and full
//! transcript are two views of the same data. Every frame carries
//! `session_id`. No separate HTTP transcript endpoint, no fire-and-forget
//! stream events.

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

// ── Protocol types ──────────────────────────────────────────────────────

/// A single entry in a session transcript — mirrors `MessageVariant`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub index: u64,
    pub ts: String,
    pub variant: TranscriptVariant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TranscriptVariant {
    #[serde(rename = "user")]
    User { text: String },
    #[serde(rename = "model")]
    Model {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
    },
    #[serde(rename = "thinking")]
    Thinking { text: String },
    #[serde(rename = "tool_call")]
    ToolCall {
        tool: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        arguments: Option<JsonValue>,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        ok: bool,
        output: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    #[serde(rename = "system")]
    System { text: String },
    #[serde(rename = "compaction")]
    Compaction { text: String },
}

/// Client → server envelope.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ClientEnvelope {
    Send {
        session_id: String,
        text: String,
    },
    #[serde(rename = "transcript")]
    TranscriptRequest {
        session_id: String,
        #[serde(default)]
        limit: Option<usize>,
    },
}

/// Every frame broadcast or sent carries a `session_id`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionFrame {
    session_id: String,
    #[serde(flatten)]
    payload: SessionPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum SessionPayload {
    #[serde(rename = "transcript")]
    Transcript {
        entries: Vec<TranscriptEntry>,
    },
    #[serde(rename = "transcript_entry")]
    TranscriptEntry(TranscriptEntry),
    #[serde(rename = "current_session")]
    CurrentSession,
    #[serde(rename = "stage")]
    Stage { stage: u8 },
    #[serde(rename = "error")]
    Error { text: String },
    #[serde(rename = "status")]
    Status { text: String },
}

impl SessionFrame {
    fn transcript(session_id: &str, entries: Vec<TranscriptEntry>) -> Self {
        Self {
            session_id: session_id.to_string(),
            payload: SessionPayload::Transcript { entries },
        }
    }

    fn transcript_entry(session_id: &str, entry: TranscriptEntry) -> Self {
        Self {
            session_id: session_id.to_string(),
            payload: SessionPayload::TranscriptEntry(entry),
        }
    }

    fn current_session(session_id: &str) -> Self {
        Self {
            session_id: session_id.to_string(),
            payload: SessionPayload::CurrentSession,
        }
    }

    fn stage(stage: u8) -> Self {
        Self {
            session_id: String::new(),
            payload: SessionPayload::Stage { stage },
        }
    }

    fn error(text: &str) -> Self {
        Self {
            session_id: String::new(),
            payload: SessionPayload::Error {
                text: text.to_string(),
            },
        }
    }

    fn status(text: &str) -> Self {
        Self {
            session_id: String::new(),
            payload: SessionPayload::Status {
                text: text.to_string(),
            },
        }
    }

    fn to_json(&self) -> String {
        serde_json::to_string(self).expect("SessionFrame serialization")
    }
}

// ── Application state ───────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct AppState {
    inbound: mpsc::Sender<InboundUserMessage>,
    /// Fan-out: transcript entries to every connected WS client.
    broadcast_tx: broadcast::Sender<SessionFrame>,
    /// Latest current session + stage, served on connect.
    state_registry: Arc<RwLock<CurrentState>>,
}

#[derive(Debug, Clone, Default)]
struct CurrentState {
    current_session: Option<String>,
    stage: u8,
}

/// Background task: receive orchestrator responses and broadcast.
async fn pump_orchestrator(
    mut outbound_rx: mpsc::Receiver<String>,
    broadcast_tx: broadcast::Sender<SessionFrame>,
) {
    while let Some(_text) = outbound_rx.recv().await {
        // Orchestrator responses are now transcript entries broadcast
        // directly by the session runtime. This channel is a legacy bridge
        // during the transition — will be removed when orchestrator emits
        // SessionFrame directly.
    }
}

impl AppState {
    pub async fn set_current_session(&self, session_id: &str) {
        let mut state = self.state_registry.write().await;
        state.current_session = Some(session_id.to_string());
        let _ = self
            .broadcast_tx
            .send(SessionFrame::current_session(session_id));
    }

    pub async fn set_stage(&self, stage: u8) {
        let mut state = self.state_registry.write().await;
        state.stage = stage;
        let _ = self.broadcast_tx.send(SessionFrame::stage(stage));
    }

    pub fn broadcast_entry(&self, session_id: &str, entry: TranscriptEntry) {
        let _ = self
            .broadcast_tx
            .send(SessionFrame::transcript_entry(session_id, entry));
    }
}

// ── Spawn ───────────────────────────────────────────────────────────────

fn spawn_state(components: OrchestratorComponents) -> AppState {
    let (inbound_tx, inbound_rx) = mpsc::channel::<InboundUserMessage>(CHANNEL_BUFFER);
    let (outbound_tx, outbound_rx) = mpsc::channel::<String>(CHANNEL_BUFFER);
    let (broadcast_tx, _initial_rx) = broadcast::channel::<SessionFrame>(BROADCAST_BUFFER);
    let state_registry = Arc::new(RwLock::new(CurrentState::default()));

    tokio::spawn(pump_orchestrator(outbound_rx, broadcast_tx.clone()));

    let app_state = AppState {
        inbound: inbound_tx,
        broadcast_tx,
        state_registry,
    };

    let state = app_state.clone();
    tokio::spawn(async move {
        let orchestrator =
            iskin_core::orchestrator::Orchestrator::new(components);
        if let Err(e) = orchestrator.run(inbound_rx, outbound_tx).await {
            iskin_logger::log!(iskin_logger::Level::Error, "orchestrator stopped: {e}");
        }
    });

    state
}

pub fn spawn_orchestrated_stream(components: OrchestratorComponents) -> AppState {
    spawn_state(components)
}

// ── Router ──────────────────────────────────────────────────────────────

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

// ── WS handler ──────────────────────────────────────────────────────────

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let mut broadcast_rx = state.broadcast_tx.subscribe();

    // Send initial state on connect.
    {
        let current = state.state_registry.read().await;
        if let Some(ref session_id) = current.current_session {
            send_json(
                &mut socket,
                &SessionFrame::current_session(session_id).to_json(),
            )
            .await;
        }
        if current.stage > 0 || current.current_session.is_some() {
            send_json(&mut socket, &SessionFrame::stage(current.stage).to_json()).await;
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
                    iskin_logger::log!(iskin_logger::Level::Error, "ws transport: {e}");
                    return;
                }
                None => return,
            },
            fanned = broadcast_rx.recv() => match fanned {
                Ok(frame) => {
                    if send_json(&mut socket, &frame.to_json()).await.is_break() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    iskin_logger::log!(iskin_logger::Level::Warning, "ws lagged: {n} skipped");
                    let _ = send_json(&mut socket, &SessionFrame::error("connection lagged — reconnect to resync").to_json()).await;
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
        WsMessage::Text(text) => text,
        WsMessage::Close(_) => return ControlFlow::Break(()),
        WsMessage::Binary(_) => {
            return send_json(
                socket,
                &SessionFrame::error("binary frames not supported").to_json(),
            )
            .await;
        }
        WsMessage::Ping(_) | WsMessage::Pong(_) => return ControlFlow::Continue(()),
    };

    let envelope: ClientEnvelope = match serde_json::from_str(&text) {
        Ok(e) => e,
        Err(e) => {
            return send_json(
                socket,
                &SessionFrame::error(&format!("invalid message: {e}")).to_json(),
            )
            .await;
        }
    };

    match envelope {
        ClientEnvelope::Send {
            session_id,
            text,
        } => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return send_json(
                    socket,
                    &SessionFrame::error("text must be non-empty").to_json(),
                )
                .await;
            }

            let inbound = InboundUserMessage {
                id: format!("msg_{}", uuid::Uuid::new_v4()),
                session_id: session_id.clone(),
                text: trimmed.to_string(),
                timestamp: chrono::Utc::now(),
            };
            if state.inbound.send(inbound).await.is_err() {
                return send_json(
                    socket,
                    &SessionFrame::error("orchestrator not receiving messages").to_json(),
                )
                .await;
            }
        ClientEnvelope::TranscriptRequest {
            session_id,
            limit,
        } => {
            // Transcript is fetched from session storage.
            // For now, return empty — will be wired when session
            // transcript broadcast is implemented.
            let _ = limit;
            send_json(
                socket,
                &SessionFrame::transcript(&session_id, vec![]).to_json(),
            )
            .await;
        }
    }

    ControlFlow::Continue(())
}

async fn send_json(socket: &mut WebSocket, json: &str) -> ControlFlow<()> {
    match socket.send(WsMessage::Text(json.into())).await {
        Ok(()) => ControlFlow::Continue(()),
        Err(e) => {
            iskin_logger::log!(iskin_logger::Level::Warning, "ws send failed: {e}");
            ControlFlow::Break(())
        }
    }
}

// ── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message as ClientFrame;
    use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

    type ClientSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

    const RECV_TIMEOUT: Duration = Duration::from_secs(5);

    async fn start_test_server(state: AppState) -> String {
        let router = build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        format!("ws://{addr}/ws")
    }

    async fn connect_client(url: &str) -> ClientSocket {
        let (socket, _) = connect_async(url).await.unwrap();
        socket
    }

    async fn send_text(socket: &mut ClientSocket, payload: &str) {
        socket
            .send(ClientFrame::text(payload.to_string()))
            .await
            .unwrap();
    }

    async fn recv_json(socket: &mut ClientSocket) -> JsonValue {
        loop {
            let frame = tokio::time::timeout(RECV_TIMEOUT, socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let ClientFrame::Text(text) = frame {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    // ── Serde tests ──────────────────────────────────────────────────

    #[test]
    fn transcript_entry_user_serializes() {
        let entry = TranscriptEntry {
            index: 1,
            ts: "2026-08-04T20:00:00Z".to_string(),
            variant: TranscriptVariant::User {
                text: "hello".to_string(),
            },
        };
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["variant"]["type"], "user");
        assert_eq!(json["variant"]["text"], "hello");
    }

    #[test]
    fn transcript_entry_model_serializes() {
        let entry = TranscriptEntry {
            index: 2,
            ts: "2026-08-04T20:00:01Z".to_string(),
            variant: TranscriptVariant::Model {
                text: "hi!".to_string(),
                reasoning_content: Some("thinking...".to_string()),
            },
        };
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["variant"]["type"], "model");
        assert_eq!(json["variant"]["reasoning_content"], "thinking...");
    }

    #[test]
    fn transcript_variant_model_without_reasoning() {
        let entry = TranscriptEntry {
            index: 3,
            ts: "".to_string(),
            variant: TranscriptVariant::Model {
                text: "ok".to_string(),
                reasoning_content: None,
            },
        };
        let json = serde_json::to_value(&entry).unwrap();
        assert!(
            json["variant"].get("reasoning_content").is_none(),
            "reasoning_content should be absent when null"
        );
    }

    #[test]
    fn session_frame_has_session_id() {
        let frame = SessionFrame::transcript_entry(
            "abc123",
            TranscriptEntry {
                index: 1,
                ts: "".to_string(),
                variant: TranscriptVariant::System {
                    text: "system".to_string(),
                },
            },
        );
        let json = serde_json::to_value(&frame).unwrap();
        assert_eq!(json["session_id"], "abc123");
    }

    #[test]
    fn client_envelope_parses_transcript_request() {
        let req: ClientEnvelope =
            serde_json::from_str(r#"{"type":"transcript","session_id":"abc","limit":50}"#)
                .unwrap();
        let ClientEnvelope::TranscriptRequest {
            session_id,
            limit,
        } = req
        else {
            panic!("expected transcript");
        };
        assert_eq!(session_id, "abc");
        assert_eq!(limit, Some(50));
    }

    // ── WS integration tests ─────────────────────────────────────────

    fn test_state() -> AppState {
        let (inbound_tx, _) = mpsc::channel(1);
        let (broadcast_tx, _) = broadcast::channel(16);
        AppState {
            inbound: inbound_tx,
            broadcast_tx,
            state_registry: Arc::new(RwLock::new(CurrentState::default())),
        }
    }

    #[tokio::test]
    async fn send_empty_text_returns_error() {
        let url = start_test_server(test_state()).await;
        let mut client = connect_client(&url).await;

        send_text(&mut client, r#"{"type":"send","text":"   "}"#).await;
        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "error");
    }

    #[tokio::test]
    async fn invalid_json_returns_error() {
        let url = start_test_server(test_state()).await;
        let mut client = connect_client(&url).await;

        send_text(&mut client, "not json").await;
        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "error");
    }

    #[tokio::test]
    async fn broadcast_reaches_all_clients() {
        let state = test_state();
        let url = start_test_server(state.clone()).await;
        let mut client_a = connect_client(&url).await;
        let mut client_b = connect_client(&url).await;

        state.broadcast_entry(
            "abc",
            TranscriptEntry {
                index: 1,
                ts: "".to_string(),
                variant: TranscriptVariant::Model {
                    text: "broadcast test".to_string(),
                    reasoning_content: None,
                },
            },
        );

        let frame_a = recv_json(&mut client_a).await;
        assert_eq!(frame_a["session_id"], "abc");
        assert_eq!(frame_a["type"], "transcript_entry");

        let frame_b = recv_json(&mut client_b).await;
        assert_eq!(frame_b["session_id"], "abc");
        assert_eq!(frame_b["type"], "transcript_entry");
    }

    #[tokio::test]
    async fn current_session_broadcast_on_change() {
        let state = test_state();
        let url = start_test_server(state.clone()).await;
        let mut client = connect_client(&url).await;

        state.set_current_session("dialog_01").await;

        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "current_session");
        assert_eq!(frame["session_id"], "dialog_01");
    }

    #[tokio::test]
    async fn stage_broadcast_on_change() {
        let state = test_state();
        let url = start_test_server(state.clone()).await;
        let mut client = connect_client(&url).await;

        state.set_stage(2).await;

        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "stage");
        assert_eq!(frame["stage"], 2);
    }

    #[tokio::test]
    async fn transcript_request_returns_session_frame() {
        let url = start_test_server(test_state()).await;
        let mut client = connect_client(&url).await;

        send_text(
            &mut client,
            r#"{"type":"transcript","session_id":"test","limit":10}"#,
        )
        .await;

        let frame = recv_json(&mut client).await;
        assert_eq!(frame["session_id"], "test");
        assert_eq!(frame["type"], "transcript");
        assert!(frame["entries"].as_array().unwrap().is_empty());
    }
}
