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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeaderLayer;

use iskin_core::orchestrator::OrchestratorComponents;
use iskin_core::stage_machine::StageMachine;
use iskin_core::stages::{Stage0, Stage1, Stage2, Stage3, Stage4, Stage5};
use iskin_logger::ExpectLog;
use iskin_session::{MessageVariant, SessionId, SessionRegistry};
use iskin_types::traits::LlmCaller;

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
    },
    #[serde(rename = "sessions")]
    Sessions,
    /// Full detail for one session: prompt, tools, counters. Answered on
    /// demand rather than folded into `sessions`, whose payload is polled
    /// every couple of seconds and must stay small.
    #[serde(rename = "session_info")]
    SessionInfo {
        session_id: String,
    },
    #[serde(rename = "stage")]
    Stage,
    #[serde(rename = "set_stage")]
    SetStage {
        stage: u8,
    },
}

// ── Stage switch (system-level) ────────────────────────────────────────────

/// Shared handle for the system-level stage switch. The stage-machine loop
/// owns one side (checks jump requests, reports the current stage); the
/// WebSocket handler owns the other (issues jump requests, reads the current
/// stage for the UI). Stages 0..=5.
#[derive(Clone)]
pub struct StageSwitch {
    current: Arc<AtomicU8>,
    jump: Arc<Mutex<Option<u8>>>,
}

impl StageSwitch {
    #[must_use]
    pub fn new() -> Self {
        Self {
            current: Arc::new(AtomicU8::new(0)),
            jump: Arc::new(Mutex::new(None)),
        }
    }

    /// The stage currently active in the machine (0..=5).
    #[must_use]
    pub fn current(&self) -> u8 {
        self.current.load(Ordering::SeqCst)
    }

    /// Request a jump to `target` (0..=5). Ignored when out of range.
    pub fn request_jump(&self, target: u8) {
        if target > 5 {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "stage switch: invalid target {target}"
            );
            return;
        }
        *self.jump.lock().expect_log("stage switch jump poisoned") = Some(target);
    }

    fn set_current(&self, n: u8) {
        self.current.store(n.min(5), Ordering::SeqCst);
    }

    fn take_jump(&self) -> Option<u8> {
        self.jump
            .lock()
            .expect_log("stage switch jump poisoned")
            .take()
    }
}

impl Default for StageSwitch {
    fn default() -> Self {
        Self::new()
    }
}

// ── AppState ────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct AppState {
    registry: Arc<SessionRegistry>,
    stage_switch: StageSwitch,
}

// ── Spawn ───────────────────────────────────────────────────────────────────

#[must_use]
pub fn spawn_orchestrated_stream(components: OrchestratorComponents) -> AppState {
    let registry = iskin_session::SESSIONS.clone();
    let app_registry = registry.clone();
    let switch = StageSwitch::new();
    let loop_switch = switch.clone();

    tokio::spawn(async move {
        use iskin_core::stage_machine::{Stage, StageResult};

        let llm = components.llm_caller.clone();
        let model = components.model.clone();
        let mut machine = build_stage(0, llm.clone(), &model, registry.clone());

        loop {
            // System-level jump takes priority (also restarts after Done).
            if let Some(target) = loop_switch.take_jump() {
                iskin_logger::log!(iskin_logger::Level::Info, "Stage switch → stage {target}");
                loop_switch.set_current(target);
                machine = build_stage(target, llm.clone(), &model, registry.clone());
                continue;
            }

            let result = match &mut machine {
                StageMachine::Stage0(s) => s.tick().await,
                StageMachine::Stage1(s) => s.tick().await,
                StageMachine::Stage2(s) => s.tick().await,
                StageMachine::Stage3(s) => s.tick().await,
                StageMachine::Stage4(s) => s.tick().await,
                StageMachine::Stage5(s) => s.tick().await,
                StageMachine::Done => {
                    // Pipeline finished — idle until a jump request arrives.
                    tokio::task::yield_now().await;
                    continue;
                }
            };

            match result {
                StageResult::Running => {
                    tokio::task::yield_now().await;
                }
                StageResult::Advance(n) => {
                    iskin_logger::log!(iskin_logger::Level::Info, "Stage {n} → advancing");
                    loop_switch.set_current(n);
                    machine = build_stage(n, llm.clone(), &model, registry.clone());
                }
            }
        }
    });

    AppState {
        registry: app_registry,
        stage_switch: switch,
    }
}

