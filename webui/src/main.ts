// IskIn Web UI — transcript-based protocol (2026-08-04).
// Transcript is on disk. WebUI requests what it needs.
// Tab Stage — session list. Tab Sessions — live/transcript sub-tabs.

const POLL_MS = 2000;
const API_BASE_KEY = "iskin-api-base";

interface SessionView {
  id: string;
  entries: TranscriptEntry[];
  container: HTMLDivElement;
  transcriptContainer: HTMLDivElement;
  row: HTMLDivElement;
  badge: HTMLSpanElement;
  labelEl: HTMLSpanElement;
  tools: string[];
  state: string;
  mode: string;
}

interface TranscriptEntry {
  variant: { type: string; text?: string; [k: string]: unknown };
  ts?: string;
  index?: number;
}

type ServerFrame = {
  type: string;
  session_id?: string;
  entries?: TranscriptEntry[];
  sessions?: Array<{ id: string; kind: string; label?: string; tools?: string[]; state?: string | null; mode?: string | null }>;
  stage?: number;
  text?: string;
};

const LOG = (...args: unknown[]) => console.log("[iskin]", ...args);

const sessions = new Map<string, SessionView>();
let currentSessionId = "";
// The dialogue session the UI last followed. When a stage advances it creates a
// new dialogue session; following it is what keeps the view on the session the
// user can actually talk to instead of a finished stage's transcript.
let followedDialogueId = "";
let currentStage = 0;
let activeTab: "stage" | "sessions" = "sessions";
let activeSubTab: "live" | "transcript" = "live";
let ws: WebSocket | null = null;
let pollTimer: number | undefined;
let reconnectDelay = 1000;
const MAX_RECONNECT = 30000;

const q = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const sessionList = q<HTMLElement>("stream-list");
const contentArea = q<HTMLDivElement>("content-area");
const tabStage = q<HTMLButtonElement>("tab-stage");
const tabSessions = q<HTMLButtonElement>("tab-sessions");
const tabLive = q<HTMLButtonElement>("tab-live");
const tabTranscript = q<HTMLButtonElement>("tab-transcript");
const stageInfo = q<HTMLElement>("stage-info");
const stageSwitch = q<HTMLElement>("stage-switch");
const stageSessions = q<HTMLElement>("stage-sessions");
const stagePanel = q<HTMLElement>("stage-panel");
const sessionsPanel = q<HTMLElement>("sessions-panel");
const messageInput = q<HTMLInputElement>("message-input");
const sendButton = q<HTMLButtonElement>("send-button");
const statusText = q<HTMLSpanElement>("status-text");
const statusLine = q<HTMLDivElement>("status-line");
const statusDismiss = q<HTMLButtonElement>("status-dismiss");
const connectionDot = q<HTMLSpanElement>("connection-dot");

// ── Session management ──────────────────────────────────────────────────────

function ensureSession(id: string, label?: string, kind?: string): SessionView {
  const existing = sessions.get(id);
  if (existing) {
    LOG("session already tracked:", id);
    return existing;
  }

  LOG("new session:", id, label, kind);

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
    entries: [],
    container,
    transcriptContainer,
    row,
    badge,
    labelEl,
    tools: [],
    state: "",
    mode: "",
  };
  sessions.set(id, view);
  sessionList.appendChild(row);
  contentArea.appendChild(container);
  contentArea.appendChild(transcriptContainer);
  LOG("total tracked sessions:", sessions.size);
  return view;
}

/** Reflect tools/state/mode on the session row: classes + hover tooltip. */
function applyRowMeta(view: SessionView): void {
  view.row.classList.toggle("running", view.state === "running");
  view.row.classList.toggle("dialogue", view.mode === "dialogue");
  const label = view.labelEl.textContent || view.id;
  const tools = view.tools.length
    ? `tools (${view.tools.length}): ${view.tools.join(", ")}`
    : "tools: none";
  const mode = view.mode === "dialogue" ? "dialogue (you can talk here)" : view.mode || "unknown";
  view.row.title = `${label}\n${mode}\n${view.state || "unknown"}\n${tools}`;
}

function selectSession(id: string): void {
  LOG("select session:", id);
  currentSessionId = id;
  for (const [sid, view] of sessions) {
    const sel = sid === id;
    view.row.classList.toggle("selected", sel);
    view.container.classList.toggle(
      "selected",
      sel && activeSubTab === "live",
    );
    view.transcriptContainer.classList.toggle(
      "selected",
      sel && activeSubTab === "transcript",
    );
  }
  requestTranscript(id);
}

