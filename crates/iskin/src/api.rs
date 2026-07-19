//! WebSocket API transport — a single `/ws` endpoint speaking the JSON
//! envelope protocol from `docs/design/interface.md`.
//!
//! One persistent connection handles both directions. The client sends
//! `{ "type": "send", "text": "..." }` and `{ "type": "history", "limit": N }`
//! envelopes; the server answers with `{ "type": "message" | "history" |
//! "error", ... }`. The `status` envelope from the spec is not emitted in
//! M2.2 — nothing produces streaming status yet (P3).
//!
//! Boundary with the core (unchanged from M2.2's first draft):
//! ```text
//! WS layer ──tokio::sync::mpsc::Sender<InboundUserMessage>──▶ Conversation stream
//! WS layer ◀─tokio::sync::mpsc::Receiver<OutboundAgentMessage>── Conversation stream
//! ```
//!
//! M2.3b wires the server to [`spawn_conversation_stream`]: a Conversation
//! stream task consumes inbound user messages and answers each one over the
//! outbound channel. The stream is a plain acknowledging loop for now — LLM
//! intent decomposition and forwarding to the main session arrive in M2.6.
//!
//! Fan-out: every stored message (user sends and agent responses) is pushed
//! to all connected clients through a `tokio::sync::broadcast` channel, so
//! multiple open chats stay in sync without polling.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, get_service};
use axum::Router;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use tokio::sync::{broadcast, mpsc, Mutex, RwLock};
use tower_http::services::ServeDir;
use uuid::Uuid;

use iskin_core::orchestrator::OrchestratorComponents;
use iskin_types::{InboundUserMessage, OutboundAgentMessage, StreamEvent, StreamEventStatus};

/// Maximum number of pending inbound messages before backpressure kicks in.
const CHANNEL_BUFFER: usize = 256;

/// Capacity of the fan-out channel; slow clients past this lag get an error.
/// Sized generously (M-state-sync) so bursts of stream events under load
/// are less likely to be dropped for lagging subscribers.
const BROADCAST_BUFFER: usize = 1024;

/// How many messages a history request returns when `limit` is omitted.
const DEFAULT_HISTORY_LIMIT: usize = 20;

/// Prefix of outbound response ids, per `docs/design/api-contract.md`.
#[allow(dead_code)]
const RESPONSE_ID_PREFIX: &str = "resp_";

// ── Protocol types ──────────────────────────────────────────────────────

/// Author of a chat message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    User,
    Iskin,
}

/// A chat message in the in-memory store, exactly as WS clients see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Sequential id, 1-based. Monotonic because M2.2 never removes messages.
    pub id: u64,
    pub text: String,
    pub role: MessageRole,
    /// Unix timestamp in seconds.
    pub ts: u64,
}

/// Client → server envelope:
/// `{ "type": "send" | "history" | "request_state", ... }`.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ClientEnvelope {
    Send {
        text: String,
    },
    History {
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Ask the server for the current lifecycle state of every stream.
    /// Sent by clients right after (re)connecting: `stream_created` /
    /// `stream_status` broadcasts have no backlog, so a snapshot is the
    /// only way to recover state produced before the connection existed.
    #[serde(rename = "request_state")]
    RequestState,
}

/// Server → client envelope:
/// `{ "type": "message" | "history" | "error" | "state_snapshot", ... }`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ServerEnvelope {
    Message(ChatMessage),
    History {
        messages: Vec<ChatMessage>,
    },
    Error {
        text: String,
    },
    /// Answer to a `request_state` envelope: the current lifecycle of
    /// every known stream, keyed by stream id.
    #[serde(rename = "state_snapshot")]
    StateSnapshot {
        streams: HashMap<String, StreamState>,
    },
}

// ── Stream registry (M-state-sync) ──────────────────────────────────────

/// Current lifecycle state of one stream, as reported in `state_snapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamState {
    pub label: String,
    /// "conversation" | "main_session" | "implementation".
    pub stream_type: String,
    /// "pending" | "created" | "running" | "completed" | "failed" |
    /// "escalated".
    pub lifecycle: String,
}

/// Shared registry of every stream's latest lifecycle. Written by the
/// registry tracker task (from broadcast stream events), read by WS
/// handlers answering `request_state`.
pub type StreamRegistry = Arc<RwLock<HashMap<String, StreamState>>>;

/// Map a broadcast status payload to the registry's lifecycle string.
fn lifecycle_of(status: &StreamEventStatus) -> &'static str {
    match status {
        StreamEventStatus::Created => "created",
        StreamEventStatus::Running => "running",
        StreamEventStatus::Waiting => "waiting",
        StreamEventStatus::Completed { .. } => "completed",
        StreamEventStatus::Failed { .. } => "failed",
        StreamEventStatus::Escalated { .. } => "escalated",
    }
}

/// Background task: mirror stream lifecycle broadcasts into the registry
/// so late-connecting clients can request a `state_snapshot`.
async fn track_stream_registry(
    mut stream_event_rx: broadcast::Receiver<StreamEvent>,
    registry: StreamRegistry,
) {
    loop {
        match stream_event_rx.recv().await {
            Ok(StreamEvent::StreamCreated {
                stream_id,
                label,
                stream_type,
                state: _,
            }) => {
                let mut streams = registry.write().await;
                streams.insert(
                    stream_id,
                    StreamState {
                        label,
                        stream_type,
                        lifecycle: "created".to_string(),
                    },
                );
            }
            Ok(StreamEvent::StreamStatus {
                stream_id,
                status,
                state: _,
            }) => {
                let mut streams = registry.write().await;
                let lifecycle = lifecycle_of(&status).to_string();
                streams
                    .entry(stream_id.clone())
                    .and_modify(|state| state.lifecycle = lifecycle.clone())
                    .or_insert_with(|| StreamState {
                        // Status for a stream we never saw created — the
                        // creation event was emitted before this task ran
                        // (should not happen) or was lost to lag. Register
                        // a best-effort placeholder so the snapshot still
                        // reflects the lifecycle.
                        label: stream_id.clone(),
                        stream_type: infer_stream_type(&stream_id).to_string(),
                        lifecycle,
                    });
            }
            // Thinking/action frames carry no lifecycle information.
            Ok(StreamEvent::Thinking { .. }) | Ok(StreamEvent::Action { .. }) => {}
            Err(broadcast::error::RecvError::Lagged(skipped_count)) => {
                // Lifecycle updates are idempotent per stream; after lag
                // the next status event repairs the entry. Log and go on.
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "stream registry: lagged, {skipped_count} event(s) skipped"
                );
            }
            Err(broadcast::error::RecvError::Closed) => {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "stream registry: stream event channel closed; tracker stopping"
                );
                return;
            }
        }
    }
}

