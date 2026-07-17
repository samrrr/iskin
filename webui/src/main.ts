// IskIn Web UI (M2.8) — WebSocket chat client.
// Single persistent WS connection, JSON envelope protocol.
// Replaces the old polling-based HTTP client entirely.
// No frameworks, no bundlers. Plain TypeScript → tsc → dist/main.js.

// ============================================================================
// Protocol types — discriminated union on `type`, mirrors docs/design/interface.md
// ============================================================================

/** Single chat message (reused in live `message` events and `history` responses). */
interface ChatMessage {
  id: number;
  text: string;
  role: "user" | "iskin";
  ts: number; // unix timestamp (seconds or milliseconds)
}

// --- Client → Server ---

interface ClientSend {
  type: "send";
  text: string;
}

interface ClientHistory {
  type: "history";
  limit: number;
}

// --- Server → Client ---

interface ServerMessage {
  type: "message";
  id: number;
  text: string;
  role: "user" | "iskin";
  ts: number;
}

interface ServerHistory {
  type: "history";
  messages: ChatMessage[];
}

interface ServerError {
  type: "error";
  text: string;
}

interface ServerStatus {
  type: "status";
  text: string;
}

type ServerMessageUnion = ServerMessage | ServerHistory | ServerError | ServerStatus;

// ============================================================================
// Constants
// ============================================================================

const DEFAULT_API_BASE = "http://127.0.0.1:8080";
const API_BASE_STORAGE_KEY = "iskin-api-base";
const HISTORY_LIMIT = 50;

// Reconnect backoff — ms
const RECONNECT_BASE_MS = 1000;
const RECONNECT_MAX_MS = 30000;

// ============================================================================
// DOM handles
// ============================================================================

function requireElement<T extends HTMLElement>(id: string): T {
  const element = document.getElementById(id);
  if (element === null) {
    throw new Error(`Required element #${id} is missing from index.html`);
  }
  return element as T;
}

const messagesContainer = requireElement<HTMLDivElement>("messages");
const messageInput = requireElement<HTMLInputElement>("message-input");
const sendButton = requireElement<HTMLButtonElement>("send-button");
const apiBaseInput = requireElement<HTMLInputElement>("api-base");
const connectionDot = requireElement<HTMLSpanElement>("connection-dot");
const thinkingIndicator = requireElement<HTMLDivElement>("thinking-indicator");
const statusLine = requireElement<HTMLDivElement>("status-line");
const statusText = requireElement<HTMLSpanElement>("status-text");
const statusDismiss = requireElement<HTMLButtonElement>("status-dismiss");

// ============================================================================
// Status line (dismissible errors)
// ============================================================================

function showStatus(message: string): void {
  statusText.textContent = message;
  statusLine.classList.add("visible");
}

function hideStatus(): void {
  statusLine.classList.remove("visible");
  statusText.textContent = "";
}

statusDismiss.addEventListener("click", hideStatus);

// ============================================================================
// Connection status dot
// ============================================================================

type ConnectionState = "connecting" | "connected" | "disconnected";

function setConnectionState(state: ConnectionState): void {
  connectionDot.classList.remove("connected", "disconnected");
  connectionDot.title = state;
  if (state === "connected") {
    connectionDot.classList.add("connected");
  } else if (state === "disconnected") {
    connectionDot.classList.add("disconnected");
  }
  // "connecting" uses the default (yellow) — no extra class needed.
}

// ============================================================================
// Thinking indicator
// ============================================================================

function showThinking(): void {
  thinkingIndicator.classList.add("visible");
}

function hideThinking(): void {
  thinkingIndicator.classList.remove("visible");
}

// ============================================================================
// API base persistence + URL conversion
// ============================================================================

function loadApiBase(): string {
  const stored = localStorage.getItem(API_BASE_STORAGE_KEY);
  return stored !== null && stored.trim() !== "" ? stored : DEFAULT_API_BASE;
}

apiBaseInput.value = loadApiBase();

