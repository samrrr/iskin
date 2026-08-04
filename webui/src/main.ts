// IskIn Web UI — transcript-based protocol (2026-08-04).
// Single WebSocket. Every frame carries session_id.
// Tab Stage — current stage + active session IDs.
// Tab Sessions — session list + live/transcript sub-tabs.

// ── Protocol ────────────────────────────────────────────────────────────────

interface TranscriptVariant {
  type: string;
  text?: string;
  reasoning_content?: string | null;
  tool?: string;
  arguments?: unknown;
  ok?: boolean;
  output?: string;
  error?: string | null;
}

interface TranscriptEntry {
  index: number;
  ts: string;
  variant: TranscriptVariant;
}

interface ServerFrame {
  type: string;
  session_id: string;
  stage?: number;
  entries?: TranscriptEntry[];
  variant?: TranscriptVariant;
  index?: number;
  text?: string;
}

// ── State ────────────────────────────────────────────────────────────────────

const WS_URL = "ws://127.0.0.1:8080/ws";
const MAX_ENTRIES = 2000;

interface SessionView {
  id: string;
  entries: TranscriptEntry[];
  container: HTMLDivElement;
  transcriptContainer: HTMLDivElement;
  row: HTMLDivElement;
  badge: HTMLSpanElement;
  label: HTMLSpanElement;
}

const sessions = new Map<string, SessionView>();
let currentSessionId = "";
let currentStage = 0;
let activeTab: "stage" | "sessions" = "sessions";
let activeSubTab: "live" | "transcript" = "live";
let ws: WebSocket | null = null;
let reconnectDelay = 1000;
const MAX_RECONNECT_DELAY = 30000;

// ── DOM ──────────────────────────────────────────────────────────────────────

const q = <T extends HTMLElement>(id: string) => document.getElementById(id)! as T;
const sessionList = q<HTMLElement>("stream-list");
const contentArea = q<HTMLDivElement>("content-area");
const tabStage = q<HTMLButtonElement>("tab-stage");
const tabSessions = q<HTMLButtonElement>("tab-sessions");
const tabLive = q<HTMLButtonElement>("tab-live");
const tabTranscript = q<HTMLButtonElement>("tab-transcript");
const stageInfo = q<HTMLElement>("stage-info");
const stageSessions = q<HTMLElement>("stage-sessions");
const stagePanel = q<HTMLElement>("stage-panel");
const sessionsPanel = q<HTMLElement>("sessions-panel");
const messageInput = q<HTMLInputElement>("message-input");
const sendButton = q<HTMLButtonElement>("send-button");
const statusText = q<HTMLSpanElement>("status-text");
const statusLine = q<HTMLDivElement>("status-line");

// ── Session management ──────────────────────────────────────────────────────

function ensureSession(id: string, label?: string): SessionView {
  const existing = sessions.get(id);
  if (existing) {
    if (label && existing.label.textContent !== label) {
      existing.label.textContent = label;
    }
    return existing;
  }

  const row = document.createElement("div");
  row.className = "stream-row";

  const badge = document.createElement("span");
  badge.className = "stream-badge";
  const shortId = id.length > 20 ? id.slice(0, 8) + "…" : id;
  badge.textContent = shortId;
  row.appendChild(badge);

  const labelEl = document.createElement("span");
  labelEl.className = "stream-label";
  labelEl.textContent = label || id;
  row.appendChild(labelEl);

  const container = document.createElement("div");
  container.className = "stream-content";

  const transcriptContainer = document.createElement("div");
  transcriptContainer.className = "stream-transcript";

  row.addEventListener("click", () => selectSession(id));

  const view: SessionView = { id, entries: [], container, transcriptContainer, row, badge, label: labelEl };
  sessions.set(id, view);
  sessionList.appendChild(row);
  contentArea.appendChild(container);
  contentArea.appendChild(transcriptContainer);

  return view;
}

function selectSession(id: string): void {
  currentSessionId = id;
  for (const [sid, view] of sessions) {
    const sel = sid === id;
    view.row.classList.toggle("selected", sel);
    view.container.classList.toggle("selected", sel && activeSubTab === "live");
    view.transcriptContainer.classList.toggle("selected", sel && activeSubTab === "transcript");
  }
  sendFrame({ type: "transcript", session_id: id, limit: 100 });
}

function appendEntry(sessionId: string, entry: TranscriptEntry): void {
  const view = ensureSession(sessionId);
  view.entries.push(entry);
  while (view.entries.length > MAX_ENTRIES) view.entries.shift();

  renderLive(view, entry);
  renderTranscript(view, entry);

  if (view.id === currentSessionId) {
    const target = activeSubTab === "live" ? view.container : view.transcriptContainer;
    target.scrollTop = target.scrollHeight;
  }
}

// ── Render ───────────────────────────────────────────────────────────────────

function renderLive(view: SessionView, entry: TranscriptEntry): void {
  const v = entry.variant;
  if (v.type !== "user" && v.type !== "model") return;

  const div = document.createElement("div");
  div.className = `message ${v.type}`;
  div.textContent = v.text || "";

  const time = document.createElement("time");
  time.textContent = entry.ts ? new Date(entry.ts).toLocaleTimeString() : "";
  div.appendChild(time);

  view.container.appendChild(div);
}