/// Guess a stream's type from its id, mirroring the Web UI's fallback.
fn infer_stream_type(stream_id: &str) -> &'static str {
    if stream_id.starts_with("impl_") {
        "implementation"
    } else if stream_id == "main" {
        "main_session"
    } else if stream_id == "conversation" {
        "conversation"
    } else {
        "stream"
    }
}

/// Registry pre-seeded with the two long-lived streams. Their
/// `stream_created` events fire at orchestrator start — before any client
/// connects — so the snapshot must know them even if every broadcast so
/// far was missed.
fn seeded_registry() -> StreamRegistry {
    let mut streams = HashMap::new();
    streams.insert(
        "conversation".to_string(),
        StreamState {
            label: "User Conversation".to_string(),
            stream_type: "conversation".to_string(),
            lifecycle: "pending".to_string(),
        },
    );
    streams.insert(
        "main".to_string(),
        StreamState {
            label: "Main Session".to_string(),
            stream_type: "main_session".to_string(),
            lifecycle: "pending".to_string(),
        },
    );
    Arc::new(RwLock::new(streams))
}

// ── Application state ───────────────────────────────────────────────────

/// Shared state extracted by the WS handler.
#[derive(Debug, Clone)]
pub struct AppState {
    /// Sends user messages to the orchestrator (or echo placeholder).
    inbound: mpsc::Sender<InboundUserMessage>,
    /// Ordered log of all messages since server start (in-memory for M2.2).
    /// `tokio::sync::Mutex` because the lock is held across `.await` points.
    store: Arc<Mutex<Vec<ChatMessage>>>,
    /// Fan-out of new messages to every connected WS client.
    broadcast_tx: broadcast::Sender<ChatMessage>,
    /// Fan-out of live stream lifecycle/thinking events (Web UI). Events
    /// are fire-and-forget: clients that connect later miss earlier ones
    /// and recover via `request_state` → `state_snapshot`.
    stream_event_tx: broadcast::Sender<StreamEvent>,
    /// Latest lifecycle per stream, served to `request_state` envelopes.
    stream_registry: StreamRegistry,
    /// Data directory for reading transcripts. Captured at server start so
    /// handlers don't depend on the global Mutex (test-isolation safe).
    data_dir: Option<PathBuf>,
}

impl AppState {
    /// Sender half of the stream-event fan-out. Exposed so integration
    /// tests (and future in-process producers) can inject lifecycle events.
    /// Unused by the binary itself, hence the allow.
    #[allow(dead_code)]
    pub fn stream_event_sender(&self) -> broadcast::Sender<StreamEvent> {
        self.stream_event_tx.clone()
    }
}

/// Append a message to the store, assigning the next sequential id.
async fn append_message(
    store: &Mutex<Vec<ChatMessage>>,
    text: String,
    role: MessageRole,
) -> ChatMessage {
    let mut messages = store.lock().await;
    let message = ChatMessage {
        id: messages.len() as u64 + 1,
        text,
        role,
        ts: current_unix_seconds(),
    };
    messages.push(message.clone());
    message
}

/// Snapshot of the last `limit` messages, oldest first.
async fn history_snapshot(store: &Mutex<Vec<ChatMessage>>, limit: usize) -> Vec<ChatMessage> {
    let messages = store.lock().await;
    let start = messages.len().saturating_sub(limit);
    messages[start..].to_vec()
}

/// Current wall-clock time as Unix seconds for the protocol `ts` field.
fn current_unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock is set before the Unix epoch")
        .as_secs()
}

// ── Background tasks ────────────────────────────────────────────────────

/// Background task: receive orchestrator responses, record them in the
/// store, and fan them out to all connected WS clients.
async fn pump_outbound(
    mut outbound_rx: mpsc::Receiver<OutboundAgentMessage>,
    store: Arc<Mutex<Vec<ChatMessage>>>,
    broadcast_tx: broadcast::Sender<ChatMessage>,
) {
    while let Some(outbound) = outbound_rx.recv().await {
        let message = append_message(&store, outbound.text, MessageRole::Iskin).await;
        // Err means no client is currently connected. Not a failure: the
        // message is already in the store for later history requests.
        let _ = broadcast_tx.send(message);
    }
    iskin_logger::log!(
        iskin_logger::Level::Warning,
        "outbound pump task: outbound_rx closed unexpectedly; \
         no further agent messages will be delivered"
    );
}

/// Test-only responder retained from M2.2: echoes every inbound message
/// back as an outbound response. The WS handler tests use it to exercise
/// the transport without depending on Conversation-stream response text.
#[cfg(test)]
async fn run_echo_responder(
    mut inbound_rx: mpsc::Receiver<InboundUserMessage>,
    outbound_tx: mpsc::Sender<OutboundAgentMessage>,
) {
    while let Some(inbound) = inbound_rx.recv().await {
        let response = OutboundAgentMessage {
            id: format!("{RESPONSE_ID_PREFIX}{}", Uuid::new_v4()),
            text: format!("echo: {}", inbound.text),
            timestamp: Utc::now(),
        };
        if outbound_tx.send(response).await.is_err() {
            eprintln!(
                "echo responder: outbound channel closed while sending; \
                 stopping responder (no consumers left)"
            );
            break;
        }
    }
    eprintln!(
        "echo responder: inbound_rx closed; \
         no further user messages will be processed"
    );
}

