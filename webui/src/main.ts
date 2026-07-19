// IskIn chat UI — typed WebSocket client for the WS protocol
// (docs/design/interface.md). No frameworks, no bundlers, no polling.
//
// M-thinking: renders ALL streams (Conversation, Main, Impl) in a two-panel
// layout — a stream list on the left, the selected stream's live content
// (chat messages, thinking blocks, actions, status changes) on the right.

// --- Protocol types (mirror docs/design/interface.md) ---

/** Chat participant. `"user"` is the human, `"iskin"` is the agent. */
type Role = "user" | "iskin";

/** A single chat message as carried by the protocol. */
interface WsChatMessage {
  id: string | number;
  text: string;
  role: Role;
  ts: number;
}

// --- Transcript types (mirror crates/iskin_types/src/transcript.rs) ---

/** A single message in a session transcript — mirrors Rust MessageVariant. */
interface TranscriptMessageJson {
  index: number;
  ts: string;
  variant: {
    type: string;  // "thinking" | "tool_call" | "tool_result" | "compaction" | "facts" | "system" | "user" | "model" | "tool"
    text?: string;
    tool?: string;
    ok?: boolean;
    output?: string;
    error?: string;
    arguments?: unknown;
    items?: Array<{ fact_id: string; content: string }>;
  };
}

/** Full transcript returned by GET /api/stream/:id/transcript. */
interface TranscriptJson {
  messages: TranscriptMessageJson[];
  pinned: TranscriptMessageJson[];
  goal: string;
}

/** Client -> Server: submit a user message. */
interface WsSendFrame {
  type: "send";
  text: string;
}

/** Client -> Server: request the last `limit` messages. */
interface WsHistoryRequestFrame {
  type: "history";
  limit: number;
}

/** Client -> Server: ask for the current lifecycle state of every stream.
 * Sent right after (re)connecting: stream events have no backlog, so this
 * is the only way to recover state produced before the connection existed. */
interface WsRequestStateFrame {
  type: "request_state";
}

type ClientFrame = WsSendFrame | WsHistoryRequestFrame | WsRequestStateFrame;

/** Server -> Client: a single chat message (either direction). */
interface WsMessageFrame extends WsChatMessage {
  type: "message";
}

/** Server -> Client: response to a history request. */
interface WsHistoryFrame {
  type: "history";
  messages: WsChatMessage[];
}

/** Server -> Client: error notification. */
interface WsErrorFrame {
  type: "error";
  text: string;
}

/** Server -> Client: transient processing status ("thinking..."). */
interface WsStatusFrame {
  type: "status";
  text: string;
}

/** Server -> Client: a new stream (Conversation / Main / Impl) exists. */
interface WsStreamCreatedFrame {
  type: "stream_created";
  stream_id: string;
  label: string;
  stream_type: string;
}

/** Server -> Client: a stream changed lifecycle status. */
interface WsStreamStatusFrame {
  type: "stream_status";
  stream_id: string;
  status: "created" | "waiting" | "running" | "completed" | "failed" | "escalated";
  summary?: string;
  reason?: string;
  question?: string;
}

/** Server -> Client: reasoning/thinking text produced within a stream. */
interface WsThinkingFrame {
  type: "thinking";
  stream_id: string;
  content: string;
  step?: number;
}

/** Server -> Client: an executed action within a stream. */
interface WsActionFrame {
  type: "action";
  stream_id: string;
  step: number;
  action_type: string;
  detail: string;
}

/** Server -> Client: current lifecycle of every known stream, answering a
 * `request_state` frame. */
interface WsStateSnapshotFrame {
  type: "state_snapshot";
  streams: Record<string, { label: string; stream_type: string; lifecycle: string }>;
}

/** Server -> Client: one API interaction log line. */
interface WsLogLineFrame {
  type: "log_line";
  text: string;
}

type ServerFrame =
  | WsMessageFrame
  | WsHistoryFrame
  | WsErrorFrame
  | WsStatusFrame
  | WsStreamCreatedFrame
  | WsStreamStatusFrame
  | WsThinkingFrame
  | WsActionFrame
  | WsStateSnapshotFrame
  | WsLogLineFrame;

