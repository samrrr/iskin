// IskIn Web UI — transcript-based protocol (2026-08-04).
// Tab Stage — current stage + session IDs.
// Tab Sessions — session list + live/transcript sub-tabs.

const WS_URL = "ws://127.0.0.1:8080/ws";

// ── State ────────────────────────────────────────────────────────────────────

interface SessionView {
  id: string;
  label: string;
  entries: TranscriptEntry[];
  container: HTMLDivElement;
  transcriptContainer: HTMLDivElement;
  row: HTMLDivElement;
  badge: HTMLSpanElement;
  labelEl: HTMLSpanElement;
}

interface TranscriptEntry {
  variant: { type: string; text?: string; [k: string]: unknown };
  ts?: string;
  index?: number;
}

type ServerFrame = {
  type: string;
  session_id?: string;
  variant?: TranscriptEntry["variant"];
  entries?: TranscriptEntry[];
  index?: number;
  ts?: string;
  stage?: number;
  sessions?: Array<{ id: string; kind: string; label?: string }>;
  text?: string;
};

const sessions = new Map<string, SessionView>();
let currentSessionId = "";
let currentStage = 0;
let activeTab: "stage" | "sessions" = "sessions";
let activeSubTab: "live" | "transcript" = "live";
let ws: WebSocket | null = null;
let reconnectDelay = 1000;
const MAX_RECONNECT = 30000;

// ── DOM ──────────────────────────────────────────────────────────────────────

const q = <T extends HTMLElement>(id: string) =>
  document.getElementById(id) as T;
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

function ensureSession(id: string, label?: string, kind?: string): SessionView {
  const existing = sessions.get(id);
  if (existing) {
    if (label && label !== existing.label) {
      existing.label = label;
      existing.labelEl.textContent = kind ? `${label} (${kind})` : label;
    }
    return existing;
  }

  const row = document.createElement("div");
  row.className = "stream-row";

  const badge = document.createElement("span");
  badge.className = "stream-badge";
  badge.textContent = kind || "?";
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
  row.title = label || id;

  const view: SessionView = {
    id,
    label: label || id,
    entries: [],
    container,
    transcriptContainer,
    row,
    badge,
    labelEl,
  };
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
    view.transcriptContainer.classList.toggle(
      "selected",
      sel && activeSubTab === "transcript",
    );
  }
}

// ── Render ───────────────────────────────────────────────────────────────────

function renderLive(
  view: SessionView,
  text: string,
  role: string,
  ts?: string,
): void {
  const div = document.createElement("div");
  div.className = `message ${role === "user" ? "user" : "agent"}`;
  div.textContent = text;
  if (ts) {
    const time = document.createElement("time");
    time.textContent = new Date(ts).toLocaleTimeString();
    div.appendChild(time);
  }
  view.container.appendChild(div);
  if (view.id === currentSessionId)
    view.container.scrollTop = view.container.scrollHeight;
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
  let text = (v.text as string) || "";
  if (v.type === "tool_call")
    text = `${v.tool || "?"}(${JSON.stringify(v.arguments ?? {})})`;
  else if (v.type === "tool_result")
    text = v.ok ? `OK ${v.output || ""}` : `ERR ${v.error || ""}`;
  else if (v.type === "model" && v.reasoning_content) {
    text = `[think] ${v.reasoning_content}\n\n${text}`;
  }
  content.textContent = text;
  div.appendChild(content);
  view.transcriptContainer.appendChild(div);
}

function applyTranscriptEntries(
  view: SessionView,
  entries: TranscriptEntry[],
): void {
  view.entries = entries;
  view.container.innerHTML = "";
  view.transcriptContainer.innerHTML = "";
  for (const e of entries) {
    if (e.variant.type === "user" || e.variant.type === "model") {
      renderLive(view, (e.variant.text as string) || "", e.variant.type, e.ts);
    }
    renderTranscript(view, e);
  }
}

// ── Stage panel ──────────────────────────────────────────────────────────────

