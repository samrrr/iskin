//! HTTP API transport — axum server with send/poll/history endpoints.
//!
//! Implements the contract in `docs/design/api-contract.md`. The binary
//! creates two channel pairs and hands the orchestrator (or echo placeholder)
//! its ends. The HTTP layer owns the other ends.
//!
//! Boundary:
//! ```text
//! HTTP layer ──tokio::sync::mpsc::Sender<InboundUserMessage>──▶ orchestrator
//! HTTP layer ◀─tokio::sync::mpsc::Receiver<OutboundAgentMessage>── orchestrator
//! ```

use std::collections::VecDeque;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tower_http::cors::{Any, CorsLayer};
use uuid::Uuid;

use iskin_types::{InboundUserMessage, OutboundAgentMessage};

/// Maximum number of pending inbound messages before backpressure kicks in.
const CHANNEL_BUFFER: usize = 256;

// ── Request / response types ────────────────────────────────────────────

/// Body for `POST /api/send`.
#[derive(Debug, Deserialize, Serialize)]
pub struct SendRequest {
    pub text: String,
}

/// Response for `POST /api/send`.
#[derive(Debug, Serialize, Deserialize)]
pub struct SendResponse {
    pub id: String,
}

/// Response for `GET /api/poll`.
#[derive(Debug, Serialize, Deserialize)]
pub struct PollResponse {
    pub messages: Vec<OutboundAgentMessage>,
}

/// A history entry preserved since server start (in-memory only for M2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: String,
    pub from: String,
    pub text: String,
    pub timestamp: String, // RFC 3339
}

/// Response for `GET /api/history`.
#[derive(Debug, Serialize, Deserialize)]
pub struct HistoryResponse {
    pub messages: Vec<HistoryEntry>,
}

/// Error body returned as JSON for 4xx/5xx responses.
#[derive(Debug, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
}

// ── Application state ───────────────────────────────────────────────────

/// Internal mutable state shared across HTTP handlers.
#[derive(Debug)]
struct AppStateInner {
    /// Undelivered outbound messages — drained by `GET /api/poll`.
    outbound_queue: VecDeque<OutboundAgentMessage>,
    /// Full ordered log of both directions since server start.
    history: Vec<HistoryEntry>,
}

impl AppStateInner {
    fn new() -> Self {
        Self {
            outbound_queue: VecDeque::new(),
            history: Vec::new(),
        }
    }
}

/// Shared state extracted by axum handlers.
#[derive(Debug, Clone)]
pub struct AppState {
    /// Sends user messages to the orchestrator (or echo placeholder).
    inbound: mpsc::Sender<InboundUserMessage>,
    /// Shared mutable state (outbound queue + history).
    inner: Arc<tokio::sync::Mutex<AppStateInner>>,
}

// ── Channel helpers ─────────────────────────────────────────────────────

/// Background task: continuously drains `outbound_rx` into the shared
/// outbound queue so `GET /api/poll` can serve pending messages.
async fn drain_outbound(
    mut outbound_rx: mpsc::Receiver<OutboundAgentMessage>,
    inner: Arc<tokio::sync::Mutex<AppStateInner>>,
) {
    while let Some(msg) = outbound_rx.recv().await {
        inner.lock().await.outbound_queue.push_back(msg);
    }
    eprintln!(
        "outbound drain task: outbound_rx closed unexpectedly; \
         no further agent messages will be delivered"
    );
}

/// M2.2 placeholder responder: echoes every inbound message back as an
/// outbound response. Will be replaced by `iskin_core` orchestrator in M2.3.
///
/// This task consumes the inbound receiver and produces on the outbound
/// sender, matching the channel contract boundary.
async fn run_echo_responder(
    mut inbound_rx: mpsc::Receiver<InboundUserMessage>,
    outbound_tx: mpsc::Sender<OutboundAgentMessage>,
    inner: Arc<tokio::sync::Mutex<AppStateInner>>,
) {
    while let Some(msg) = inbound_rx.recv().await {
        let response = OutboundAgentMessage {
            id: format!("resp_{}", Uuid::new_v4()),
            text: format!("echo: {}", msg.text),
            timestamp: Utc::now(),
        };

        // Record the agent response in history.
        {
            let mut guard = inner.lock().await;
            guard.history.push(HistoryEntry {
                id: response.id.clone(),
                from: "agent".to_string(),
                text: response.text.clone(),
                timestamp: response.timestamp.to_rfc3339(),
            });
        }

        // Deliver to outbound channel for HTTP layer to pick up.
        if outbound_tx.send(response).await.is_err() {
            eprintln!(
                "echo responder: outbound channel closed while sending; \
                 stopping responder (no consumers left)"
            );
            break;
        }
    }
    eprintln!(
        "echo responder: inbound_rx closed unexpectedly; \
         no further user messages will be processed"
    );
}