function renderTranscript(view: SessionView, entry: TranscriptEntry): void {
  const v = entry.variant;
  const div = document.createElement("div");
  div.className = `transcript-entry role-${v.type}`;

  const badge = document.createElement("span");
  badge.className = "transcript-role-badge";
  badge.textContent = v.type;
  div.appendChild(badge);

  if (entry.ts) {
    const time = document.createElement("span");
    time.className = "transcript-ts";
    time.textContent = new Date(entry.ts).toLocaleTimeString();
    div.appendChild(time);
  }

  const content = document.createElement("pre");
  content.className = "transcript-content";

  let text = v.text || "";
  if (v.type === "tool_call") text = `${v.tool || "?"}(${JSON.stringify(v.arguments ?? {})})`;
  else if (v.type === "tool_result") text = v.ok ? `OK ${v.output || ""}` : `ERR ${v.error || ""}`;
  else if (v.type === "model" && v.reasoning_content) text = `[think] ${v.reasoning_content}\n\n${text}`;

  content.textContent = text;
  div.appendChild(content);
  view.transcriptContainer.appendChild(div);
}

function rebuildView(view: SessionView): void {
  view.container.innerHTML = "";
  view.transcriptContainer.innerHTML = "";
  for (const entry of view.entries) {
    renderLive(view, entry);
    renderTranscript(view, entry);
  }
}

// ── Stage panel ──────────────────────────────────────────────────────────────

function updateStagePanel(): void {
  stageInfo.textContent = `Stage ${currentStage}`;
  stageSessions.innerHTML = "";

  for (const [id, _] of sessions) {
    const div = document.createElement("div");
    div.className = "stage-session-row";
    div.textContent = id.length > 20 ? id.slice(0, 12) + "…" : id;
    div.addEventListener("click", () => {
      selectSession(id);
      setTab("sessions");
    });
    stageSessions.appendChild(div);
  }
}

// ── Tabs ────────────────────────────────────────────────────────────────────

function setTab(tab: "stage" | "sessions"): void {
  activeTab = tab;
  tabStage.classList.toggle("active", tab === "stage");
  tabSessions.classList.toggle("active", tab === "sessions");
  stagePanel.classList.toggle("visible", tab === "stage");
  sessionsPanel.classList.toggle("hidden", tab !== "sessions");
  if (tab === "stage") updateStagePanel();
}

function setSubTab(sub: "live" | "transcript"): void {
  activeSubTab = sub;
  tabLive.classList.toggle("active", sub === "live");
  tabTranscript.classList.toggle("active", sub === "transcript");

  for (const [id, view] of sessions) {
    view.container.classList.toggle("selected", id === currentSessionId && sub === "live");
    view.transcriptContainer.classList.toggle("selected", id === currentSessionId && sub === "transcript");
  }
}

// ── WebSocket ────────────────────────────────────────────────────────────────

function connect(): void {
  if (ws && ws.readyState === WebSocket.OPEN) return;
  ws = new WebSocket(WS_URL);

  ws.addEventListener("open", () => {
    reconnectDelay = 1000;
    statusLine.classList.remove("visible");
  });

  ws.addEventListener("message", (event) => {
    try {
      const frame: ServerFrame = JSON.parse(event.data);
      handleFrame(frame);
    } catch {
      // ignore malformed frames
    }
  });

  ws.addEventListener("close", () => {
    statusLine.classList.add("visible");
    statusText.textContent = `Disconnected — reconnecting in ${reconnectDelay / 1000}s…`;
    setTimeout(connect, reconnectDelay);
    reconnectDelay = Math.min(reconnectDelay * 2, MAX_RECONNECT_DELAY);
  });

  ws.addEventListener("error", () => {
    // close event handles reconnection
  });
}

function handleFrame(frame: ServerFrame): void {
  switch (frame.type) {
    case "current_session": {
      currentSessionId = frame.session_id;
      ensureSession(frame.session_id);
      selectSession(frame.session_id);
      break;
    }

    case "stage": {
      currentStage = frame.stage || 0;
      updateStagePanel();
      break;
    }

    case "transcript_entry": {
      if (frame.variant) {
        appendEntry(frame.session_id, {
          index: frame.index || 0,
          ts: (frame as { ts?: string }).ts || "",
          variant: frame.variant,
        });
      }
      break;
    }

    case "transcript": {
      const view = ensureSession(frame.session_id);
      if (frame.entries) {
        view.entries = frame.entries;
        rebuildView(view);
      }
      break;
    }

    case "status": {
      statusLine.classList.add("visible");
      statusText.textContent = frame.text || "";
      setTimeout(() => statusLine.classList.remove("visible"), 3000);
      break;
    }

    case "error": {
      statusLine.classList.add("visible");
      statusText.textContent = frame.text || "Unknown error";
      break;
    }
  }
}

function sendFrame(frame: { type: string; session_id?: string; text?: string; limit?: number }): void {
  if (ws && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify(frame));
  }
}

// ── Send message ─────────────────────────────────────────────────────────────

function sendMessage(): void {
  const text = messageInput.value.trim();
  if (!text || !currentSessionId) return;

  sendFrame({ type: "send", session_id: currentSessionId, text });
  messageInput.value = "";
}

sendButton.addEventListener("click", sendMessage);
messageInput.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !e.isComposing) { e.preventDefault(); sendMessage(); }
});

// ── Tab click handlers ───────────────────────────────────────────────────────

tabStage.addEventListener("click", () => setTab("stage"));
tabSessions.addEventListener("click", () => setTab("sessions"));
tabLive.addEventListener("click", () => setSubTab("live"));
tabTranscript.addEventListener("click", () => setSubTab("transcript"));

// ── Boot ─────────────────────────────────────────────────────────────────────

try {
  connect();
} catch (e) {
  document.body.innerHTML = `<div style="padding:20px;color:red;">Failed to start: ${e}</div>`;
}
