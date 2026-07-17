// IskIn chat UI — typed WebSocket client for the M2.2 WS protocol
// (docs/design/interface.md). No frameworks, no bundlers, no polling.
// --- Constants ---
const DEFAULT_API_BASE = "http://127.0.0.1:8080";
const API_BASE_STORAGE_KEY = "iskin-api-base";
const HISTORY_LIMIT = 50;
const RECONNECT_BASE_DELAY_MS = 1000;
const RECONNECT_MAX_DELAY_MS = 30000;
// --- DOM handles ---
function requireElement(id) {
    const element = document.getElementById(id);
    if (element === null) {
        throw new Error(`Required element #${id} is missing from index.html`);
    }
    return element;
}
const messagesContainer = requireElement("messages");
const messageInput = requireElement("message-input");
const sendButton = requireElement("send-button");
const apiBaseInput = requireElement("api-base");
const statusLine = requireElement("status-line");
const statusText = requireElement("status-text");
const statusDismiss = requireElement("status-dismiss");
// --- Status line (errors + transient "thinking..." states, dismissible) ---
function showStatus(message) {
    statusText.textContent = message;
    statusLine.classList.add("visible");
}
function hideStatus() {
    statusLine.classList.remove("visible");
    statusText.textContent = "";
}
statusDismiss.addEventListener("click", hideStatus);
// --- API base persistence ---
function loadApiBase() {
    const stored = localStorage.getItem(API_BASE_STORAGE_KEY);
    return stored !== null && stored.trim() !== "" ? stored : DEFAULT_API_BASE;
}
apiBaseInput.value = loadApiBase();
apiBaseInput.addEventListener("change", () => {
    const trimmed = apiBaseInput.value.trim();
    apiBaseInput.value = trimmed === "" ? DEFAULT_API_BASE : trimmed;
    localStorage.setItem(API_BASE_STORAGE_KEY, apiBaseInput.value);
    // The endpoint changed: drop the old connection and dial the new one.
    reconnectNow();
});
/** Derive the WS endpoint from the (HTTP-style) API base input. */
function wsUrl() {
    const base = apiBaseInput.value.replace(/\/+$/, "");
    const wsBase = base.replace(/^https:\/\//i, "wss://").replace(/^http:\/\//i, "ws://");
    return `${wsBase}/ws`;
}
// --- Rendering ---
// Guards against double-render: a message can arrive both in the initial
// history snapshot and as a live `message` frame queued around the same time.
const renderedMessageIds = new Set();
function formatTimestamp(ts) {
    // The protocol does not pin the epoch unit; values >= 1e12 are clearly
    // milliseconds, anything smaller is treated as seconds.
    const millis = ts >= 1e12 ? ts : ts * 1000;
    const parsed = new Date(millis);
    return Number.isNaN(parsed.getTime()) ? String(ts) : parsed.toLocaleTimeString();
}
function renderMessage(message) {
    const key = String(message.id);
    if (renderedMessageIds.has(key)) {
        return;
    }
    renderedMessageIds.add(key);
    // CSS classes predate the WS protocol: "user" | "agent".
    const cssRole = message.role === "user" ? "user" : "agent";
    const bubble = document.createElement("div");
    bubble.className = `message ${cssRole}`;
    bubble.textContent = message.text;
    const time = document.createElement("time");
    const date = new Date(message.ts >= 1e12 ? message.ts : message.ts * 1000);
    if (!Number.isNaN(date.getTime())) {
        time.dateTime = date.toISOString();
    }
    time.textContent = formatTimestamp(message.ts);
    bubble.appendChild(time);
    messagesContainer.appendChild(bubble);
    messagesContainer.scrollTop = messagesContainer.scrollHeight;
}
// --- WebSocket connection with exponential-backoff reconnect ---
let ws = null;
let reconnectAttempts = 0;
let reconnectTimer;
// Sockets we closed deliberately (endpoint change) rather than losing to the
// network. Tied to the instance so a stale close handler can't leak the flag
// onto a newer socket's future close.
const intentionallyClosed = new WeakSet();
function isFrameObject(value) {
    return (typeof value === "object" &&
        value !== null &&
        typeof value.type === "string");
}
function sendFrame(frame) {
    if (ws !== null && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify(frame));
        return true;
    }
    return false;
}
function handleServerFrame(frame) {
    switch (frame.type) {
        case "message":
            // Any concrete message supersedes a transient "thinking..." status.
            hideStatus();
            renderMessage(frame);
            break;
        case "history":
            if (Array.isArray(frame.messages)) {
                for (const message of frame.messages) {
                    renderMessage(message);
                }
            }
            else {
                showStatus("Received malformed history frame (messages not an array)");
            }
            break;
        case "error":
            showStatus(`Server error: ${frame.text}`);
            break;
        case "status":
            showStatus(`IskIn: ${frame.text}`);
            break;
    }
}
function connect() {
    if (reconnectTimer !== undefined) {
        window.clearTimeout(reconnectTimer);
        reconnectTimer = undefined;
    }
    if (ws !== null && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) {
        return;
    }
    let socket;
    try {
        socket = new WebSocket(wsUrl());
    }
    catch (error) {
        showStatus(`Invalid WebSocket URL (${wsUrl()}): ${describeError(error)}`);
        scheduleReconnect();
        return;
    }
    ws = socket;
    socket.addEventListener("open", () => {
        if (ws !== socket) {
            return; // A newer connection has replaced this one.
        }
        reconnectAttempts = 0;
        hideStatus();
        sendFrame({ type: "history", limit: HISTORY_LIMIT });
    });
    socket.addEventListener("message", (event) => {
        if (ws !== socket) {
            return;
        }
        let parsed;
        try {
            parsed = JSON.parse(typeof event.data === "string" ? event.data : "");
        }
        catch {
            showStatus("Received malformed frame from server (not JSON)");
            return;
        }
        if (!isFrameObject(parsed)) {
            showStatus("Received malformed frame from server (missing type)");
            return;
        }
        if (parsed.type === "message" ||
            parsed.type === "history" ||
            parsed.type === "error" ||
            parsed.type === "status") {
            handleServerFrame(parsed);
        }
        else {
            showStatus(`Received unknown frame type: ${parsed.type}`);
        }
    });
    socket.addEventListener("close", () => {
        const wasIntentional = intentionallyClosed.delete(socket);
        if (ws !== socket) {
            return;
        }
        ws = null;
        if (wasIntentional) {
            connect();
            return;
        }
        showStatus("Connection lost — reconnecting…");
        scheduleReconnect();
    });
    socket.addEventListener("error", () => {
        // The close event follows and drives reconnection; nothing to do here.
    });
}
function scheduleReconnect() {
    if (reconnectTimer !== undefined) {
        return;
    }
    const delay = Math.min(RECONNECT_BASE_DELAY_MS * 2 ** reconnectAttempts, RECONNECT_MAX_DELAY_MS);
    reconnectAttempts += 1;
    reconnectTimer = window.setTimeout(() => {
        reconnectTimer = undefined;
        connect();
    }, delay);
}
/** Tear down the current connection (if any) and dial immediately. */
function reconnectNow() {
    reconnectAttempts = 0;
    if (reconnectTimer !== undefined) {
        window.clearTimeout(reconnectTimer);
        reconnectTimer = undefined;
    }
    if (ws !== null && ws.readyState !== WebSocket.CLOSED) {
        intentionallyClosed.add(ws);
        ws.close();
        // connect() runs from the close handler to avoid two live sockets.
        return;
    }
    ws = null;
    connect();
}
// --- Send ---
function sendMessage() {
    const text = messageInput.value.trim();
    if (text === "") {
        return;
    }
    if (!sendFrame({ type: "send", text })) {
        showStatus("Not connected — message not sent. Reconnecting…");
        connect();
        return;
    }
    // The server echoes the user message back as a `message` frame, which is
    // what renders it — no optimistic append, no id bookkeeping needed.
    messageInput.value = "";
}
sendButton.addEventListener("click", sendMessage);
messageInput.addEventListener("keydown", (event) => {
    // isComposing guards against IME users mid-composition triggering a send.
    if (event.key === "Enter" && !event.isComposing) {
        event.preventDefault();
        sendMessage();
    }
});
// --- Visibility: WS stays connected while hidden; re-dial on return if dead ---
document.addEventListener("visibilitychange", () => {
    if (!document.hidden && (ws === null || ws.readyState === WebSocket.CLOSED)) {
        reconnectAttempts = 0;
        connect();
    }
});
// --- Errors ---
function describeError(error) {
    return error instanceof Error ? error.message : String(error);
}
// --- Boot ---
connect();
export {};