// ── Render ───────────────────────────────────────────────────────────────────

function liveRole(variantType: string): string | null {
  // Returns "user", "agent", or null (skip — not shown in live view).
  if (variantType === "user") return "user";
  if (variantType === "model_message" || variantType === "model_tool_calls") return "agent";
  return null; // thinking, system, tool, facts, compaction — transcript-only
}

function renderLive(view: SessionView, text: string, role: string, ts?: string, entry?: TranscriptEntry): void {
  const div = document.createElement("div");
  div.className = `message ${role}`;
  // When model has tool_calls but empty text, render tool names.
  let displayText = text;
  if (role === "agent" && !displayText && entry?.variant?.tool_calls) {
    const calls: Array<{function?: {name?: string}}> = entry.variant.tool_calls as Array<{function?: {name?: string}}>;
    displayText = `[calling: ${calls.map(c => c.function?.name || "?").join(", ")}]`;
  }
  div.textContent = displayText;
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
  if (v.type === "model_tool_calls") {
    const calls: Array<{function?: {name?: string; arguments?: string}; id?: string}> = v.tool_calls as Array<{function?: {name?: string; arguments?: string}; id?: string}> || [];
    if (calls.length === 1 && calls[0].function) {
      const f = calls[0].function;
      let args: Record<string, unknown> = {};
      try { args = JSON.parse(f.arguments || "{}"); } catch { /* raw string */ }
      const argsStr = JSON.stringify(args, null, 2);
      text = `${f.name}\n${argsStr}`;
    } else {
      text = calls.map(c => {
        const f = c.function;
        let args: Record<string, unknown> = {};
        try { args = JSON.parse(f?.arguments || "{}"); } catch { /* raw */ }
        return `${f?.name || "?"}: ${JSON.stringify(args)}`;
      }).join("\n---\n");
    }
  } else if (v.type === "tool_result") {
    const tool = (v.tool as string) || "?";
    const out = (v.output as string) || "";
    const err = (v.error as string) || "";
    text = v.ok ? `Action ${tool}: ${out || err}` : `Action ${tool} error: ${err || out}`;
  }
  content.textContent = text;
  div.appendChild(content);
  view.transcriptContainer.appendChild(div);
}

function applyTranscript(view: SessionView, entries: TranscriptEntry[]): void {
  LOG("apply transcript:", view.id, entries.length, "entries");

  // If the transcript shrank (compaction dropped old messages), the
  // append-only diff below would leave stale DOM behind — wipe and re-render.
  if (entries.length < view.entries.length) {
    LOG("transcript shrank — full re-render");
    view.entries = [];
    view.container.innerHTML = "";
    view.transcriptContainer.innerHTML = "";
  }

  const prevCount = view.entries.length;
  if (prevCount === entries.length) {
    LOG("transcript unchanged, skipping render");
    return;
  }

  // Only render new entries, don't wipe existing DOM.
  const newEntries = entries.slice(prevCount);
  view.entries = entries;

  LOG("rendering", newEntries.length, "new entries");
  for (const e of newEntries) {
    const v = e.variant;
    const lr = liveRole(v.type);
    if (lr) {
      renderLive(view, (v.text as string) || "", lr, e.ts, e);
    }
    renderTranscript(view, e);
  }
}

// ── Stage panel ──────────────────────────────────────────────────────────────

function buildStageSwitch(): void {
  stageSwitch.innerHTML = "";
  for (let i = 0; i <= 5; i++) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "stage-btn";
    btn.textContent = `Stage ${i}`;
    btn.dataset.stage = String(i);
    btn.addEventListener("click", () => {
      LOG("switch to stage", i);
      currentStage = i;
      updateStageDisplay();
      send({ type: "set_stage", stage: i });
    });
    stageSwitch.appendChild(btn);
  }
  updateStageDisplay();
}

function updateStageDisplay(): void {
  stageInfo.textContent = `Stage ${currentStage}`;
  stageSwitch.querySelectorAll("button").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.stage === String(currentStage));
  });
}

