// IskIn chat UI — typed client for the HTTP API contract
// (docs/design/api-contract.md). No frameworks, no bundlers.

// --- Contract types (mirror docs/design/api-contract.md exactly) ---

/** POST /api/send request body. */
interface SendRequest {
  text: string;
}

/** POST /api/send 200 response. */
interface SendResponse {
  id: string;
}

/** Element of GET /api/poll `messages` — outbound agent messages only. */
interface PollMessage {
  id: string;
  text: string;
  timestamp: string;
}

/** GET /api/poll 200 response. */
interface PollResponse {
  messages: PollMessage[];
}

/** Element of GET /api/history `messages` — both directions. */
interface HistoryMessage {
  id: string;
  from: "user" | "agent";
  text: string;
  timestamp: string;
}

/** GET /api/history 200 response. */
interface HistoryResponse {
  messages: HistoryMessage[];
}

/** Error body for 400/500 responses. */
interface ApiError {
  error: string;
}

// --- Constants ---

const DEFAULT_API_BASE = "http://127.0.0.1:8080";
const API_BASE_STORAGE_KEY = "iskin-api-base";
const POLL_INTERVAL_MS = 1000;

// --- DOM handles ---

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
const statusLine = requireElement<HTMLDivElement>("status-line");
const statusText = requireElement<HTMLSpanElement>("status-text");
const statusDismiss = requireElement<HTMLButtonElement>("status-dismiss");

// --- Status line (error surfacing, dismissible) ---

function showStatus(message: string): void {
  statusText.textContent = message;
  statusLine.classList.add("visible");
}

function hideStatus(): void {
  statusLine.classList.remove("visible");
  statusText.textContent = "";
}

statusDismiss.addEventListener("click", hideStatus);

// --- API base persistence ---

function loadApiBase(): string {
  const stored = localStorage.getItem(API_BASE_STORAGE_KEY);
  return stored !== null && stored.trim() !== "" ? stored : DEFAULT_API_BASE;
}

apiBaseInput.value = loadApiBase();
apiBaseInput.addEventListener("change", () => {
  const trimmed = apiBaseInput.value.trim();
  apiBaseInput.value = trimmed === "" ? DEFAULT_API_BASE : trimmed;
  localStorage.setItem(API_BASE_STORAGE_KEY, apiBaseInput.value);
});

function apiUrl(path: string): string {
  return apiBaseInput.value.replace(/\/+$/, "") + path;
}

// --- Fetch helper: non-2xx and network failures become thrown Errors ---

async function fetchJson<T>(path: string, init?: RequestInit): Promise<T> {
  const response = await fetch(apiUrl(path), init);
  if (!response.ok) {
    let reason = `HTTP ${response.status}`;
    try {
      const body = (await response.json()) as ApiError;
      if (typeof body.error === "string") {
        reason += `: ${body.error}`;
      }
    } catch {
      // Non-JSON error body; the status code alone is the diagnosis.
    }
    throw new Error(`${path} failed — ${reason}`);
  }
  return (await response.json()) as T;
}

// --- Rendering ---

// Guards against double-render: a message can appear both in the initial
// /api/history snapshot and in the first /api/poll drain (queued before the
// history request, delivered after it).
const renderedMessageIds = new Set<string>();

function renderMessage(id: string, from: "user" | "agent", text: string, timestamp: string): void {
  if (renderedMessageIds.has(id)) {
    return;
  }
  renderedMessageIds.add(id);

  const bubble = document.createElement("div");
  bubble.className = `message ${from}`;
  bubble.textContent = text;

  const time = document.createElement("time");
  time.dateTime = timestamp;
  const parsed = new Date(timestamp);
  time.textContent = Number.isNaN(parsed.getTime()) ? timestamp : parsed.toLocaleTimeString();
  bubble.appendChild(time);

  messagesContainer.appendChild(bubble);
  messagesContainer.scrollTop = messagesContainer.scrollHeight;
}

// --- History ---

async function loadHistory(): Promise<void> {
  try {
    const history = await fetchJson<HistoryResponse>("/api/history");
    for (const message of history.messages) {
      renderMessage(message.id, message.from, message.text, message.timestamp);
    }
    hideStatus();
  } catch (error) {
    showStatus(`Failed to load history: ${describeError(error)}`);
  }
}

// --- Send ---

let optimisticMessageCounter = 0;

async function sendMessage(): Promise<void> {
  const text = messageInput.value.trim();
  if (text === "") {
    return;
  }
  // Optimistic append with a local id; the input clears immediately.
  optimisticMessageCounter += 1;
  renderMessage(`local_${optimisticMessageCounter}`, "user", text, new Date().toISOString());
  messageInput.value = "";

  const request: SendRequest = { text };
  try {
    const response = await fetchJson<SendResponse>("/api/send", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(request),
    });
    // Map the server id to the already-rendered bubble so it is never
    // rendered twice (poll never returns user messages; history loads once).
    renderedMessageIds.add(response.id);
    hideStatus();
  } catch (error) {
    showStatus(`Failed to send: ${describeError(error)}`);
  }
}

sendButton.addEventListener("click", () => void sendMessage());
messageInput.addEventListener("keydown", (event: KeyboardEvent) => {
  // isComposing guards against IME users mid-composition triggering a send.
  if (event.key === "Enter" && !event.isComposing) {
    event.preventDefault();
    void sendMessage();
  }
});

// --- Poll loop (paused while the tab is hidden) ---

let pollTimer: number | undefined;
let pollInFlight = false;

async function pollOnce(): Promise<void> {
  if (pollInFlight) {
    return;
  }
  pollInFlight = true;
  try {
    const poll = await fetchJson<PollResponse>("/api/poll");
    for (const message of poll.messages) {
      renderMessage(message.id, "agent", message.text, message.timestamp);
    }
    hideStatus();
  } catch (error) {
    // Keep polling — the server may simply not be up yet.
    showStatus(`Poll failed (will retry): ${describeError(error)}`);
  } finally {
    pollInFlight = false;
  }
}

function startPolling(): void {
  if (pollTimer !== undefined) {
    return;
  }
  pollTimer = window.setInterval(() => void pollOnce(), POLL_INTERVAL_MS);
  void pollOnce();
}

function stopPolling(): void {
  if (pollTimer !== undefined) {
    window.clearInterval(pollTimer);
    pollTimer = undefined;
  }
}

document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    stopPolling();
  } else {
    startPolling();
  }
});

// --- Errors ---

function describeError(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

// --- Boot ---

// History loads before polling starts so the initial snapshot always renders
// before any freshly polled agent message (dedup prevents duplicates, but not
// out-of-order display on first load).
void (async (): Promise<void> => {
  await loadHistory();
  startPolling();
})();

export {};