/// Conversation stream (M2.3b): consumes [`InboundUserMessage`]s and answers
/// each one with exactly one [`OutboundAgentMessage`] (`resp_<uuid>`, per
/// `docs/design/api-contract.md`). The response is a plain acknowledgement —
/// LLM intent decomposition and forwarding to the main session arrive
/// in M2.6.
/// Loops until either channel closes, logging the cause on exit (TR2).
#[allow(dead_code)]
async fn run_conversation_stream(
    mut inbound_rx: mpsc::Receiver<InboundUserMessage>,
    outbound_tx: mpsc::Sender<OutboundAgentMessage>,
) {
    while let Some(inbound) = inbound_rx.recv().await {
        let response = OutboundAgentMessage {
            id: format!("{RESPONSE_ID_PREFIX}{}", Uuid::new_v4()),
            text: format!("Received: {}", inbound.text),
            timestamp: Utc::now(),
        };
        if outbound_tx.send(response).await.is_err() {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "conversation stream: outbound channel closed while responding to \
                 message '{}'; shutting down (no consumers left)",
                inbound.id
            );
            return;
        }
    }
    iskin_logger::log!(
        iskin_logger::Level::Warning,
        "conversation stream: inbound channel closed; shutting down"
    );
}

/// Wire the channel pairs shared by every responder, spawn the responder +
/// outbound pump tasks, and return the `AppState` for `build_router`. The
/// spawned tasks run for the lifetime of the server.
fn spawn_state_with_responder<ResponderFuture>(
    responder: impl FnOnce(
        mpsc::Receiver<InboundUserMessage>,
        mpsc::Sender<OutboundAgentMessage>,
        broadcast::Sender<StreamEvent>,
    ) -> ResponderFuture,
) -> AppState
where
    ResponderFuture: std::future::Future<Output = ()> + Send + 'static,
{
    let (inbound_tx, inbound_rx) = mpsc::channel::<InboundUserMessage>(CHANNEL_BUFFER);
    let (outbound_tx, outbound_rx) = mpsc::channel::<OutboundAgentMessage>(CHANNEL_BUFFER);
    let (broadcast_tx, _initial_rx) = broadcast::channel::<ChatMessage>(BROADCAST_BUFFER);
    let (stream_event_tx, _initial_stream_rx) = broadcast::channel::<StreamEvent>(BROADCAST_BUFFER);
    let store = Arc::new(Mutex::new(Vec::new()));
    let stream_registry = seeded_registry();

    // Subscribe BEFORE the responder task starts so no lifecycle event can
    // slip past the registry tracker.
    tokio::spawn(track_stream_registry(
        stream_event_tx.subscribe(),
        Arc::clone(&stream_registry),
    ));
    tokio::spawn(responder(inbound_rx, outbound_tx, stream_event_tx.clone()));
    tokio::spawn(pump_outbound(
        outbound_rx,
        Arc::clone(&store),
        broadcast_tx.clone(),
    ));

    AppState {
        inbound: inbound_tx,
        store,
        broadcast_tx,
        stream_event_tx,
        stream_registry,
        data_dir: iskin_config::try_paths().map(|p| p.data_dir),
    }
}

/// Spawn the Conversation stream + outbound pump tasks and return the
/// `AppState` for `build_router`. This is the production wiring used by the
/// server mode of the binary (M2.3b).
#[allow(dead_code)]
pub fn spawn_conversation_stream() -> AppState {
    spawn_state_with_responder(|inbound_rx, outbound_tx, _stream_events| {
        run_conversation_stream(inbound_rx, outbound_tx)
    })
}

/// Test-only counterpart of [`spawn_conversation_stream`] wired to the echo
/// responder, kept for WS handler tests.
#[cfg(test)]
pub fn spawn_echo_placeholder() -> AppState {
    spawn_state_with_responder(|inbound_rx, outbound_tx, _stream_events| {
        run_echo_responder(inbound_rx, outbound_tx)
    })
}

// ── Orchestrated stream (M2) ────────────────────────────────────────────

/// Spawn the full M2 orchestrated pipeline (Conversation → Decomposer →
/// MainSession → Planner → Implementation) and return the `AppState` for `build_router`.
///
/// This replaces [`spawn_conversation_stream`] as the production wiring —
/// the simple echo loop is kept only for tests.
pub fn spawn_orchestrated_stream(mut components: OrchestratorComponents) -> AppState {
    spawn_state_with_responder(|inbound_rx, outbound_tx, stream_events| async move {
        components.stream_event_tx = Some(stream_events);
        let orchestrator = iskin_core::orchestrator::Orchestrator::new(components);
        if let Err(e) = orchestrator.run(inbound_rx, outbound_tx).await {
            iskin_logger::log!(iskin_logger::Level::Error, "orchestrator stopped: {e}");
        }
    })
}

// ── Router / WS handler ─────────────────────────────────────────────────

/// Build the axum `Router` with the `/ws` endpoint and static file serving
/// for the Web UI (`webui/` directory). The Web UI is a single-page app;
/// requests to unknown paths fall back to `index.html`.
pub fn build_router(state: AppState) -> Router {
    // Determine webui path relative to Cargo workspace root.
    let webui_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("webui");

    let serve_dir = ServeDir::new(&webui_root)
        .fallback(ServeDir::new(&webui_root).append_index_html_on_directories(true));

    Router::new()
        .route("/ws", get(websocket_upgrade))
        .route(
            "/api/stream/{stream_id}/transcript",
            get(transcript_handler),
        )
        .fallback_service(get_service(serve_dir))
        .with_state(state)
}