function updateStagePanel(): void {
  LOG("update stage panel:", sessions.size, "sessions");
  stageSessions.innerHTML = "";
  for (const [id, view] of sessions) {
    const div = document.createElement("div");
    div.className = "stage-session-row";

    const head = document.createElement("div");
    head.className = "stage-session-head";
    head.textContent = view.labelEl.textContent || id;
    if (view.mode === "dialogue") {
      const marker = document.createElement("span");
      marker.className = "stage-session-mode";
      marker.textContent = "dialogue";
      head.appendChild(marker);
    }
    if (view.state) {
      const state = document.createElement("span");
      state.className = `stage-session-state ${view.state}`;
      state.textContent = view.state;
      head.appendChild(state);
    }
    div.appendChild(head);

    // Operator-facing tool list: the LLM gets tools via the API tools array,
    // so this is the only place they are visible.
    const tools = document.createElement("div");
    tools.className = "stage-session-tools";
    tools.textContent = view.tools.length
      ? view.tools.join(", ")
      : "no tools";
    div.appendChild(tools);

    div.addEventListener("click", () => {
      selectSession(id);
      setTab("sessions");
    });
    stageSessions.appendChild(div);
  }
}

// ── Tabs ─────────────────────────────────────────────────────────────────────

function setTab(tab: "stage" | "sessions"): void {
  LOG("set tab:", tab);
  activeTab = tab;
  tabStage.classList.toggle("active", tab === "stage");
  tabSessions.classList.toggle("active", tab === "sessions");
  stagePanel.classList.toggle("visible", tab === "stage");
  sessionsPanel.classList.toggle("hidden", tab !== "sessions");
  if (tab === "stage") updateStagePanel();
}

function setSubTab(sub: "live" | "transcript"): void {
  LOG("set subtab:", sub);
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

// ── Network ──────────────────────────────────────────────────────────────────

function defaultApiBase(): string {
  // The server serves this UI, so the page's own origin is the right
  // endpoint. For file:// there is no usable origin — fall back to the
  // default port.
  const proto = window.location.protocol;
  if (proto === "http:" || proto === "https:") {
    return window.location.origin;
  }
  return "http://127.0.0.1:8080";
}

function resolveApiBase(): string {
  return localStorage.getItem(API_BASE_KEY) || defaultApiBase();
}

function wsUrlFrom(base: string): string {
  // http(s)://host:port → ws(s)://host:port/ws
  return base.replace(/\/+$/, "").replace(/^http/i, "ws") + "/ws";
}

/** Connection indicator: yellow while connecting, green up, red down. */
function setConnectionDot(state: "connecting" | "connected" | "disconnected"): void {
  connectionDot.classList.toggle("connected", state === "connected");
  connectionDot.classList.toggle("disconnected", state === "disconnected");
  connectionDot.title = state;
}

function connect(): void {
  const wsUrl = wsUrlFrom(resolveApiBase());
  LOG("connecting to", wsUrl);
  if (ws && ws.readyState === WebSocket.OPEN) {
    LOG("already connected");
    return;
  }
  setConnectionDot("connecting");
  ws = new WebSocket(wsUrl);

  ws.addEventListener("open", () => {
    LOG("ws open, delay:", reconnectDelay, "ms");
    reconnectDelay = 1000;
    statusLine.classList.remove("visible");
    setConnectionDot("connected");
    LOG("requesting sessions list");
    send({ type: "sessions" });
    send({ type: "stage" });
    startPolling();
  });

  ws.addEventListener("message", (event) => {
    try {
      handleFrame(JSON.parse(event.data));
    } catch (e) {
      LOG("ws parse error:", e);
    }
  });

  ws.addEventListener("close", () => {
    LOG("ws closed, reconnecting in", reconnectDelay / 1000, "s");
    stopPolling();
    setConnectionDot("disconnected");
    statusLine.classList.add("visible");
    statusText.textContent = `Offline — retry in ${reconnectDelay / 1000}s`;
    setTimeout(connect, reconnectDelay);
    reconnectDelay = Math.min(reconnectDelay * 2, MAX_RECONNECT);
  });

  ws.addEventListener("error", (e) => {
    LOG("ws error:", e);
  });
}

function setupApiBaseInput(): void {
  const input = q<HTMLInputElement>("api-base");
  input.value = resolveApiBase();

  const apply = () => {
    const base = (input.value.trim() || defaultApiBase()).replace(/\/+$/, "");
    input.value = base;
    localStorage.setItem(API_BASE_KEY, base);
    // Reset backoff and drop the current socket — the close handler
    // reconnects to the new endpoint.
    reconnectDelay = 1000;
    if (ws) {
      ws.close();
    } else {
      connect();
    }
  };

  input.addEventListener("change", apply);
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.isComposing) apply();
  });
}