function updateStagePanel(): void {
  stageInfo.textContent = `Stage ${currentStage}`;
  stageSessions.innerHTML = "";
  for (const [id, view] of sessions) {
    const div = document.createElement("div");
    div.className = "stage-session-row";
    div.textContent = view.label;
    div.addEventListener("click", () => {
      selectSession(id);
      setTab("sessions");
    });
    stageSessions.appendChild(div);
  }
}

// ── Tabs ─────────────────────────────────────────────────────────────────────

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
    view.container.classList.toggle(
      "selected",
      id === currentSessionId && sub === "live",
    );
    view.transcriptContainer.classList.toggle(
      "selected",
      id === currentSessionId && sub === "transcript",
    );
  }
}

// ── WebSocket ────────────────────────────────────────────────────────────────

function connect(): void {
  if (ws && ws.readyState === WebSocket.OPEN) return;
  ws = new WebSocket(WS_URL);

  ws.addEventListener("open", () => {
    reconnectDelay = 1000;
    statusLine.classList.remove("visible");
    send({ type: "sessions" });
  });

  ws.addEventListener("message", (event) => {
    try {
      handleFrame(JSON.parse(event.data));
    } catch {
      /* ignore malformed */
    }
  });

  ws.addEventListener("close", () => {
    statusLine.classList.add("visible");
    statusText.textContent = `Offline — retry in ${reconnectDelay / 1000}s`;
    setTimeout(connect, reconnectDelay);
    reconnectDelay = Math.min(reconnectDelay * 2, MAX_RECONNECT);
  });
}

function send(obj: Record<string, unknown>): void {
  if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(obj));
}

function handleFrame(frame: ServerFrame): void {
  const sid = frame.session_id || "";

  switch (frame.type) {
    case "current_session":
      if (sid) {
        currentSessionId = sid;
        ensureSession(sid);
        selectSession(sid);
      }
      break;

    case "stage":
      currentStage = frame.stage || 0;
      updateStagePanel();
      break;

    case "sessions":
      if (frame.sessions) {
        for (const s of frame.sessions)
          ensureSession(s.id, s.label || s.id, s.kind);
        updateStagePanel();
      }
      break;

    case "transcript_entry":
      if (frame.variant && sid) {
        const view = ensureSession(sid);
        const entry: TranscriptEntry = {
          variant: frame.variant,
          ts: frame.ts || "",
          index: frame.index,
        };
        view.entries.push(entry);
        if (frame.variant.type === "user" || frame.variant.type === "model") {
          renderLive(
            view,
            (frame.variant.text as string) || "",
            frame.variant.type,
            frame.ts,
          );
        }
        renderTranscript(view, entry);
        if (sid === currentSessionId && activeSubTab === "live") {
          view.container.scrollTop = view.container.scrollHeight;
        }
      }
      break;

    case "transcript":
      if (sid && frame.entries) {
        const view = ensureSession(sid);
        applyTranscriptEntries(view, frame.entries);
      }
      break;

    case "error":
      statusLine.classList.add("visible");
      statusText.textContent = frame.text || "Error";
      break;

    case "status":
      statusLine.classList.add("visible");
      statusText.textContent = frame.text || "...";
      setTimeout(() => statusLine.classList.remove("visible"), 5000);
      break;
  }
}

// ── Send ─────────────────────────────────────────────────────────────────────

function sendMessage(): void {
  const text = messageInput.value.trim();
  if (!text || !currentSessionId) return;
  send({ type: "send", session_id: currentSessionId, text });
  messageInput.value = "";
}

sendButton.addEventListener("click", sendMessage);
messageInput.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !e.isComposing) {
    e.preventDefault();
    sendMessage();
  }
});

// ── Tab handlers ─────────────────────────────────────────────────────────────

tabStage.addEventListener("click", () => setTab("stage"));
tabSessions.addEventListener("click", () => setTab("sessions"));
tabLive.addEventListener("click", () => setSubTab("live"));
tabTranscript.addEventListener("click", () => setSubTab("transcript"));

// ── Boot ─────────────────────────────────────────────────────────────────────

try {
  connect();
} catch (e) {
  document.body.innerHTML = `<div style="padding:20px;color:red;">Failed: ${e}</div>`;
}
