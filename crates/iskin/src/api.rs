//! WebSocket API transport -- transcript-based protocol (2026-08-04).
//! Single `/ws` endpoint. No broadcast -- transcript is on disk.
//! WebUI requests what it needs, when it needs it.

use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{header, HeaderValue};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use std::ops::ControlFlow;
use std::sync::Arc;
use tokio::sync::mpsc;
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeaderLayer;

use iskin_core::orchestrator::OrchestratorComponents;
use iskin_logger::ExpectLog;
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

#[must_use]
pub fn spawn_orchestrated_stream(components: OrchestratorComponents) -> AppState {
    let (inbound_tx, inbound_rx) = mpsc::channel(CHANNEL_BUFFER);

    tokio::spawn(async move {
        use iskin_core::stage_machine::{Stage, StageMachine, StageResult};
        use iskin_core::stages::{Stage0, Stage1, Stage2, Stage3, Stage4, Stage5};
        use tokio::sync::Mutex as TokioMutex;

        let llm = components.llm_caller.clone();
        let model = components.model.clone();
        let inbound = Arc::new(TokioMutex::new(inbound_rx));
        let outbound = tokio::sync::mpsc::channel::<iskin_types::OutboundAgentMessage>(1).0;

        let mut machine = StageMachine::Stage0(Stage0::new(
            iskin_prompts::STAGE_0_DIALOGUE_PROMPT.to_string(),
            iskin_session::SESSIONS.clone(),
            None,
            inbound.clone(),
            outbound.clone(),
            llm.clone(),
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
                    iskin_logger::log!(iskin_logger::Level::Info, "Stage {n} → advancing");
                    machine = match n {
                        1 => StageMachine::Stage1(Stage1::new(
                            llm.clone(),
                            model.clone(),
                            iskin_session::SESSIONS.clone(),
                            None,
                            inbound.clone(),
                            outbound.clone(),
                        )),
                        2 => StageMachine::Stage2(Stage2),
                        3 => StageMachine::Stage3(Stage3),
                        4 => StageMachine::Stage4(Stage4),
                        5 => StageMachine::Stage5(Stage5),
                        _ => {
                            iskin_logger::log!(
                                iskin_logger::Level::Warning,
                                "Stage {n}: no such stage, stopping"
                            );
                            break;
                        }
                    };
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
    let webui_dist = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect_log("CARGO_MANIFEST_DIR has no parent")
        .parent()
        .expect_log("workspace root has no parent")
        .join("webui")
        .join("dist");
    // Serve the self-contained bundle in webui/dist/, produced by
    // iskin_webui/build.rs: it runs `tsc`, content-hashes main.js/style.css,
    // and writes a dist/index.html that references the hashed assets. The
    // source webui/index.html still points at the un-hashed dist/main.js,
    // which build.rs renames away -- so serving webui/ would 404 on main.js.
    let serve_dir = ServeDir::new(&webui_dist)
        .fallback(ServeDir::new(&webui_dist).append_index_html_on_directories(true));
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);
    // Force revalidation on every static-file load, so a rebuilt dist/main.js
    // (and index.html) are picked up immediately instead of being served from
    // the browser cache indefinitely.
    let no_cache = SetResponseHeaderLayer::overriding(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );

    Router::new()
        .route("/ws", get(websocket_upgrade))
        .fallback_service(serve_dir)
        .layer(cors)
        .layer(no_cache)
        .with_state(state)
}

async fn websocket_upgrade(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

// ── WS handler ──────────────────────────────────────────────────────────────

async fn handle_socket(mut socket: WebSocket, state: AppState) {
    iskin_logger::log!(iskin_logger::Level::Debug, "[api] WS client connected");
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
        ClientEnvelope::Send {
            session_id,
            text: message_text,
        } => {
            let trimmed = message_text.trim();
            if trimmed.is_empty() {
                let err = serde_json::json!({"type":"error","text":"text must be non-empty"});
                return send_json(socket, &err).await;
            }
            iskin_logger::log!(
                iskin_logger::Level::Debug,
                "[api] send to session {}: {} chars",
                session_id,
                trimmed.len()
            );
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
            // No response sent -- transcript is on disk.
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
                    let payload = serde_json::json!({
                        "type": "transcript",
                        "session_id": session_id,
                        "entries": entries,
                    });
                    send_json(socket, &payload).await
                }
                Err(_) => {
                    let payload = serde_json::json!({
                        "type": "transcript",
                        "session_id": session_id,
                        "entries": [],
                    });
                    send_json(socket, &payload).await
                }
            }
        }
        ClientEnvelope::Sessions => {
            let sessions = list_sessions().await;
            let payload = serde_json::json!({ "type": "sessions", "sessions": sessions });
            send_json(socket, &payload).await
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
    use iskin_session::SessionId;
    let registry = &*iskin_session::SESSIONS;
    let sid = SessionId(session_id.to_string());
    let Some(session_ptr) = registry.get(&sid) else {
        return Ok(vec![]);
    };
    let session = session_ptr.read().await;

    let mut entries: Vec<JsonValue> = Vec::new();

    // System prompt as first entry.
    if !session.system_prompt.is_empty() {
        entries.push(serde_json::json!({
            "variant": { "type": "system", "text": session.resolved_system_prompt() },
            "ts": null,
        }));
    }

    // Messages from the in-memory transcript.
    for msg in &session.messages {
        entries.push(serde_json::json!(msg));
    }

    Ok(entries)
}

async fn list_sessions() -> Vec<JsonValue> {
    let registry = &*iskin_session::SESSIONS;
    let mut sessions = Vec::new();
    for id in registry.ids() {
        if let Some(ptr) = registry.get(&id) {
            let kind = ptr
                .try_read()
                .map(|s| s.kind.as_str().to_string())
                .unwrap_or_default();
            sessions.push(serde_json::json!({
                "id": id.0,
                "kind": kind,
                "label": id.0,
            }));
        }
    }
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