function send(obj: Record<string, unknown>): void {
  if (ws && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify(obj));
  } else {
    LOG("ws not open, couldn't send:", obj.type);
  }
}

function requestTranscript(id: string): void {
  LOG("request transcript:", id);
  send({ type: "transcript", session_id: id, limit: 200 });
}

function startPolling(): void {
  stopPolling();
  LOG("start polling every", POLL_MS, "ms, current:", currentSessionId || "(none)");
  pollTimer = window.setInterval(() => {
    // Re-fetch the session list too, so sessions created after page load
    // (e.g. Stage 1 strategy sessions) appear without a full reload.
    send({ type: "sessions" });
    send({ type: "stage" });
    if (currentSessionId) requestTranscript(currentSessionId);
  }, POLL_MS);
}

function stopPolling(): void {
  if (pollTimer !== undefined) {
    LOG("stop polling");
    clearInterval(pollTimer);
    pollTimer = undefined;
  }
}

/**
 * Keep the view on the session the user can actually talk to.
 *
 * Every stage creates exactly one `dialogue` session (Stage 0/1/2/3/5 dialogue,
 * Stage 4 orchestrator); everything else is internal work. When a stage
 * advances, a new dialogue session appears — follow it, otherwise the user
 * keeps staring at the finished stage's transcript. A manual selection is
 * respected until the next stage brings up its own dialogue session.
 */
function followActiveDialogue(
  list: Array<{ id: string; mode?: string | null }>,
): void {
  const dialogues = list.filter((s) => s.mode === "dialogue").map((s) => s.id);
  // Server sorts by id, so the last dialogue is the furthest stage reached.
  const active = dialogues.length ? dialogues[dialogues.length - 1] : "";

  if (active && active !== followedDialogueId) {
    LOG("following dialogue session:", active);
    followedDialogueId = active;
    selectSession(active);
    return;
  }
  // No dialogue session yet (or none at all): fall back to the first session
  // so the UI is never blank.
  if (!currentSessionId && list.length > 0) {
    selectSession(list[0].id);
  }
}

function handleFrame(frame: ServerFrame): void {
  LOG("frame:", frame.type);

  switch (frame.type) {
    case "sessions":
      if (frame.sessions) {
        LOG("got sessions list:", frame.sessions.length, frame.sessions);
        if (frame.sessions.length === 0) {
          LOG("WARNING: server returned 0 sessions — no session persisted to disk yet");
        }
        for (const s of frame.sessions) {
          const view = ensureSession(s.id, s.label || s.id, s.kind);
          // Tools, state and mode arrive with every poll — refresh them.
          view.tools = s.tools ?? [];
          view.state = s.state ?? "";
          view.mode = s.mode ?? "";
          applyRowMeta(view);
        }
        updateStagePanel();
        followActiveDialogue(frame.sessions);
      } else {
        LOG("WARNING: sessions frame has no 'sessions' field");
      }
      break;

    case "transcript":
      if (frame.session_id && frame.entries) {
        LOG("got transcript:", frame.session_id, frame.entries.length, "entries");
        const view = ensureSession(frame.session_id);
        applyTranscript(view, frame.entries);
      }
      break;

    case "stage":
      if (typeof frame.stage === "number") {
        currentStage = frame.stage;
        updateStageDisplay();
      }
      break;

    default:
      LOG("unknown frame type:", frame.type);
      break;
  }
}

// ── Send ─────────────────────────────────────────────────────────────────────

function sendMessage(): void {
  const text = messageInput.value.trim();
  if (!text || !currentSessionId) {
    LOG("cannot send: text=", !!text, "session=", currentSessionId);
    return;
  }
  LOG("send message to", currentSessionId, ":", text.slice(0, 50));
  send({ type: "send", session_id: currentSessionId, text });
  messageInput.value = "";
  // Poll immediately to see the response.
  setTimeout(() => requestTranscript(currentSessionId), 500);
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
statusDismiss.addEventListener("click", () => statusLine.classList.remove("visible"));

// ── Boot ─────────────────────────────────────────────────────────────────────

LOG("boot: IskIn Web UI v2");
try {
  setupApiBaseInput();
  buildStageSwitch();
  connect();
} catch (e) {
  LOG("boot error:", e);
  document.body.innerHTML = `<div style="padding:20px;color:red;">Failed: ${e}</div>`;
}