/** Convert stored http:// URL to ws:// for the WebSocket connection. */
function wsUrl(): string {
  const base = apiBaseInput.value.trim() || DEFAULT_API_BASE;
  // Replace leading http(s):// with ws(s)://, keep the rest intact.
  return base.replace(/^http(s?):\/\//, "ws$1://").replace(/\/+$/, "") + "/ws";
}

apiBaseInput.addEventListener("change", () => {
  const trimmed = apiBaseInput.value.trim();
  apiBaseInput.value = trimmed === "" ? DEFAULT_API_BASE : trimmed;
  localStorage.setItem(API_BASE_STORAGE_KEY, apiBaseInput.value);
  // Reconnect to the new base.
  intentionalClose = true;
  closeWebSocket();
  intentionalClose = false;
  connectWebSocket();
});

// ============================================================================
// Message rendering
// ============================================================================

const renderedMessageIds = new Set<string>();

/** Convert a unix timestamp (seconds or ms) to a locale time string. */
function formatTime(ts: number): string {
  // If the timestamp is in seconds (≤ 10 digits ≈ year 2286), convert to ms.
  const ms = ts <= 1e10 ? ts * 1000 : ts;
  const date = new Date(ms);
  return Number.isNaN(date.getTime()) ? String(ts) : date.toLocaleTimeString();
}

function renderChatMessage(msg: ChatMessage): void {
  const idStr = String(msg.id);
  if (renderedMessageIds.has(idStr)) {
    return;
  }
  renderedMessageIds.add(idStr);

  // Map protocol role to CSS class: "iskin" → "agent", "user" stays "user".
  const cssClass = msg.role === "user" ? "user" : "agent";

  const bubble = document.createElement("div");
  bubble.className = `message ${cssClass}`;
  bubble.textContent = msg.text;

  const time = document.createElement("time");
  time.dateTime = new Date(msg.ts <= 1e10 ? msg.ts * 1000 : msg.ts).toISOString();
  time.textContent = formatTime(msg.ts);
  bubble.appendChild(time);

  messagesContainer.appendChild(bubble);
  messagesContainer.scrollTop = messagesContainer.scrollHeight;
}

/** Optimistic render of a user message before the server confirms it. */
function renderOptimisticUser(text: string): void {
  const bubble = document.createElement("div");
  bubble.className = "message user";
  bubble.textContent = text;

  const time = document.createElement("time");
  const now = new Date();
  time.dateTime = now.toISOString();
  time.textContent = now.toLocaleTimeString();
  bubble.appendChild(time);

  messagesContainer.appendChild(bubble);
  messagesContainer.scrollTop = messagesContainer.scrollHeight;
}

// ============================================================================
// Error surfacing
// ============================================================================

function describeError(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

// ============================================================================
// WebSocket connection
// ============================================================================

let ws: WebSocket | null = null;
let reconnectDelay = RECONNECT_BASE_MS;
let reconnectTimer: ReturnType<typeof setTimeout> | undefined;
let intentionalClose = false;
let pausedForVisibility = false;

function connectWebSocket(): void {
  if (ws !== null) {
    return; // Already connecting or connected.
  }

  setConnectionState("connecting");

  try {
    ws = new WebSocket(wsUrl());
  } catch (error) {
    // Invalid URL or other constructor failure — schedule reconnect.
    setConnectionState("disconnected");
    showStatus(`WebSocket error: ${describeError(error)}`);
    scheduleReconnect();
    return;
  }

  ws.addEventListener("open", () => {
    reconnectDelay = RECONNECT_BASE_MS;
    setConnectionState("connected");
    hideStatus();
    // Request history on every successful (re)connect.
    requestHistory();
  });

  ws.addEventListener("message", (event: MessageEvent<string>) => {
    let parsed: ServerMessageUnion;
    try {
      parsed = JSON.parse(event.data) as ServerMessageUnion;
    } catch {
      // Malformed JSON — ignore gracefully.
      return;
    }

    if (parsed === null || typeof parsed !== "object" || typeof parsed.type !== "string") {
      return; // Not a valid protocol message.
    }

    switch (parsed.type) {
      case "message": {
        hideThinking();
        const msg = parsed as ServerMessage;
        renderChatMessage({
          id: msg.id,
          text: msg.text,
          role: msg.role,
          ts: msg.ts,
        });
        break;
      }
      case "history": {
        const hist = parsed as ServerHistory;
        if (Array.isArray(hist.messages)) {
          for (const msg of hist.messages) {
            renderChatMessage(msg);
          }
        }
        break;
      }
      case "error": {
        const err = parsed as ServerError;
        showStatus(err.text || "Unknown server error");
        break;
      }
      case "status": {
        showThinking();
        break;
      }
      default:
        // Unknown type — ignore gracefully.
        break;
    }
  });

  ws.addEventListener("close", () => {
    ws = null;
    hideThinking();
    setConnectionState("disconnected");

    if (intentionalClose || pausedForVisibility) {
      return; // Don't reconnect.
    }
    scheduleReconnect();
  });

  ws.addEventListener("error", () => {
    // The `close` event will fire next; we handle reconnection there.
    // No explicit action needed here — avoids double-reconnect.
  });
}

function closeWebSocket(): void {
  if (reconnectTimer !== undefined) {
    clearTimeout(reconnectTimer);
    reconnectTimer = undefined;
  }
  if (ws !== null) {
    ws.close();
    ws = null;
  }
  hideThinking();
  setConnectionState("disconnected");
}

function scheduleReconnect(): void {
  if (reconnectTimer !== undefined) {
    return; // Already scheduled.
  }
  setConnectionState("connecting");
  reconnectTimer = setTimeout(() => {
    reconnectTimer = undefined;
    connectWebSocket();
  }, reconnectDelay);
  // Exponential backoff, capped at max.
  reconnectDelay = Math.min(reconnectDelay * 2, RECONNECT_MAX_MS);
}

function requestHistory(): void {
  if (ws === null || ws.readyState !== WebSocket.OPEN) {
    return;
  }
  const msg: ClientHistory = { type: "history", limit: HISTORY_LIMIT };
  ws.send(JSON.stringify(msg));
}

// ============================================================================
// Send
// ============================================================================

function sendMessage(): void {
  const text = messageInput.value.trim();
  if (text === "") {
    return;
  }

  // Optimistic render.
  renderOptimisticUser(text);
  messageInput.value = "";

  if (ws === null || ws.readyState !== WebSocket.OPEN) {
    showStatus("Not connected to the server. Message will not be delivered.");
    return;
  }

  const msg: ClientSend = { type: "send", text };
  try {
    ws.send(JSON.stringify(msg));
  } catch (error) {
    showStatus(`Failed to send: ${describeError(error)}`);
  }
}

sendButton.addEventListener("click", () => void sendMessage());
messageInput.addEventListener("keydown", (event: KeyboardEvent) => {
  if (event.key === "Enter" && !event.isComposing) {
    event.preventDefault();
    void sendMessage();
  }
});

// ============================================================================
// Tab visibility — pause WS when hidden, reconnect on visible
// ============================================================================

document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    pausedForVisibility = true;
    closeWebSocket();
  } else {
    if (pausedForVisibility) {
      pausedForVisibility = false;
      reconnectDelay = RECONNECT_BASE_MS; // Reset backoff on manual resume.
      connectWebSocket();
    }
  }
});

// ============================================================================
// Boot
// ============================================================================

setConnectionState("connecting");
connectWebSocket();

export {};