/// `GET /ws` — upgrade the HTTP connection to a WebSocket.
async fn websocket_upgrade(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

/// `GET /api/stream/{stream_id}/transcript` — return the full transcript
/// JSON for a session (Conversation, Main, or Implementation).
///
/// Reads from `data/sessions/{stream_id}/` (M3 session format):
/// - `index.json` points to the latest `transcript-NNN.jsonl`
/// - Each line in the JSONL file is a `Message` serialised as JSON
/// - Pinned context comes from `index.json`'s `pinned_data`
///
/// Returns `{"messages":[],"pinned":[],"goal":""}` when the session
/// directory doesn't exist or has no transcript yet.
///
/// Legacy fallback: if the sessions path doesn't exist, falls back to
/// `data/transcripts/{stream_id}/transcript.json` (old M2 format).
async fn transcript_handler(
    Path(stream_id): Path<String>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let data_dir = match &state.data_dir {
        Some(dir) => dir.clone(),
        None => {
            return Json(serde_json::json!({
                "messages": [],
                "pinned": [],
                "goal": ""
            }));
        }
    };

    let session_dir = data_dir.join("sessions").join(&stream_id);

    // Try new session format first.
    if session_dir.is_dir() {
        match load_transcript_from_session(&session_dir).await {
            Ok(response) => return Json(response),
            Err(_) => {
                // Fall through to legacy fallback.
            }
        }
    }

    // Legacy fallback: old `data/transcripts/{stream_id}/transcript.json`.
    let legacy_path = data_dir
        .join("transcripts")
        .join(&stream_id)
        .join("transcript.json");

    match tokio::fs::read_to_string(&legacy_path).await {
        Ok(content) => {
            let parsed: JsonValue = serde_json::from_str(&content).unwrap_or_else(|_| {
                serde_json::json!({
                    "messages": [],
                    "pinned": [],
                    "goal": ""
                })
            });
            let mut result = parsed.as_object().cloned().unwrap_or_default();

            // Convert old entries → messages with variant wrapper.
            if let Some(entries) = result.remove("entries") {
                let messages: Vec<JsonValue> = entries
                    .as_array()
                    .unwrap_or(&vec![])
                    .iter()
                    .map(|entry| {
                        let role = entry["role"].as_str().unwrap_or("");
                        let vtype = match role {
                            "System" => "system",
                            "User" => "user",
                            "Model" => "model",
                            "Thinking" => "thinking",
                            "Tool" => "tool",
                            _ => "system",
                        };
                        serde_json::json!({
                            "index": entry.get("timestamp").and_then(|v| v.as_u64()).unwrap_or(0),
                            "ts": "",
                            "variant": {
                                "type": vtype,
                                "text": entry["content"]
                            }
                        })
                    })
                    .collect();
                result.insert("messages".to_string(), serde_json::Value::Array(messages));
            }

            // Convert old pinned entries with variant wrapper.
            if let Some(pinned) = result.remove("pinned") {
                let pinned_msgs: Vec<JsonValue> = pinned
                    .as_array()
                    .unwrap_or(&vec![])
                    .iter()
                    .map(|entry| {
                        serde_json::json!({
                            "index": 0,
                            "ts": "",
                            "variant": {
                                "type": "system",
                                "text": entry["content"]
                            }
                        })
                    })
                    .collect();
                result.insert("pinned".to_string(), serde_json::Value::Array(pinned_msgs));
            }

            Json(serde_json::Value::Object(result))
        }
        Err(_) => Json(serde_json::json!({
            "messages": [],
            "pinned": [],
            "goal": ""
        })),
    }
}

/// Load transcript messages and pinned data from an M3 session directory.
async fn load_transcript_from_session(session_dir: &std::path::Path) -> Result<JsonValue, String> {
    // Read index.json to find the latest transcript file and pinned data.
    let index_path = session_dir.join("index.json");
    let index_json = tokio::fs::read_to_string(&index_path)
        .await
        .map_err(|e| format!("failed to read index.json: {e}"))?;

    let index: serde_json::Value = serde_json::from_str(&index_json)
        .map_err(|e| format!("failed to parse index.json: {e}"))?;

    let latest = index["latest"]
        .as_str()
        .ok_or("index.json missing 'latest' field")?;
    let goal = index["system_prompt"].as_str().unwrap_or("");

    // Extract pinned_data from index.json.
    let pinned_data = index
        .get("pinned_data")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|pd| {
                    serde_json::json!({
                        "index": 0,
                        "ts": "",
                        "variant": {
                            "type": "system",
                            "text": pd["content"].as_str().unwrap_or("")
                        }
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    // Read the latest transcript JSONL file.
    let transcript_path = session_dir.join(latest);
    let content = tokio::fs::read_to_string(&transcript_path)
        .await
        .map_err(|e| format!("failed to read transcript: {e}"))?;

    let mut messages: Vec<serde_json::Value> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) {
            messages.push(msg);
        }
    }

    Ok(serde_json::json!({
        "messages": messages,
        "pinned": pinned_data,
        "goal": goal
    }))
}

/// Per-connection loop: multiplex client frames and broadcast fan-out over
/// one socket. Runs until the client disconnects or the transport fails.
async fn handle_socket(mut socket: WebSocket, state: AppState) {
    let mut broadcast_rx = state.broadcast_tx.subscribe();
    let mut stream_event_rx = state.stream_event_tx.subscribe();
    loop {
        tokio::select! {
            incoming = socket.recv() => match incoming {
                Some(Ok(frame)) => {
                    if handle_client_frame(frame, &mut socket, &state).await.is_break() {
                        return;
                    }
                }
                Some(Err(transport_error)) => {
                    iskin_logger::log!(
                        iskin_logger::Level::Error,
                        "ws handler: transport error, closing connection: {transport_error}"
                    );
                    return;
                }
                // Client disconnected.
                None => return,
            },
            stream_event = stream_event_rx.recv() => match stream_event {
                Ok(event) => {
                    if send_stream_event(&mut socket, &event).await.is_break() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped_count)) => {
                    // Stream events are best-effort telemetry — losing some
                    // under load is acceptable; log and keep the connection.
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "ws handler: stream events lagged, {skipped_count} skipped"
                    );
                }
                Err(broadcast::error::RecvError::Closed) => {
                    // Unreachable while `state` holds the sender, but never
                    // exit silently (TR2).
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "ws handler: stream event channel closed"
                    );
                    return;
                }
            },
            fanned_out = broadcast_rx.recv() => match fanned_out {
                Ok(message) => {
                    if send_or_break(&mut socket, &ServerEnvelope::Message(message)).await.is_break() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped_count)) => {
                    let text = format!(
                        "connection lagged, {skipped_count} message(s) skipped; \
                         send a history request to resync"
                    );
                    iskin_logger::log!(iskin_logger::Level::Warning, "ws handler: {text}");
                    if send_or_break(&mut socket, &ServerEnvelope::Error { text }).await.is_break() {
                        return;
                    }
                }
                // Unreachable while this handler holds a broadcast sender
                // clone in `state`, but never exit silently (TR2).
                Err(broadcast::error::RecvError::Closed) => {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "ws handler: broadcast channel closed; closing connection"
                    );
                    let _ = send_envelope(&mut socket, &ServerEnvelope::Error {
                        text: "internal: message delivery stopped".to_string(),
                    })
                    .await;
                    return;
                }
            },
        }
    }
}