// ── HTTP handlers ───────────────────────────────────────────────────────

/// `POST /api/send` — accept a user message and forward it to the
/// orchestrator (or echo placeholder).
async fn send_message(
    State(state): State<AppState>,
    body: Result<Json<SendRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<SendResponse>, (StatusCode, Json<ErrorResponse>)> {
    let Json(body) = body.map_err(|rejection| {
        let message = format!("invalid request body: {rejection}");
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse { error: message }),
        )
    })?;
    let text = body.text.trim().to_string();
    if text.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "text must be non-empty after trimming".to_string(),
            }),
        ));
    }

    let id = format!("msg_{}", Uuid::new_v4());
    let timestamp = Utc::now();
    let msg = InboundUserMessage {
        id: id.clone(),
        text: text.clone(),
        timestamp,
    };

    // Record the user message in history before handing off to the
    // orchestrator. The agent response entry is added by the echo
    // responder (or the real orchestrator in M2.3+).
    {
        let mut guard = state.inner.lock().await;
        guard.history.push(HistoryEntry {
            id: id.clone(),
            from: "user".to_string(),
            text,
            timestamp: timestamp.to_rfc3339(),
        });
    }

    state.inbound.send(msg).await.map_err(|send_error| {
        eprintln!("send_message: inbound channel closed: {send_error}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: format!("internal: inbound channel closed: {send_error}"),
            }),
        )
    })?;

    Ok(Json(SendResponse { id }))
}

/// `GET /api/poll` — drain the undelivered outbound queue.
///
/// Each outbound message is returned by exactly one poll call, in order.
/// Returns an empty list when nothing is pending.
async fn poll_messages(State(state): State<AppState>) -> Json<PollResponse> {
    let mut guard = state.inner.lock().await;
    let messages: Vec<OutboundAgentMessage> = guard.outbound_queue.drain(..).collect();
    Json(PollResponse { messages })
}

/// `GET /api/history` — full ordered log of both directions since server
/// start (in-memory only for M2).
async fn get_history(State(state): State<AppState>) -> Json<HistoryResponse> {
    let guard = state.inner.lock().await;
    let messages = guard.history.clone();
    Json(HistoryResponse { messages })
}

// ── Router construction ─────────────────────────────────────────────────

/// Build the axum `Router` with CORS middleware and all API routes.
pub fn build_router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        .route("/api/send", post(send_message))
        .route("/api/poll", get(poll_messages))
        .route("/api/history", get(get_history))
        .layer(cors)
        .with_state(state)
}

/// Create channel pairs and spawn the echo responder + outbound drain tasks.
///
/// Returns the `AppState` to be passed to `build_router`. The spawned tasks
/// run for the lifetime of the server.
pub fn spawn_echo_placeholder() -> AppState {
    let (inbound_tx, inbound_rx) = mpsc::channel::<InboundUserMessage>(CHANNEL_BUFFER);
    let (outbound_tx, outbound_rx) = mpsc::channel::<OutboundAgentMessage>(CHANNEL_BUFFER);

    let inner = Arc::new(tokio::sync::Mutex::new(AppStateInner::new()));

    tokio::spawn(run_echo_responder(inbound_rx, outbound_tx, inner.clone()));
    tokio::spawn(drain_outbound(outbound_rx, inner.clone()));

    AppState {
        inbound: inbound_tx,
        inner,
    }
}

/// ── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    /// Helper: read the full response body as a `String`.
    async fn body_to_string(body: Body) -> String {
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// Helper: build a `SendRequest` JSON body.
    fn send_body(text: &str) -> Body {
        Body::from(
            serde_json::to_string(&SendRequest {
                text: text.to_string(),
            })
            .unwrap(),
        )
    }

    /// Helper: build a router with a mock state (channels live, no echo).
    /// The inbound receiver is dropped, so sending will fail with 500 —
    /// only use this for validation tests that return before the channel.
    fn mock_router() -> Router {
        let (inbound_tx, _inbound_rx) = mpsc::channel::<InboundUserMessage>(CHANNEL_BUFFER);
        let inner = Arc::new(tokio::sync::Mutex::new(AppStateInner::new()));
        let state = AppState {
            inbound: inbound_tx,
            inner,
        };
        build_router(state)
    }

    /// Helper: build a router with a live inbound receiver that just drains
    /// messages (no echo). Useful for testing the 200 path through send.
    fn live_router() -> Router {
        let (inbound_tx, inbound_rx) = mpsc::channel::<InboundUserMessage>(CHANNEL_BUFFER);
        let inner = Arc::new(tokio::sync::Mutex::new(AppStateInner::new()));
        let state = AppState {
            inbound: inbound_tx,
            inner: inner.clone(),
        };
        // Spawn a drain task so the channel send in send_message succeeds.
        tokio::spawn(async move {
            let mut rx = inbound_rx;
            while rx.recv().await.is_some() {}
        });
        build_router(state)
    }

    // ── Validation tests (type 1) ─────────────────────────────────────

    #[tokio::test]
    async fn send_empty_text_returns_400() {
        let app = mock_router();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/send")
            .header("content-type", "application/json")
            .body(send_body(""))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let body = body_to_string(resp.into_body()).await;
        let err: ErrorResponse = serde_json::from_str(&body).unwrap();
        assert!(!err.error.is_empty());
    }

    #[tokio::test]
    async fn send_whitespace_only_text_returns_400() {
        let app = mock_router();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/send")
            .header("content-type", "application/json")
            .body(send_body("   \t  "))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn send_invalid_json_returns_400() {
        let app = mock_router();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/send")
            .header("content-type", "application/json")
            .body(Body::from("not json"))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn send_missing_text_field_returns_400() {
        let app = mock_router();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/send")
            .header("content-type", "application/json")
            .body(Body::from(r#"{}"#))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    // ── Happy-path test (type 1, live channel) ───────────────────────

    #[tokio::test]
    async fn send_valid_text_returns_200_with_id() {
        let app = live_router();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/send")
            .header("content-type", "application/json")
            .body(send_body("hello server"))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = body_to_string(resp.into_body()).await;
        let send_resp: SendResponse = serde_json::from_str(&body).unwrap();
        assert!(send_resp.id.starts_with("msg_"));
        assert!(send_resp.id.len() > 4); // has a UUID after the prefix
    }

    // ── Poll drain semantics (type 1) ─────────────────────────────────

    #[tokio::test]
    async fn poll_empty_when_nothing_pending() {
        let app = mock_router();
        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/api/poll")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = body_to_string(resp.into_body()).await;
        let poll: PollResponse = serde_json::from_str(&body).unwrap();
        assert!(poll.messages.is_empty());
    }

    #[tokio::test]
    async fn poll_drains_exactly_once() {
        // Manually push a message into the outbound queue to test drain.
        {
            let (inbound_tx, _inbound_rx) = mpsc::channel::<InboundUserMessage>(CHANNEL_BUFFER);
            let inner = Arc::new(tokio::sync::Mutex::new(AppStateInner::new()));
            let state = AppState {
                inbound: inbound_tx,
                inner: inner.clone(),
            };

            let msg = OutboundAgentMessage {
                id: "resp_test".to_string(),
                text: "response text".to_string(),
                timestamp: Utc::now(),
            };
            inner.lock().await.outbound_queue.push_back(msg);

            let app = build_router(state);
            let req = axum::http::Request::builder()
                .method("GET")
                .uri("/api/poll")
                .body(Body::empty())
                .unwrap();

            let resp = app.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);

            let body = body_to_string(resp.into_body()).await;
            let poll: PollResponse = serde_json::from_str(&body).unwrap();
            assert_eq!(poll.messages.len(), 1);
            assert_eq!(poll.messages[0].id, "resp_test");
        }
    }

    #[tokio::test]
    async fn poll_second_call_empty_after_drain() {
        let (inbound_tx, _inbound_rx) = mpsc::channel::<InboundUserMessage>(CHANNEL_BUFFER);
        let inner = Arc::new(tokio::sync::Mutex::new(AppStateInner::new()));
        let state = AppState {
            inbound: inbound_tx,
            inner: inner.clone(),
        };

        // Pre-fill with one message.
        inner
            .lock()
            .await
            .outbound_queue
            .push_back(OutboundAgentMessage {
                id: "resp_first".to_string(),
                text: "first".to_string(),
                timestamp: Utc::now(),
            });

        let app = build_router(state);

        // First poll drains the message.
        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/api/poll")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let body = body_to_string(resp.into_body()).await;
        let poll: PollResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(poll.messages.len(), 1);

        // Second poll should be empty.
        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/api/poll")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = body_to_string(resp.into_body()).await;
        let poll: PollResponse = serde_json::from_str(&body).unwrap();
        assert!(poll.messages.is_empty());
    }

    // ── History (type 1) ──────────────────────────────────────────────

    #[tokio::test]
    async fn history_exposes_both_directions_in_order() {
        let (inbound_tx, _inbound_rx) = mpsc::channel::<InboundUserMessage>(CHANNEL_BUFFER);
        let inner = Arc::new(tokio::sync::Mutex::new(AppStateInner::new()));
        let state = AppState {
            inbound: inbound_tx,
            inner: inner.clone(),
        };

        // Manually populate history with user then agent entries.
        {
            let mut guard = inner.lock().await;
            guard.history.push(HistoryEntry {
                id: "msg_1".to_string(),
                from: "user".to_string(),
                text: "hello".to_string(),
                timestamp: "2026-01-01T00:00:00Z".to_string(),
            });
            guard.history.push(HistoryEntry {
                id: "resp_1".to_string(),
                from: "agent".to_string(),
                text: "echo: hello".to_string(),
                timestamp: "2026-01-01T00:00:01Z".to_string(),
            });
        }

        let app = build_router(state);
        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/api/history")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = body_to_string(resp.into_body()).await;
        let history: HistoryResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(history.messages.len(), 2);
        assert_eq!(history.messages[0].id, "msg_1");
        assert_eq!(history.messages[0].from, "user");
        assert_eq!(history.messages[1].id, "resp_1");
        assert_eq!(history.messages[1].from, "agent");
    }

    // ── Channel round-trip test (type 1, real channels) ───────────────

    #[tokio::test]
    async fn echo_responder_roundtrips_through_channels() {
        let (inbound_tx, inbound_rx) = mpsc::channel::<InboundUserMessage>(CHANNEL_BUFFER);
        let (outbound_tx, outbound_rx) = mpsc::channel::<OutboundAgentMessage>(CHANNEL_BUFFER);
        let inner = Arc::new(tokio::sync::Mutex::new(AppStateInner::new()));

        // Spawn the echo responder and drain task.
        tokio::spawn(run_echo_responder(inbound_rx, outbound_tx, inner.clone()));
        tokio::spawn(drain_outbound(outbound_rx, inner.clone()));

        // Send a message through the inbound channel.
        let msg = InboundUserMessage {
            id: "msg_test_1".to_string(),
            text: "hello channels".to_string(),
            timestamp: Utc::now(),
        };
        inbound_tx.send(msg).await.unwrap();

        // Give the echo responder and drain task time to process.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Verify the outbound queue has the echoed response.
        let guard = inner.lock().await;
        assert_eq!(guard.outbound_queue.len(), 1);
        assert_eq!(guard.outbound_queue[0].text, "echo: hello channels");
        assert!(guard.outbound_queue[0].id.starts_with("resp_"));

        // Verify history has the agent entry.
        assert_eq!(guard.history.len(), 1);
        assert_eq!(guard.history[0].from, "agent");
        assert_eq!(guard.history[0].text, "echo: hello channels");
    }
}