const KNOWN_FRAME_TYPES = new Set<string>([
  "message",
  "history",
  "error",
  "status",
  "stream_created",
  "stream_status",
  "thinking",
  "action",
  "state_snapshot",
  "log_line",
]);

// --- Constants ---

const DEFAULT_API_BASE = "http://127.0.0.1:8080";
const API_BASE_STORAGE_KEY = "iskin-api-base";
const HISTORY_LIMIT = 50;
const RECONNECT_BASE_DELAY_MS = 1000;
const RECONNECT_MAX_DELAY_MS = 30000;
const CONVERSATION_STREAM_ID = "conversation";
const MAIN_STREAM_ID = "main";

// --- DOM handles ---

function requireElement<T extends HTMLElement>(id: string): T {
  const element = document.getElementById(id);
  if (element === null) {
    throw new Error(`Required element #${id} is missing from index.html`);
  }
  return element as T;
}

const streamListContainer = requireElement<HTMLElement>("stream-list");
const contentArea = requireElement<HTMLDivElement>("content-area");
const tabLive = requireElement<HTMLButtonElement>("tab-live");
const tabTranscript = requireElement<HTMLButtonElement>("tab-transcript");
const tabLogs = requireElement<HTMLButtonElement>("tab-logs");
const messageInput = requireElement<HTMLInputElement>("message-input");
const sendButton = requireElement<HTMLButtonElement>("send-button");
const apiBaseInput = requireElement<HTMLInputElement>("api-base");
const statusLine = requireElement<HTMLDivElement>("status-line");
const statusText = requireElement<HTMLSpanElement>("status-text");
const statusDismiss = requireElement<HTMLButtonElement>("status-dismiss");

// Log panel elements
const logPanel = requireElement<HTMLDivElement>("log-panel");
const logContainer = requireElement<HTMLDivElement>("log-container");
const logClearBtn = requireElement<HTMLButtonElement>("log-clear");
const logCopyBtn = requireElement<HTMLButtonElement>("log-copy");
const logCount = requireElement<HTMLSpanElement>("log-count");
const logAutoscrollCheck = requireElement<HTMLInputElement>("log-autoscroll-check");

// --- Status line (errors + transient "thinking..." states, dismissible) ---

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
  // The endpoint changed: drop the old connection and dial the new one.
  reconnectNow();
});

