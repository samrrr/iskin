// IskIn Web UI — dual-protocol (old message/history + new transcript_entry).
// Tab Stage — current stage + session IDs.
// Tab Sessions — session list + live/transcript sub-tabs.

const WS_URL = "ws://127.0.0.1:8080/ws";
const MAX_ENTRIES = 2000;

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
  stream_id?: string;
  text?: string;
  role?: string;
  id?: number;
  ts?: number;
  variant?: TranscriptEntry["variant"];
  entries?: TranscriptEntry[];
  index?: number;
  stage?: number;
  messages?: Array<{ id: number; text: string; role: string; ts: number }>;
  streams?: Record<string, { label: string; stream_type: string; lifecycle: string }>;
  label?: string;
  stream_type?: string;
  status?: string;
  content?: string;
  summary?: string;
  action_type?: string;
  detail?: string;
  sessions?: Array<{ id: string; kind: string }>;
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

const q = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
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
      existing.labelEl.textContent = label + (kind ? ` (${kind})` : "");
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

  const view: SessionView = { id, label: label || id, entries: [], container, transcriptContainer, row, badge, labelEl };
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
}

function addLiveEntry(sid: string, role: string, text: string, ts?: number): void {
  const view = ensureSession(sid);
  const div = document.createElement("div");
  div.className = `message ${role === "user" ? "user" : "agent"}`;
  div.textContent = text;
  if (ts) {
    const time = document.createElement("time");
    time.textContent = new Date(ts * 1000).toLocaleTimeString();
    div.appendChild(time);
  }
  view.container.appendChild(div);
  if (sid === currentSessionId) view.container.scrollTop = view.container.scrollHeight;
}

function addTranscriptEntry(sid: string, variant: TranscriptEntry["variant"], ts?: string): void {
  const view = ensureSession(sid);
  const v = variant;
  const div = document.createElement("div");
  div.className = `transcript-entry role-${v.type}`;

  const badge = document.createElement("span");
  badge.className = "transcript-role-badge";
  badge.textContent = v.type;
  div.appendChild(badge);

  if (ts) {
    const time = document.createElement("span");
    time.className = "transcript-ts";
    time.textContent = new Date(ts).toLocaleTimeString();
    div.appendChild(time);
  }

  const content = document.createElement("pre");
  content.className = "transcript-content";
  let text = (v.text as string) || "";
  if (v.type === "tool_call") text = `${v.tool || "?"}(${JSON.stringify(v.arguments ?? {})})`;
  else if (v.type === "tool_result") text = v.ok ? `OK ${v.output || ""}` : `ERR ${v.error || ""}`;
  else if (v.type === "thinking") text = v.content as string || text;
  content.textContent = text;
  div.appendChild(content);
  view.transcriptContainer.appendChild(div);
}

// ── Stage panel ──────────────────────────────────────────────────────────

function updateStagePanel(): void {
  stageInfo.textContent = `Stage ${currentStage}`;
  stageSessions.innerHTML = "";
  for (const [id, view] of sessions) {
    const div = document.createElement("div");
    div.className = "stage-session-row";
    div.textContent = view.label;
    div.addEventListener("click", () => { selectSession(id); setTab("sessions"); });
    stageSessions.appendChild(div);
  }
}

// ── Tabs ──────────────────────────────────────────────────────────────────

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

// ── WebSocket ──────────────────────────────────────────────────────────────

function connect(): void {
  if (ws && ws.readyState === WebSocket.OPEN) return;
  ws = new WebSocket(WS_URL);

  ws.addEventListener("open", () => {
    reconnectDelay = 1000;
    statusLine.classList.remove("visible");
    sendRaw({ type: "history", limit: 50 });
    sendRaw({ type: "request_state" });
    sendRaw({ type: "sessions" });
  });

  ws.addEventListener("message", (event) => {
    const frame: ServerFrame = JSON.parse(event.data);
    handleFrame(frame);
  });

  ws.addEventListener("close", () => {
    statusLine.classList.add("visible");
    statusText.textContent = `Offline — retry in ${reconnectDelay / 1000}s`;
    setTimeout(connect, reconnectDelay);
    reconnectDelay = Math.min(reconnectDelay * 2, MAX_RECONNECT);
  });
}

function sendRaw(obj: Record<string, unknown>): void {
  if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(obj));
}

function handleFrame(frame: ServerFrame): void {
  const sid = frame.session_id || frame.stream_id || "";

  switch (frame.type) {
    // ── New protocol ──
    case "transcript_entry":
      if (frame.variant && sid) addTranscriptEntry(sid, frame.variant, (frame as Record<string, unknown>).ts as string);
      break;
    case "transcript":
      if (frame.entries && sid) {
        const view = ensureSession(sid);
        view.transcriptContainer.innerHTML = "";
        for (const e of frame.entries) addTranscriptEntry(sid, e.variant, e.ts);
      }
      break;
    case "current_session":
      if (sid) { currentSessionId = sid; ensureSession(sid); selectSession(sid); }
      break;
    case "stage":
      currentStage = frame.stage || 0;
      updateStagePanel();
      break;
    case "sessions":
      if (frame.sessions) {
        for (const s of frame.sessions) ensureSession(s.id, s.id, s.kind);
        updateStagePanel();
      }
      break;

    // ── Old protocol ──
    case "message":
      if (frame.role && frame.text) {
        const role = frame.role;
        addLiveEntry("conversation", role, frame.text, frame.ts);
        addTranscriptEntry("conversation", { type: role === "user" ? "user" : "model", text: frame.text }, String(frame.ts || ""));
      }
      break;
    case "history":
      if (frame.messages) {
        for (const m of frame.messages) {
          addLiveEntry("conversation", m.role, m.text, m.ts);
          addTranscriptEntry("conversation", { type: m.role === "user" ? "user" : "model", text: m.text }, String(m.ts || ""));
        }
      }
      break;
    case "stream_created":
      if (frame.stream_id) ensureSession(frame.stream_id, frame.label, frame.stream_type);
      updateStagePanel();
      break;
    case "stream_status":
      if (frame.stream_id && frame.status) ensureSession(frame.stream_id);
      break;
    case "thinking":
      if (frame.stream_id && frame.content) {
        addTranscriptEntry(frame.stream_id, { type: "thinking", text: frame.content });
      }
      break;
    case "action":
      if (frame.stream_id && frame.action_type) {
        addTranscriptEntry(frame.stream_id, { type: "tool_call", tool: frame.action_type, arguments: {} }, "");
      }
      break;
    case "state_snapshot":
      if (frame.streams) {
        for (const [id, state] of Object.entries(frame.streams)) {
          ensureSession(id, state.label, state.stream_type);
        }
        updateStagePanel();
      }
      break;

    // ── Common ──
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

// ── Send ────────────────────────────────────────────────────────────────────

function sendMessage(): void {
  const text = messageInput.value.trim();
  if (!text) return;
  sendRaw({ type: "send", text });
  messageInput.value = "";
}

sendButton.addEventListener("click", sendMessage);
messageInput.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !e.isComposing) { e.preventDefault(); sendMessage(); }
});

// ── Tab handlers ────────────────────────────────────────────────────────────

tabStage.addEventListener("click", () => setTab("stage"));
tabSessions.addEventListener("click", () => setTab("sessions"));
tabLive.addEventListener("click", () => setSubTab("live"));
tabTranscript.addEventListener("click", () => setSubTab("transcript"));

// ── Boot ─────────────────────────────────────────────────────────────────────

try { connect(); } catch(e) {
  document.body.innerHTML = `<div style="padding:20px;color:red;">Failed: ${e}</div>`;
}