/// Handle one frame from the client. `Break` means close the connection.
async fn handle_client_frame(
    frame: WsMessage,
    socket: &mut WebSocket,
    state: &AppState,
) -> ControlFlow<()> {
    let text = match frame {
        WsMessage::Text(text) => text,
        WsMessage::Close(_) => return ControlFlow::Break(()),
        WsMessage::Binary(_) => {
            return send_or_break(
                socket,
                &ServerEnvelope::Error {
                    text: "binary frames are not supported; send JSON text frames".to_string(),
                },
            )
            .await;
        }
        // axum answers pings automatically; nothing to do for pongs either.
        WsMessage::Ping(_) | WsMessage::Pong(_) => return ControlFlow::Continue(()),
    };

    let envelope: ClientEnvelope = match serde_json::from_str(text.as_str()) {
        Ok(envelope) => envelope,
        Err(parse_error) => {
            return send_or_break(
                socket,
                &ServerEnvelope::Error {
                    text: format!("invalid message: {parse_error}"),
                },
            )
            .await;
        }
    };

    match envelope {
        ClientEnvelope::Send { text } => handle_send(text, socket, state).await,
        ClientEnvelope::History { limit } => {
            let messages =
                history_snapshot(&state.store, limit.unwrap_or(DEFAULT_HISTORY_LIMIT)).await;
            send_or_break(socket, &ServerEnvelope::History { messages }).await
        }
        ClientEnvelope::RequestState => {
            let streams = state.stream_registry.read().await.clone();
            send_or_break(socket, &ServerEnvelope::StateSnapshot { streams }).await
        }
    }
}

/// Handle a `send` envelope: validate, store, fan out, forward to the
/// orchestrator.
async fn handle_send(text: String, socket: &mut WebSocket, state: &AppState) -> ControlFlow<()> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return send_or_break(
            socket,
            &ServerEnvelope::Error {
                text: "text must be non-empty after trimming".to_string(),
            },
        )
        .await;
    }

    let user_message = append_message(&state.store, trimmed.to_string(), MessageRole::User).await;

    // Fan the user message out to every client (including this one) so all
    // open chats render it. Cannot fail: this connection is subscribed.
    if state.broadcast_tx.send(user_message).is_err() {
        iskin_logger::log!(
            iskin_logger::Level::Error,
            "ws handler: broadcast send failed with a live subscriber (unexpected)"
        );
    }

    let inbound = InboundUserMessage {
        id: format!("msg_{}", Uuid::new_v4()),
        text: trimmed.to_string(),
        timestamp: Utc::now(),
    };
    if let Err(send_error) = state.inbound.send(inbound).await {
        iskin_logger::log!(
            iskin_logger::Level::Error,
            "ws handler: inbound channel to orchestrator closed: {send_error}"
        );
        return send_or_break(
            socket,
            &ServerEnvelope::Error {
                text: "internal: orchestrator is not receiving messages".to_string(),
            },
        )
        .await;
    }
    ControlFlow::Continue(())
}

/// Send an envelope; a transport failure means the connection is dead, so
/// signal the caller to stop the handler loop.
async fn send_or_break(socket: &mut WebSocket, envelope: &ServerEnvelope) -> ControlFlow<()> {
    match send_envelope(socket, envelope).await {
        Ok(()) => ControlFlow::Continue(()),
        Err(_) => ControlFlow::Break(()),
    }
}

/// Serialize a stream event and send it as one text frame. Stream events
/// carry their own `type` tag (`stream_created`, `stream_status`,
/// `thinking`, `action`) — clients that don't know these types ignore them.
async fn send_stream_event(socket: &mut WebSocket, event: &StreamEvent) -> ControlFlow<()> {
    let json = serde_json::to_string(event)
        .expect("StreamEvent contains only strings and integers; serialization cannot fail");
    match socket.send(WsMessage::Text(json.into())).await {
        Ok(()) => ControlFlow::Continue(()),
        Err(send_error) => {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "ws handler: failed to send stream event to client: {send_error}"
            );
            ControlFlow::Break(())
        }
    }
}

/// Serialize an envelope and send it as one text frame. Logs on failure.
async fn send_envelope(socket: &mut WebSocket, envelope: &ServerEnvelope) -> Result<(), ()> {
    let json = serde_json::to_string(envelope)
        .expect("ServerEnvelope contains only strings and integers; serialization cannot fail");
    socket
        .send(WsMessage::Text(json.into()))
        .await
        .map_err(|send_error| {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "ws handler: failed to send frame to client: {send_error}"
            );
        })
}

// ── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::Message as ClientFrame;
    use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

    type ClientSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

    const RECV_TIMEOUT: Duration = Duration::from_secs(5);

    /// Start a full server (given state + WS router) on an ephemeral port
    /// and return its `ws://` URL.
    async fn start_test_server(state: AppState) -> String {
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

    /// Receive the next text frame and parse it as a server envelope.
    async fn recv_envelope(socket: &mut ClientSocket) -> ServerEnvelope {
        loop {
            let frame = tokio::time::timeout(RECV_TIMEOUT, socket.next())
                .await
                .expect("timed out waiting for a server frame")
                .expect("connection closed while waiting for a frame")
                .expect("ws transport error");
            if let ClientFrame::Text(text) = frame {
                return serde_json::from_str(text.as_str())
                    .expect("server sent invalid envelope JSON");
            }
        }
    }

    /// Receive the next envelope and unwrap it as a chat message.
    async fn recv_message(socket: &mut ClientSocket) -> ChatMessage {
        let envelope = recv_envelope(socket).await;
        let ServerEnvelope::Message(message) = envelope else {
            panic!("expected message envelope, got {envelope:?}");
        };
        message
    }

    // ── Serde shape tests (type 1) ─────────────────────────────────────

    #[test]
    fn server_message_envelope_serializes_flat() {
        let envelope = ServerEnvelope::Message(ChatMessage {
            id: 3,
            text: "hi".to_string(),
            role: MessageRole::Iskin,
            ts: 1234567,
        });
        let json: serde_json::Value = serde_json::to_value(&envelope).unwrap();
        assert_eq!(json["type"], "message");
        assert_eq!(json["id"], 3);
        assert_eq!(json["text"], "hi");
        assert_eq!(json["role"], "iskin");
        assert_eq!(json["ts"], 1234567);
    }

    #[test]
    fn client_envelope_parses_send_and_history() {
        let send: ClientEnvelope = serde_json::from_str(r#"{"type":"send","text":"hi"}"#).unwrap();
        let ClientEnvelope::Send { text } = send else {
            panic!("expected send variant");
        };
        assert_eq!(text, "hi");

        let with_limit: ClientEnvelope =
            serde_json::from_str(r#"{"type":"history","limit":5}"#).unwrap();
        let ClientEnvelope::History { limit } = with_limit else {
            panic!("expected history variant");
        };
        assert_eq!(limit, Some(5));

        let without_limit: ClientEnvelope = serde_json::from_str(r#"{"type":"history"}"#).unwrap();
        let ClientEnvelope::History { limit } = without_limit else {
            panic!("expected history variant");
        };
        assert_eq!(limit, None);
    }

    #[test]
    fn unknown_client_envelope_type_is_rejected() {
        let result = serde_json::from_str::<ClientEnvelope>(r#"{"type":"bogus"}"#);
        assert!(result.is_err());
    }

    #[test]
    fn client_envelope_parses_request_state() {
        let parsed: ClientEnvelope = serde_json::from_str(r#"{"type":"request_state"}"#).unwrap();
        assert!(matches!(parsed, ClientEnvelope::RequestState));
    }

    #[test]
    fn state_snapshot_envelope_serializes_streams_by_id() {
        let mut streams = HashMap::new();
        streams.insert(
            "impl_s1".to_string(),
            StreamState {
                label: "Write main.rs".to_string(),
                stream_type: "implementation".to_string(),
                lifecycle: "running".to_string(),
            },
        );
        let envelope = ServerEnvelope::StateSnapshot { streams };
        let json: serde_json::Value = serde_json::to_value(&envelope).unwrap();
        assert_eq!(json["type"], "state_snapshot");
        assert_eq!(json["streams"]["impl_s1"]["label"], "Write main.rs");
        assert_eq!(json["streams"]["impl_s1"]["stream_type"], "implementation");
        assert_eq!(json["streams"]["impl_s1"]["lifecycle"], "running");
    }

    // ── WS integration tests (type 2 — echo placeholder, no LLM) ──────

    #[tokio::test]
    async fn send_roundtrips_user_and_echo_messages() {
        let url = start_test_server(spawn_echo_placeholder()).await;
        let mut client = connect_client(&url).await;

        send_text(&mut client, r#"{"type":"send","text":"hello ws"}"#).await;

        let user_message = recv_message(&mut client).await;
        assert_eq!(user_message.role, MessageRole::User);
        assert_eq!(user_message.text, "hello ws");
        assert_eq!(user_message.id, 1);
        assert!(user_message.ts > 0);

        let echo_message = recv_message(&mut client).await;
        assert_eq!(echo_message.role, MessageRole::Iskin);
        assert_eq!(echo_message.text, "echo: hello ws");
        assert_eq!(echo_message.id, 2);
    }

    #[tokio::test]
    async fn history_returns_last_messages_in_order() {
        let url = start_test_server(spawn_echo_placeholder()).await;
        let mut client = connect_client(&url).await;

        for text in ["first", "second"] {
            send_text(
                &mut client,
                &format!(r#"{{"type":"send","text":"{text}"}}"#),
            )
            .await;
            // Consume the user message and the echo before the next send so
            // the store order is deterministic.
            recv_message(&mut client).await;
            recv_message(&mut client).await;
        }

        send_text(&mut client, r#"{"type":"history","limit":2}"#).await;
        let envelope = recv_envelope(&mut client).await;
        let ServerEnvelope::History { messages } = envelope else {
            panic!("expected history envelope, got {envelope:?}");
        };
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].id, 3);
        assert_eq!(messages[0].text, "second");
        assert_eq!(messages[0].role, MessageRole::User);
        assert_eq!(messages[1].id, 4);
        assert_eq!(messages[1].text, "echo: second");
        assert_eq!(messages[1].role, MessageRole::Iskin);
    }

    #[tokio::test]
    async fn history_without_limit_defaults_to_recent_messages() {
        let url = start_test_server(spawn_echo_placeholder()).await;
        let mut client = connect_client(&url).await;

        send_text(&mut client, r#"{"type":"send","text":"only one"}"#).await;
        recv_message(&mut client).await;
        recv_message(&mut client).await;

        send_text(&mut client, r#"{"type":"history"}"#).await;
        let envelope = recv_envelope(&mut client).await;
        let ServerEnvelope::History { messages } = envelope else {
            panic!("expected history envelope, got {envelope:?}");
        };
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text, "only one");
        assert_eq!(messages[1].text, "echo: only one");
    }

    #[tokio::test]
    async fn empty_send_text_returns_error_and_keeps_connection() {
        let url = start_test_server(spawn_echo_placeholder()).await;
        let mut client = connect_client(&url).await;

        send_text(&mut client, r#"{"type":"send","text":"   \t "}"#).await;
        let envelope = recv_envelope(&mut client).await;
        let ServerEnvelope::Error { text } = envelope else {
            panic!("expected error envelope, got {envelope:?}");
        };
        assert!(!text.is_empty());

        // Connection must stay usable after an error (TR2 — no silent close).
        send_text(&mut client, r#"{"type":"history"}"#).await;
        let envelope = recv_envelope(&mut client).await;
        let ServerEnvelope::History { messages } = envelope else {
            panic!("expected history envelope, got {envelope:?}");
        };
        assert!(messages.is_empty());
    }

    #[tokio::test]
    async fn invalid_json_returns_error_envelope() {
        let url = start_test_server(spawn_echo_placeholder()).await;
        let mut client = connect_client(&url).await;

        send_text(&mut client, "not json").await;
        let envelope = recv_envelope(&mut client).await;
        let ServerEnvelope::Error { text } = envelope else {
            panic!("expected error envelope, got {envelope:?}");
        };
        assert!(text.contains("invalid message"));
    }

    #[tokio::test]
    async fn binary_frame_returns_error_envelope() {
        let url = start_test_server(spawn_echo_placeholder()).await;
        let mut client = connect_client(&url).await;

        client
            .send(ClientFrame::binary(vec![1_u8, 2, 3]))
            .await
            .expect("ws send failed");
        let envelope = recv_envelope(&mut client).await;
        let ServerEnvelope::Error { text } = envelope else {
            panic!("expected error envelope, got {envelope:?}");
        };
        assert!(text.contains("binary"));
    }

    #[tokio::test]
    async fn broadcast_reaches_all_connected_clients() {
        let url = start_test_server(spawn_echo_placeholder()).await;
        let mut sender_client = connect_client(&url).await;
        let mut observer_client = connect_client(&url).await;

        // A history round-trip proves the observer's server-side handler
        // (and its broadcast subscription) is live before the send happens.
        send_text(&mut observer_client, r#"{"type":"history"}"#).await;
        let envelope = recv_envelope(&mut observer_client).await;
        let ServerEnvelope::History { messages } = envelope else {
            panic!("expected history envelope, got {envelope:?}");
        };
        assert!(messages.is_empty());

        send_text(
            &mut sender_client,
            r#"{"type":"send","text":"to everyone"}"#,
        )
        .await;

        // The observer sees both the user message and the echo response.
        let user_message = recv_message(&mut observer_client).await;
        assert_eq!(user_message.role, MessageRole::User);
        assert_eq!(user_message.text, "to everyone");

        let echo_message = recv_message(&mut observer_client).await;
        assert_eq!(echo_message.role, MessageRole::Iskin);
        assert_eq!(echo_message.text, "echo: to everyone");

        // The sender sees the same pair.
        let user_message = recv_message(&mut sender_client).await;
        assert_eq!(user_message.text, "to everyone");
        let echo_message = recv_message(&mut sender_client).await;
        assert_eq!(echo_message.text, "echo: to everyone");
    }

    // ── Stream event fan-out tests (M-thinking) ───────────────────────

    /// Receive the next text frame and parse it as raw JSON (for frames
    /// outside the `ServerEnvelope` vocabulary, e.g. stream events).
    async fn recv_json(socket: &mut ClientSocket) -> serde_json::Value {
        loop {
            let frame = tokio::time::timeout(RECV_TIMEOUT, socket.next())
                .await
                .expect("timed out waiting for a server frame")
                .expect("connection closed while waiting for a frame")
                .expect("ws transport error");
            if let ClientFrame::Text(text) = frame {
                return serde_json::from_str(text.as_str())
                    .expect("server sent invalid JSON frame");
            }
        }
    }

    #[tokio::test]
    async fn stream_events_are_fanned_out_to_ws_clients() {
        let state = spawn_echo_placeholder();
        let stream_event_tx = state.stream_event_tx.clone();
        let url = start_test_server(state).await;
        let mut client = connect_client(&url).await;

        // A history round-trip proves the connection's server-side handler
        // (and its stream-event subscription) is live.
        send_text(&mut client, r#"{"type":"history"}"#).await;
        let envelope = recv_envelope(&mut client).await;
        assert!(matches!(envelope, ServerEnvelope::History { .. }));

        stream_event_tx
            .send(StreamEvent::StreamCreated {
                stream_id: "impl_s1".to_string(),
                label: "Write main.rs".to_string(),
                stream_type: "implementation".to_string(),
                state: iskin_types::SessionState::Passive,
            })
            .expect("subscriber must be live");

        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "stream_created");
        assert_eq!(frame["stream_id"], "impl_s1");
        assert_eq!(frame["stream_type"], "implementation");

        stream_event_tx
            .send(StreamEvent::Thinking {
                stream_id: "impl_s1".to_string(),
                content: "I should create a test".to_string(),
                step: Some(1),
                state: iskin_types::SessionState::Active,
            })
            .expect("subscriber must be live");

        let frame = recv_json(&mut client).await;
        assert_eq!(frame["type"], "thinking");
        assert_eq!(frame["content"], "I should create a test");
        assert_eq!(frame["step"], 1);
    }

    #[tokio::test]
    async fn chat_protocol_still_works_alongside_stream_events() {
        // Backward compat (Part E): a client speaking only the old chat
        // protocol keeps working — stream events are additional frames it
        // may ignore.
        let state = spawn_echo_placeholder();
        let stream_event_tx = state.stream_event_tx.clone();
        let url = start_test_server(state).await;
        let mut client = connect_client(&url).await;

        stream_event_tx
            .send(StreamEvent::StreamStatus {
                stream_id: "main".to_string(),
                status: iskin_types::StreamEventStatus::Running,
                state: iskin_types::SessionState::Active,
            })
            .ok();

        send_text(&mut client, r#"{"type":"send","text":"hello"}"#).await;

        // Skip any interleaved stream-event frames; the chat messages must
        // still arrive in order.
        let mut chat_messages = Vec::new();
        while chat_messages.len() < 2 {
            let frame = recv_json(&mut client).await;
            if frame["type"] == "message" {
                chat_messages.push(frame);
            }
        }
        assert_eq!(chat_messages[0]["role"], "user");
        assert_eq!(chat_messages[0]["text"], "hello");
        assert_eq!(chat_messages[1]["role"], "iskin");
        assert_eq!(chat_messages[1]["text"], "echo: hello");
    }

    // ── Conversation stream tests (type 2 — M2.3b wiring, no LLM) ─────

    #[tokio::test]
    async fn conversation_stream_roundtrips_through_channels() {
        let (inbound_tx, inbound_rx) = mpsc::channel::<InboundUserMessage>(CHANNEL_BUFFER);
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<OutboundAgentMessage>(CHANNEL_BUFFER);
        tokio::spawn(run_conversation_stream(inbound_rx, outbound_tx));

        let inbound = InboundUserMessage {
            id: format!("msg_{}", Uuid::new_v4()),
            text: "ping".to_string(),
            timestamp: Utc::now(),
        };
        inbound_tx
            .send(inbound)
            .await
            .expect("conversation stream must accept inbound messages");

        let response = tokio::time::timeout(RECV_TIMEOUT, outbound_rx.recv())
            .await
            .expect("timed out waiting for a conversation stream response")
            .expect("outbound channel closed before a response arrived");
        assert!(
            response.id.starts_with(RESPONSE_ID_PREFIX),
            "response id must follow the resp_<uuid> contract, got: {}",
            response.id
        );
        assert_eq!(response.text, "Received: ping");

        // Closing the inbound channel must shut the stream down, which in
        // turn closes the outbound channel — no trailing messages.
        drop(inbound_tx);
        let trailing = tokio::time::timeout(RECV_TIMEOUT, outbound_rx.recv())
            .await
            .expect("outbound channel must close after the inbound sender is dropped");
        assert!(
            trailing.is_none(),
            "no extra outbound messages expected, got: {trailing:?}"
        );
    }

    #[tokio::test]
    async fn conversation_stream_serves_ws_roundtrip() {
        let url = start_test_server(spawn_conversation_stream()).await;
        let mut client = connect_client(&url).await;

        send_text(&mut client, r#"{"type":"send","text":"hello core"}"#).await;

        let user_message = recv_message(&mut client).await;
        assert_eq!(user_message.role, MessageRole::User);
        assert_eq!(user_message.text, "hello core");

        let response_message = recv_message(&mut client).await;
        assert_eq!(response_message.role, MessageRole::Iskin);
        assert_eq!(response_message.text, "Received: hello core");
    }

    // ── Transcript endpoint tests ────────────────────────────────────

    /// Helper: issue an HTTP GET against the axum server (only for
    /// endpoints served over HTTP, not WS). Strips the `/ws` suffix from
    /// the WS URL so routes resolve correctly.
    async fn http_get(url: &str, path: &str) -> reqwest::Response {
        let http_url = url.replace("ws://", "http://");
        let base = http_url.strip_suffix("/ws").unwrap_or(&http_url);
        reqwest::get(format!("{base}{path}"))
            .await
            .expect("HTTP request failed")
    }

    #[tokio::test]
    async fn transcript_endpoint_returns_empty_for_nonexistent_stream() {
        let url = start_test_server(spawn_conversation_stream()).await;
        let resp = http_get(&url, "/api/stream/nonexistent/transcript").await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["messages"].as_array().unwrap().len(), 0);
        assert_eq!(body["pinned"].as_array().unwrap().len(), 0);
        assert_eq!(body["goal"], "");
    }

    #[tokio::test]
    async fn transcript_endpoint_returns_transcript_from_session_format() {
        // Setup paths so the handler can find session files on disk (M3 format).
        let tmp = tempfile::TempDir::new().expect("temp dir");
        let config_dir = tmp.path().to_path_buf();
        let data_dir = config_dir.join("data");
        let session_dir = data_dir.join("sessions").join("test_session");
        std::fs::create_dir_all(&session_dir).unwrap();

        // Write index.json.
        let index_json = serde_json::json!({
            "kind": "implementation",
            "state": "active",
            "system_prompt": "GOAL: Fix the build",
            "latest": "transcript-000.jsonl",
            "pinned_data": [
                {
                    "kind": "instruction",
                    "content": "Always use cargo fmt before committing"
                }
            ],
            "compaction_count": 0
        });
        std::fs::write(
            session_dir.join("index.json"),
            serde_json::to_string_pretty(&index_json).unwrap(),
        )
        .unwrap();

        // Write transcript-000.jsonl — one Message per line.
        let messages = vec![
            serde_json::json!({
                "index": 0,
                "ts": "2026-07-19T07:00:00Z",
                "variant": {
                    "type": "model",
                    "text": "I will read Cargo.toml"
                }
            }),
            serde_json::json!({
                "index": 1,
                "ts": "2026-07-19T07:00:01Z",
                "variant": {
                    "type": "tool",
                    "text": "[dependencies]\niskin_core = \"0.1.0\""
                }
            }),
        ];
        let jsonl = messages
            .iter()
            .map(|m| serde_json::to_string(m).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(session_dir.join("transcript-000.jsonl"), &jsonl).unwrap();

        // Initialize iskin_config with the temp paths.
        iskin_config::force_init_paths(iskin_types::config::WorkspacePaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            project_dir: config_dir.join("project"),
            prompts_dir: config_dir.join("prompts"),
        });

        let url = start_test_server(spawn_conversation_stream()).await;
        let resp = http_get(&url, "/api/stream/test_session/transcript").await;
        assert_eq!(resp.status(), 200);

        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["goal"], "GOAL: Fix the build");
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(body["pinned"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["variant"]["type"], "model");
        assert_eq!(
            body["messages"][0]["variant"]["text"],
            "I will read Cargo.toml"
        );
        assert_eq!(body["messages"][1]["variant"]["type"], "tool");
        assert_eq!(body["pinned"][0]["variant"]["type"], "system");
        assert_eq!(
            body["pinned"][0]["variant"]["text"],
            "Always use cargo fmt before committing"
        );

        iskin_config::force_reset_paths();
    }

    #[tokio::test]
    async fn transcript_endpoint_falls_back_to_legacy_format() {
        // Setup legacy transcript path.
        let tmp = tempfile::TempDir::new().expect("temp dir");
        let config_dir = tmp.path().to_path_buf();
        let data_dir = config_dir.join("data");
        let transcripts_dir = data_dir.join("transcripts").join("legacy_stream");
        std::fs::create_dir_all(&transcripts_dir).unwrap();

        // Write old-format transcript.json.
        let transcript_json = serde_json::json!({
            "entries": [
                {
                    "role": "Model",
                    "content": "legacy message",
                    "timestamp": 1000000,
                    "injected_fact_ids": []
                }
            ],
            "pinned": [],
            "goal": "legacy goal"
        });
        std::fs::write(
            transcripts_dir.join("transcript.json"),
            serde_json::to_string_pretty(&transcript_json).unwrap(),
        )
        .unwrap();

        iskin_config::force_init_paths(iskin_types::config::WorkspacePaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            project_dir: config_dir.join("project"),
            prompts_dir: config_dir.join("prompts"),
        });

        let url = start_test_server(spawn_conversation_stream()).await;
        let resp = http_get(&url, "/api/stream/legacy_stream/transcript").await;
        assert_eq!(resp.status(), 200);

        let body: serde_json::Value = resp.json().await.unwrap();
        // Legacy format is converted: entries → messages with variant wrapper.
        assert_eq!(body["goal"], "legacy goal");
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["variant"]["type"], "model");
        assert_eq!(body["messages"][0]["variant"]["text"], "legacy message");
        assert_eq!(body["pinned"].as_array().unwrap().len(), 0);

        iskin_config::force_reset_paths();
    }
}