/** Derive the WS endpoint from the (HTTP-style) API base input. */
function wsUrl(): string {
  const base = apiBaseInput.value.replace(/\/+$/, "");
  const wsBase = base.replace(/^https:\/\//i, "wss://").replace(/^http:\/\//i, "ws://");
  return `${wsBase}/ws`;
}

// --- Stream registry ---

type StreamLifecycle = "pending" | "waiting" | "running" | "completed" | "failed" | "escalated";

interface StreamView {
  id: string;
  label: string;
  streamType: string;
  lifecycle: StreamLifecycle;
  row: HTMLDivElement;
  icon: HTMLSpanElement;
  labelEl: HTMLSpanElement;
  content: HTMLDivElement;
  transcriptContent: HTMLDivElement;
}

const streams = new Map<string, StreamView>();
let selectedStreamId: string = CONVERSATION_STREAM_ID;

// --- View mode: "live" shows WS streamed content, "transcript" shows the full log ---
type ViewMode = "live" | "transcript" | "logs";
let viewMode: ViewMode = "live";
let transcriptPollTimer: number | undefined;

/** True when the next renderTranscript should always scroll to bottom
  * (tab switch, stream switch, initial open). Consumed and reset on use. */
let transcriptForceScroll = false;

/** True if the element is within 5 px of its scroll bottom. */
function isScrolledToBottom(element: HTMLElement): boolean {
  return element.scrollHeight - element.scrollTop - element.clientHeight < 5;
}

function setViewMode(mode: ViewMode): void {
  viewMode = mode;
  tabLive.classList.toggle("active", mode === "live");
  tabTranscript.classList.toggle("active", mode === "transcript");
  tabLogs.classList.toggle("active", mode === "logs");

  // Show/hide main content vs log panel.
  logPanel.classList.toggle("visible", mode === "logs");

  // Hide all stream content/transcript when in logs mode.
  for (const view of streams.values()) {
    view.content.classList.toggle("selected", mode === "live" && view.id === selectedStreamId);
    view.transcriptContent.classList.toggle(
      "selected",
      mode === "transcript" && view.id === selectedStreamId,
    );
  }

  if (mode === "logs") {
    stopTranscriptPolling();
    logContainer.scrollTop = logContainer.scrollHeight;
  } else if (mode === "transcript") {
    transcriptForceScroll = true;
    const view = streams.get(selectedStreamId);
    if (view !== undefined) {
      refreshStreamDisplay(view);
      startTranscriptPolling(view);
    }
  }
}

tabLive.addEventListener("click", () => setViewMode("live"));
tabTranscript.addEventListener("click", () => setViewMode("transcript"));
tabLogs.addEventListener("click", () => setViewMode("logs"));

const LIFECYCLE_ICONS: Record<StreamLifecycle, string> = {
  pending: "○",
  waiting: "◌",
  running: "●",
  completed: "✓",
  failed: "✗",
  escalated: "?",
};

function ensureStream(id: string, label: string, streamType: string): StreamView {
  const existing = streams.get(id);
  if (existing !== undefined) {
    // A stream_created frame may carry a better label than the placeholder.
    if (label !== "" && existing.labelEl.textContent !== label) {
      existing.label = label;
      existing.labelEl.textContent = label;
      existing.row.title = label;
    }
    return existing;
  }

  const row = document.createElement("div");
  row.className = "stream-row";
  row.title = label;

  const icon = document.createElement("span");
  icon.className = "stream-icon pending";
  icon.textContent = LIFECYCLE_ICONS.pending;
  row.appendChild(icon);

  const badge = document.createElement("span");
  badge.className = "stream-badge";
  badge.textContent = streamType;
  row.appendChild(badge);

  const labelEl = document.createElement("span");
  labelEl.className = "stream-label";
  labelEl.textContent = label;
  row.appendChild(labelEl);

  const content = document.createElement("div");
  content.className = "stream-content";
  content.dataset.streamId = id;

  const transcriptContent = document.createElement("div");
  transcriptContent.className = "stream-transcript";
  transcriptContent.dataset.streamId = id;

  const view: StreamView = {
    id,
    label,
    streamType,
    lifecycle: "pending",
    row,
    icon,
    labelEl,
    content,
    transcriptContent,
  };
  row.addEventListener("click", () => selectStream(id));
  streams.set(id, view);
  streamListContainer.appendChild(row);
  contentArea.appendChild(content);
  contentArea.appendChild(transcriptContent);

  if (id === selectedStreamId) {
    row.classList.add("selected");
    content.classList.add("selected");
  }
  return view;
}

function selectStream(id: string): void {
  const target = streams.get(id);
  if (target === undefined) {
    return;
  }
  selectedStreamId = id;
  for (const view of streams.values()) {
    const isSelected = view.id === id;
    view.row.classList.toggle("selected", isSelected);
    view.content.classList.toggle("selected", isSelected && viewMode === "live");
    view.transcriptContent.classList.toggle("selected", isSelected && viewMode === "transcript");
  }
  // If in transcript mode, fetch transcript for newly selected stream.
  if (viewMode === "transcript") {
    transcriptForceScroll = true;
    refreshStreamDisplay(target);
    startTranscriptPolling(target);
  } else {
    stopTranscriptPolling();
    target.content.scrollTop = target.content.scrollHeight;
  }
}

function refreshStreamDisplay(view: StreamView): void {
  view.content.classList.toggle("selected", viewMode === "live" && view.id === selectedStreamId);
  view.transcriptContent.classList.toggle(
    "selected",
    viewMode === "transcript" && view.id === selectedStreamId,
  );
  if (viewMode === "transcript" && view.id === selectedStreamId) {
    fetchTranscript(view.id);
  }
}

// --- Transcript fetch & render ---

function transcriptApiBase(): string {
  return apiBaseInput.value.replace(/\/+$/, "");
}

async function fetchTranscript(streamId: string): Promise<void> {
  const url = `${transcriptApiBase()}/api/stream/${encodeURIComponent(streamId)}/transcript`;
  let data: TranscriptJson;
  try {
    const resp = await fetch(url);
    if (!resp.ok) {
      console.warn(`Transcript fetch ${streamId}: HTTP ${resp.status}`);
      return;
    }
    data = await resp.json() as TranscriptJson;
  } catch (err) {
    console.warn(`Transcript fetch ${streamId}:`, describeError(err));
    return;
  }
  renderTranscript(streamId, data);
}

function renderTranscript(streamId: string, transcript: TranscriptJson): void {
  const view = streams.get(streamId);
  if (view === undefined) {
    return;
  }
  const container = view.transcriptContent;
  container.innerHTML = "";

  // Pinned entries section.
  if (transcript.pinned.length > 0) {
    const pinnedHeader = document.createElement("div");
    pinnedHeader.className = "transcript-section-header";
    pinnedHeader.textContent = "Pinned context";
    container.appendChild(pinnedHeader);

    for (const entry of transcript.pinned) {
      container.appendChild(renderTranscriptEntry(entry));
    }
  }

  // Goal
  if (transcript.goal) {
    const goalDiv = document.createElement("div");
    goalDiv.className = "transcript-goal";
    goalDiv.textContent = `GOAL: ${transcript.goal}`;
    container.appendChild(goalDiv);
  }

  // Messages
  if (transcript.messages.length > 0) {
    const entriesHeader = document.createElement("div");
    entriesHeader.className = "transcript-section-header";
    entriesHeader.textContent = `Messages (${transcript.messages.length})`;
    container.appendChild(entriesHeader);

    for (const msg of transcript.messages) {
      container.appendChild(renderTranscriptEntry(msg));
    }
  } else if (transcript.pinned.length === 0 && !transcript.goal) {
    const empty = document.createElement("div");
    empty.className = "transcript-empty";
    empty.textContent = "No transcript entries yet.";
    container.appendChild(empty);
  }

  const shouldScroll = transcriptForceScroll || isScrolledToBottom(container);
  transcriptForceScroll = false;

  if (view.id === selectedStreamId && viewMode === "transcript" && shouldScroll) {
    container.scrollTop = container.scrollHeight;
  }
}

function renderTranscriptEntry(msg: TranscriptMessageJson): HTMLDivElement {
  const v = msg.variant;
  const vtype = v.type;
  let cssRole: string;
  let badgeText: string;
  let contentText: string;

  switch (vtype) {
    case "thinking":
      cssRole = "role-model";
      badgeText = "Think";
      contentText = v.text || "";
      break;
    case "tool_call":
      cssRole = "role-model";
      badgeText = "Call";
      contentText = `${v.tool || "?"}(${JSON.stringify(v.arguments ?? {})})`;
      break;
    case "tool_result":
      cssRole = "role-tool";
      badgeText = v.ok ? "OK" : "ERR";
      contentText = v.output || v.error || "";
      break;
    case "compaction":
      cssRole = "role-system";
      badgeText = "Comp";
      contentText = v.text || "";
      break;
    case "facts":
      cssRole = "role-system";
      badgeText = "Facts";
      contentText = (v.items || []).map((it) => `- [${it.fact_id}] ${it.content}`).join("\n");
      break;
    case "system":
      cssRole = "role-system";
      badgeText = "System";
      contentText = v.text || "";
      break;
    case "user":
      cssRole = "role-user";
      badgeText = "User";
      contentText = v.text || "";
      break;
    case "model":
      cssRole = "role-model";
      badgeText = "Model";
      contentText = v.text || "";
      break;
    case "tool":
      cssRole = "role-tool";
      badgeText = "Tool";
      contentText = v.text || "";
      break;
    default:
      cssRole = "role-system";
      badgeText = vtype;
      contentText = v.text || JSON.stringify(v);
  }

  const div = document.createElement("div");
  div.className = `transcript-entry ${cssRole}`;

  const badge = document.createElement("span");
  badge.className = "transcript-role-badge";
  badge.textContent = badgeText;
  div.appendChild(badge);

  if (msg.ts) {
    const time = document.createElement("span");
    time.className = "transcript-ts";
    const date = new Date(msg.ts);
    if (!Number.isNaN(date.getTime())) {
      time.textContent = date.toLocaleTimeString();
    }
    div.appendChild(time);
  }

  const content = document.createElement("pre");
  content.className = "transcript-content";
  content.textContent = contentText;
  div.appendChild(content);

  return div;
}

// --- Transcript auto-refresh polling ---

function startTranscriptPolling(view: StreamView): void {
  stopTranscriptPolling();
  // Only poll for running/waiting streams.
  if (view.lifecycle !== "running" && view.lifecycle !== "waiting" && view.lifecycle !== "pending") {
    return;
  }
  transcriptPollTimer = window.setInterval(() => {
    if (viewMode !== "transcript") {
      stopTranscriptPolling();
      return;
    }
    const currentView = streams.get(selectedStreamId);
    if (currentView === undefined || currentView.id !== view.id) {
      stopTranscriptPolling();
      return;
    }
    fetchTranscript(view.id);
  }, 2000);
}

function stopTranscriptPolling(): void {
  if (transcriptPollTimer !== undefined) {
    window.clearInterval(transcriptPollTimer);
    transcriptPollTimer = undefined;
  }
}

function setStreamLifecycle(view: StreamView, lifecycle: StreamLifecycle): void {
  const wasRunning = view.lifecycle === "running";
  view.lifecycle = lifecycle;
  view.icon.textContent = LIFECYCLE_ICONS[lifecycle];
  view.icon.className = `stream-icon ${lifecycle === "completed" ? "done" : lifecycle}`;
  view.row.classList.toggle("completed", lifecycle === "completed");

  // If became running (or was running and still is), start transcript polling.
  if (lifecycle === "running" || lifecycle === "waiting") {
    if (!wasRunning && view.id === selectedStreamId && viewMode === "transcript") {
      startTranscriptPolling(view);
    }
  } else if (lifecycle === "completed" || lifecycle === "failed" || lifecycle === "escalated") {
    // Fetch one last time, then stop polling.
    if (view.id === selectedStreamId && viewMode === "transcript") {
      fetchTranscript(view.id);
      stopTranscriptPolling();
    }
  }
}

/** Resolve a stream for an event, auto-creating a placeholder when the
 * `stream_created` frame was missed (e.g. client connected mid-run). */
function streamForEvent(streamId: string): StreamView {
  const streamType = streamId.startsWith("impl_")
    ? "impl"
    : streamId === MAIN_STREAM_ID
      ? "main"
      : streamId === CONVERSATION_STREAM_ID
        ? "conversation"
        : "stream";
  return ensureStream(streamId, streamId, streamType);
}

function appendToStream(view: StreamView, element: HTMLElement): void {
  view.content.appendChild(element);
  if (view.id === selectedStreamId) {
    view.content.scrollTop = view.content.scrollHeight;
  }
}

// --- API Log panel ---

interface LogLine {
  text: string;
  ts: number;
}

const MAX_LOG_LINES = 5000;
const logLines: LogLine[] = [];

function appendLogLine(text: string): void {
  const ts = Date.now();
  logLines.push({ text, ts });
  if (logLines.length > MAX_LOG_LINES) {
    logLines.splice(0, logLines.length - MAX_LOG_LINES);
  }

  // Determine CSS class from prefix.
  let cssClass = "";
  if (text.startsWith("\u2192 REQ")) {
    cssClass = "req";
  } else if (text.startsWith("\u2190 RES")) {
    cssClass = "res";
  } else if (text.startsWith("\u2190 ERR")) {
    cssClass = "err";
  }

  const line = document.createElement("div");
  line.className = `log-line ${cssClass}`;
  const time = document.createElement("span");
  time.className = "log-time";
  time.textContent = new Date(ts).toLocaleTimeString();
  line.appendChild(time);
  line.appendChild(document.createTextNode(text));
  logContainer.appendChild(line);

  // Trim old DOM nodes.
  while (logContainer.children.length > MAX_LOG_LINES) {
    logContainer.firstChild?.remove();
  }

  if (logAutoscrollCheck.checked) {
    logContainer.scrollTop = logContainer.scrollHeight;
  }

  logCount.textContent = `${logLines.length} lines`;
}

logClearBtn.addEventListener("click", () => {
  logLines.length = 0;
  logContainer.innerHTML = "";
  logCount.textContent = "0 lines";
});

logCopyBtn.addEventListener("click", async () => {
  const text = logLines.map((l) => l.text).join("\n");
  try {
    await navigator.clipboard.writeText(text);
    showStatus("Logs copied to clipboard");
  } catch {
    showStatus("Failed to copy logs");
  }
});

// --- Rendering ---

// Guards against double-render: a message can arrive both in the initial
// history snapshot and as a live `message` frame queued around the same time.
const renderedMessageIds = new Set<string>();

function formatTimestamp(ts: number): string {
  // The protocol does not pin the epoch unit; values >= 1e12 are clearly
  // milliseconds, anything smaller is treated as seconds.
  const millis = ts >= 1e12 ? ts : ts * 1000;
  const parsed = new Date(millis);
  return Number.isNaN(parsed.getTime()) ? String(ts) : parsed.toLocaleTimeString();
}

function renderMessage(message: WsChatMessage): void {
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

  const conversation = ensureStream(
    CONVERSATION_STREAM_ID,
    "User Conversation",
    "conversation",
  );
  appendToStream(conversation, bubble);
}

function renderThinking(frame: WsThinkingFrame): void {
  const view = streamForEvent(frame.stream_id);
  const block = document.createElement("div");
  block.className = "thinking-block";
  if (frame.step !== undefined && frame.step !== null) {
    const step = document.createElement("span");
    step.className = "thinking-step";
    step.textContent = `step ${frame.step} — thinking`;
    block.appendChild(step);
  }
  block.appendChild(document.createTextNode(frame.content));
  appendToStream(view, block);
}

function renderAction(frame: WsActionFrame): void {
  const view = streamForEvent(frame.stream_id);
  const block = document.createElement("div");
  block.className = "action-block";
  const type = document.createElement("span");
  type.className = "action-type";
  type.textContent = frame.action_type;
  block.appendChild(type);
  block.appendChild(document.createTextNode(` ${frame.detail}`));
  appendToStream(view, block);
}

function renderStreamStatus(frame: WsStreamStatusFrame): void {
  const view = streamForEvent(frame.stream_id);
  let lifecycle: StreamLifecycle;
  let text: string;
  switch (frame.status) {
    case "waiting":
      lifecycle = "waiting";
      text = "waiting…";
      break;
    case "running":
      lifecycle = "running";
      text = "running…";
      break;
    case "completed":
      lifecycle = "completed";
      text = `completed: ${frame.summary ?? ""}`;
      break;
    case "failed":
      lifecycle = "failed";
      text = `failed: ${frame.reason ?? ""}`;
      break;
    case "escalated":
      lifecycle = "escalated";
      text = `needs input: ${frame.question ?? ""}`;
      break;
    default:
      lifecycle = "pending";
      text = "created";
      break;
  }
  setStreamLifecycle(view, lifecycle);
  // "running…" markers for every step would spam the panel; only terminal
  // states leave a visible trace in the content.
  if (lifecycle !== "running" && lifecycle !== "pending" && lifecycle !== "waiting") {
    const block = document.createElement("div");
    block.className = `status-block ${lifecycle}`;
    block.textContent = text;
    appendToStream(view, block);
  }
}

// --- WebSocket connection with exponential-backoff reconnect ---

/** Map a snapshot lifecycle string onto the UI's lifecycle vocabulary.
 * "created" (and anything unknown) renders as the pending placeholder. */
function lifecycleFromSnapshot(lifecycle: string): StreamLifecycle {
  switch (lifecycle) {
    case "waiting":
    case "running":
    case "completed":
    case "failed":
    case "escalated":
      return lifecycle;
    default:
      return "pending";
  }
}

/** Apply a `state_snapshot` frame: reconcile every stream's lifecycle so a
 * late-connecting or reconnecting client stops showing stale "pending"
 * markers for streams that already ran to completion. */
function applyStateSnapshot(frame: WsStateSnapshotFrame): void {
  for (const [streamId, state] of Object.entries(frame.streams)) {
    const view = ensureStream(streamId, state.label, state.stream_type);
    setStreamLifecycle(view, lifecycleFromSnapshot(state.lifecycle));
  }
}

let ws: WebSocket | null = null;
let reconnectAttempts = 0;
let reconnectTimer: number | undefined;
// Sockets we closed deliberately (endpoint change) rather than losing to the
// network. Tied to the instance so a stale close handler can't leak the flag
// onto a newer socket's future close.
const intentionallyClosed = new WeakSet<WebSocket>();

function isFrameObject(value: unknown): value is { type: string } {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as { type?: unknown }).type === "string"
  );
}