/// Build the stage-machine variant for stage `n` (0..=5; `Done` otherwise).
fn build_stage(
    n: u8,
    llm: Arc<dyn LlmCaller + Send + Sync>,
    model: &str,
    registry: Arc<SessionRegistry>,
) -> StageMachine {
    match n {
        0 => StageMachine::Stage0(Stage0::new(
            iskin_prompts::STAGE_0_DIALOGUE_PROMPT.to_string(),
            registry,
            None,
            llm,
        )),
        1 => StageMachine::Stage1(Stage1::new(llm, model.to_string(), registry, None)),
        2 => StageMachine::Stage2(Stage2::new(llm, registry, None)),
        3 => StageMachine::Stage3(Stage3::new(llm, registry, None)),
        4 => StageMachine::Stage4(Stage4::new(llm, registry, None)),
        5 => StageMachine::Stage5(Stage5::new(llm, registry, None)),
        _ => StageMachine::Done,
    }
}

// ── Router ──────────────────────────────────────────────────────────────────

/// Locate the Web UI bundle: `<directory of the running exe>/webui`.
///
/// `iskin_webui/build.rs` publishes it there, so the binary and its UI travel
/// together -- copy the exe plus the `webui` folder and it works anywhere. The
/// old scheme resolved `CARGO_MANIFEST_DIR` at compile time, which meant a
/// binary moved off the build machine served nothing but 404s.
///
/// Test binaries live one level deeper (`target/<profile>/deps/`), so the
/// parent directory is checked too.
fn webui_dir() -> PathBuf {
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            iskin_logger::log!(
                iskin_logger::Level::Error,
                "[api] cannot locate the running executable ({error}) -- the Web UI will not be served"
            );
            return PathBuf::from("webui");
        }
    };
    let exe_dir = exe.parent().unwrap_or(Path::new("."));

    let candidates = [exe_dir.join("webui"), exe_dir.join("..").join("webui")];
    for candidate in &candidates {
        if candidate.join("index.html").is_file() {
            return candidate.clone();
        }
    }

    iskin_logger::log!(
        iskin_logger::Level::Error,
        "[api] Web UI bundle not found next to the executable ({}) -- \
         rebuild, or copy the `webui` folder alongside the binary",
        candidates[0].display()
    );
    candidates[0].clone()
}