function sendFrame(frame: ClientFrame): boolean {
  if (ws !== null && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify(frame));
    return true;
  }
  return false;
}

function handleServerFrame(frame: ServerFrame): void {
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
      } else {
        showStatus("Received malformed history frame (messages not an array)");
      }
      break;
    case "error":
      showStatus(`Server error: ${frame.text}`);
      break;
    case "status":
      showStatus(`IskIn: ${frame.text}`);
      break;
    case "stream_created":
      ensureStream(frame.stream_id, frame.label, frame.stream_type);
      break;
    case "stream_status":
      renderStreamStatus(frame);
      break;
    case "thinking":
      renderThinking(frame);
      break;
    case "action":
      renderAction(frame);
      break;
    case "state_snapshot":
      applyStateSnapshot(frame);
      break;
    case "log_line":
      appendLogLine(frame.text);
      break;
  }
}

function connect(): void {
  if (reconnectTimer !== undefined) {
    window.clearTimeout(reconnectTimer);
    reconnectTimer = undefined;
  }
  if (ws !== null && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) {
    return;
  }

  let socket: WebSocket;
  try {
    socket = new WebSocket(wsUrl());
  } catch (error) {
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
    // Recover stream lifecycles missed while disconnected (broadcast events
    // have no backlog).
    sendFrame({ type: "request_state" });
  });

  socket.addEventListener("message", (event: MessageEvent) => {
    if (ws !== socket) {
      return;
    }
    let parsed: unknown;
    try {
      parsed = JSON.parse(typeof event.data === "string" ? event.data : "");
    } catch {
      showStatus("Received malformed frame from server (not JSON)");
      return;
    }
    if (!isFrameObject(parsed)) {
      showStatus("Received malformed frame from server (missing type)");
      return;
    }
    if (KNOWN_FRAME_TYPES.has(parsed.type)) {
      handleServerFrame(parsed as ServerFrame);
    } else {
      // Forward-compat: silently ignore frame types added by newer servers.
      console.warn(`Ignoring unknown frame type: ${parsed.type}`);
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

function scheduleReconnect(): void {
  if (reconnectTimer !== undefined) {
    return;
  }
  const delay = Math.min(
    RECONNECT_BASE_DELAY_MS * 2 ** reconnectAttempts,
    RECONNECT_MAX_DELAY_MS,
  );
  reconnectAttempts += 1;
  reconnectTimer = window.setTimeout(() => {
    reconnectTimer = undefined;
    connect();
  }, delay);
}

/** Tear down the current connection (if any) and dial immediately. */
function reconnectNow(): void {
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

function sendMessage(): void {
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
  // Sending always concerns the conversation — bring it into view.
  selectStream(CONVERSATION_STREAM_ID);
}

sendButton.addEventListener("click", sendMessage);
messageInput.addEventListener("keydown", (event: KeyboardEvent) => {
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

function describeError(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

// --- Boot ---

// Pre-seed the two long-lived streams: their `stream_created` events fire at
// server start, typically before any client connects. Impl streams appear
// dynamically as `stream_created` frames arrive.
ensureStream(CONVERSATION_STREAM_ID, "User Conversation", "conversation");
ensureStream(MAIN_STREAM_ID, "Planning", "main");
selectStream(CONVERSATION_STREAM_ID);

connect();

export {};