pub fn build_router(state: AppState) -> Router {
    // Serve the bundle published by iskin_webui/build.rs: it runs `tsc`,
    // content-hashes main.js/style.css and writes an index.html that references
    // the hashed names.
    let webui_dist = webui_dir();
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
            // Deliver directly to the session's inbox (self-contained session).
            match state.registry.get(&SessionId(session_id.clone())) {
                Some(ptr) => {
                    ptr.read().await.send_message(MessageVariant::User {
                        text: trimmed.to_string(),
                    });
                }
                None => {
                    let err = serde_json::json!({"type":"error","text":"no such session"});
                    return send_json(socket, &err).await;
                }
            }
            // No response sent -- transcript is on disk.
            // WebUI will poll transcript to see the response.
            ControlFlow::Continue(())
        }
        ClientEnvelope::Transcript { session_id } => {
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
        ClientEnvelope::SessionInfo { session_id } => {
            let payload = match session_info(&session_id).await {
                Some(info) => serde_json::json!({
                    "type": "session_info",
                    "session_id": session_id,
                    "info": info,
                }),
                None => serde_json::json!({
                    "type": "session_info",
                    "session_id": session_id,
                    "info": JsonValue::Null,
                }),
            };
            send_json(socket, &payload).await
        }
        ClientEnvelope::Stage => {
            let payload =
                serde_json::json!({ "type": "stage", "stage": state.stage_switch.current() });
            send_json(socket, &payload).await
        }
        ClientEnvelope::SetStage { stage } => {
            if stage > 5 {
                let err = serde_json::json!({ "type": "error", "text": format!("invalid stage {stage} (0-5)") });
                return send_json(socket, &err).await;
            }
            state.stage_switch.request_jump(stage);
            let payload = serde_json::json!({ "type": "stage", "stage": stage });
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

/// Everything the operator needs about one session, for the Info tab.
///
/// The system prompt is the *resolved* one -- placeholders substituted -- so
/// what the tab shows is what the model was actually given. Uses a blocking
/// read: unlike the polled session list, this answers a deliberate click, and
/// silently reporting nothing because a worker held the lock would be worse
/// than waiting a moment.
async fn session_info(session_id: &str) -> Option<JsonValue> {
    let registry = &*iskin_session::SESSIONS;
    let ptr = registry.get(&SessionId(session_id.to_string()))?;
    let session = ptr.read().await;
    Some(serde_json::json!({
        "id": session.id.0,
        "kind": session.kind.as_str(),
        "mode": match session.mode {
            iskin_session::SessionMode::Dialogue => "dialogue",
            iskin_session::SessionMode::Internal => "internal",
        },
        "state": match session.state() {
            iskin_types::SessionState::Running => "running",
            iskin_types::SessionState::Idle => "idle",
        },
        "tools": session.tool_names(),
        "system_prompt": session.resolved_system_prompt(),
        "message_count": session.len(),
        "token_estimate": session.messages_token_estimate(),
        "compaction_count": session.compaction_count,
        "transcript_file_index": session.transcript_file_index,
        "pinned_data_count": session.pinned_data.len(),
    }))
}

async fn list_sessions() -> Vec<JsonValue> {
    let registry = &*iskin_session::SESSIONS;
    let mut sessions = Vec::new();
    // Registry ids come out of a HashMap in arbitrary order. Sort them so the
    // Web UI list -- and the session it auto-selects -- is stable across polls.
    let mut ids = registry.ids();
    ids.sort_by(|a, b| a.0.cmp(&b.0));
    for id in ids {
        if let Some(ptr) = registry.get(&id) {
            // One guard for every field: a second try_read could observe a
            // different state, and a busy session would report neither.
            let (kind, mode, tools, state) = match ptr.try_read() {
                Ok(s) => (
                    s.kind.as_str().to_string(),
                    Some(s.mode),
                    s.tool_names(),
                    Some(s.state()),
                ),
                Err(_) => (String::new(), None, Vec::new(), None),
            };
            sessions.push(serde_json::json!({
                "id": id.0,
                "kind": kind,
                "label": id.0,
                "tools": tools,
                "mode": mode.map(|m| match m {
                    iskin_session::SessionMode::Dialogue => "dialogue",
                    iskin_session::SessionMode::Internal => "internal",
                }),
                "state": state.map(|s| match s {
                    iskin_types::SessionState::Running => "running",
                    iskin_types::SessionState::Idle => "idle",
                }),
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
        AppState {
            registry: iskin_session::SESSIONS.clone(),
            stage_switch: StageSwitch::new(),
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
    async fn session_info_reports_prompt_and_tools() {
        let registry = iskin_session::SESSIONS.clone();
        let mut session = iskin_session::Session::new(
            iskin_session::SessionId("info-probe".into()),
            iskin_session::SessionKind::new(iskin_session::SessionKind::CONVERSATION),
            iskin_types::SessionState::Idle,
            iskin_session::SessionMode::Dialogue,
        );
        session.system_prompt = "probe prompt".to_string();
        registry.insert(session);

        let url = start_server(test_state()).await;
        let mut client = connect(&url).await;

        send_text(
            &mut client,
            r#"{"type":"session_info","session_id":"info-probe"}"#,
        )
        .await;
        let frame = recv_json(&mut client).await;

        assert_eq!(frame["type"], "session_info");
        assert_eq!(frame["session_id"], "info-probe");
        let info = &frame["info"];
        assert_eq!(info["id"], "info-probe");
        assert_eq!(info["mode"], "dialogue");
        assert_eq!(info["state"], "idle");
        assert_eq!(info["system_prompt"], "probe prompt");
        // A data-only session has no tool registry -- the field must still be
        // an empty array, not absent, or the UI has to special-case it.
        assert!(info["tools"].is_array(), "tools: {}", info["tools"]);
        assert!(info["message_count"].is_u64());
        assert!(info["token_estimate"].is_u64());

        registry.remove(&iskin_session::SessionId("info-probe".into()));
    }

    #[tokio::test]
    async fn session_info_for_unknown_session_is_null() {
        let url = start_server(test_state()).await;
        let mut client = connect(&url).await;

        send_text(
            &mut client,
            r#"{"type":"session_info","session_id":"nope"}"#,
        )
        .await;
        let frame = recv_json(&mut client).await;

        assert_eq!(frame["type"], "session_info");
        assert!(
            frame["info"].is_null(),
            "a missing session must answer with null, not an empty object: {}",
            frame["info"]
        );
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
            serde_json::from_str(r#"{"type":"transcript","session_id":"abc"}"#).unwrap();
        let ClientEnvelope::Transcript { session_id } = e else {
            panic!()
        };
        assert_eq!(session_id, "abc");
    }

    #[test]
    fn client_envelope_parses_sessions() {
        let e: ClientEnvelope = serde_json::from_str(r#"{"type":"sessions"}"#).unwrap();
        assert!(matches!(e, ClientEnvelope::Sessions));
    }

    #[test]
    fn client_envelope_parses_session_info() {
        let e: ClientEnvelope =
            serde_json::from_str(r#"{"type":"session_info","session_id":"abc"}"#).unwrap();
        let ClientEnvelope::SessionInfo { session_id } = e else {
            panic!("expected SessionInfo")
        };
        assert_eq!(session_id, "abc");
    }
}
