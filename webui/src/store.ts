// Application state, WebSocket transport and polling.
//
// No DOM, no React: this module owns the truth and publishes immutable
// snapshots. The UI subscribes via `useSyncExternalStore` and re-renders when a
// snapshot actually changes -- which is why a poll that brings identical data
// costs nothing.

import type {
  Connection,
  ServerFrame,
  SessionInfo,
  SessionMeta,
  SubTab,
  Tab,
  TranscriptEntry,
} from "./protocol.js";

const POLL_MS = 2000;
const API_BASE_KEY = "iskin-api-base";
const MAX_RECONNECT = 30000;

export const LOG = (...args: unknown[]) => console.log("[iskin]", ...args);

export interface Snapshot {
  sessions: SessionMeta[];
  transcripts: Record<string, TranscriptEntry[]>;
  /** `null` = the server has no such session (it may have finished). */
  infos: Record<string, SessionInfo | null | undefined>;
  currentSessionId: string;
  stage: number;
  tab: Tab;
  subTab: SubTab;
  connection: Connection;
  /** Status-line text; empty means the line is hidden. */
  status: string;
  apiBase: string;
}

// ── Snapshot plumbing ───────────────────────────────────────────────────────

function defaultApiBase(): string {
  // The server serves this UI, so the page's own origin is the right endpoint.
  // For file:// there is no usable origin -- fall back to the default port.
  const proto = window.location.protocol;
  if (proto === "http:" || proto === "https:") return window.location.origin;
  return "http://127.0.0.1:8080";
}

let snapshot: Snapshot = {
  sessions: [],
  transcripts: {},
  infos: {},
  currentSessionId: "",
  stage: 0,
  tab: "sessions",
  subTab: "live",
  connection: "connecting",
  status: "",
  apiBase: localStorage.getItem(API_BASE_KEY) || defaultApiBase(),
};

const listeners = new Set<() => void>();

export function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function getSnapshot(): Snapshot {
  return snapshot;
}

/** Publish a new snapshot. Identical values must not reach here -- callers
 *  check first, so a 2-second poll of unchanged data re-renders nothing. */
function update(patch: Partial<Snapshot>): void {
  snapshot = { ...snapshot, ...patch };
  for (const listener of listeners) listener();
}

// ── Transport ───────────────────────────────────────────────────────────────

let ws: WebSocket | null = null;
let pollTimer: number | undefined;
let reconnectDelay = 1000;
/** The dialogue session the UI last followed (see `followActiveDialogue`). */
let followedDialogueId = "";

function wsUrlFrom(base: string): string {
  // http(s)://host:port → ws(s)://host:port/ws
  return base.replace(/\/+$/, "").replace(/^http/i, "ws") + "/ws";
}

function send(obj: Record<string, unknown>): void {
  if (ws && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify(obj));
  } else {
    LOG("ws not open, couldn't send:", obj.type);
  }
}

export function connect(): void {
  const wsUrl = wsUrlFrom(snapshot.apiBase);
  if (ws && ws.readyState === WebSocket.OPEN) {
    LOG("already connected");
    return;
  }
  LOG("connecting to", wsUrl);
  update({ connection: "connecting" });
  ws = new WebSocket(wsUrl);

  ws.addEventListener("open", () => {
    LOG("ws open, delay was:", reconnectDelay, "ms");
    reconnectDelay = 1000;
    update({ connection: "connected", status: "" });
    send({ type: "sessions" });
    send({ type: "stage" });
    startPolling();
  });

  ws.addEventListener("message", (event) => {
    try {
      handleFrame(JSON.parse(event.data as string) as ServerFrame);
    } catch (e) {
      LOG("ws parse error:", e);
    }
  });

  ws.addEventListener("close", () => {
    LOG("ws closed, reconnecting in", reconnectDelay / 1000, "s");
    stopPolling();
    update({
      connection: "disconnected",
      status: `Offline — retry in ${reconnectDelay / 1000}s`,
    });
    setTimeout(connect, reconnectDelay);
    reconnectDelay = Math.min(reconnectDelay * 2, MAX_RECONNECT);
  });

  ws.addEventListener("error", (e) => LOG("ws error:", e));
}

function startPolling(): void {
  stopPolling();
  LOG("start polling every", POLL_MS, "ms");
  pollTimer = window.setInterval(() => {
    // Re-fetch the listing too, so sessions created after page load (e.g.
    // Stage 1's strategy sessions) appear without a reload.
    send({ type: "sessions" });
    send({ type: "stage" });
    if (snapshot.currentSessionId) requestTranscript(snapshot.currentSessionId);
  }, POLL_MS);
}

function stopPolling(): void {
  if (pollTimer !== undefined) {
    clearInterval(pollTimer);
    pollTimer = undefined;
  }
}

function requestTranscript(id: string): void {
  send({ type: "transcript", session_id: id, limit: 200 });
}

function requestSessionInfo(id: string): void {
  LOG("request session info:", id);
  send({ type: "session_info", session_id: id });
}

// ── Frame handling ──────────────────────────────────────────────────────────

function sameSessions(a: SessionMeta[], b: SessionMeta[]): boolean {
  if (a.length !== b.length) return false;
  return a.every((x, i) => {
    const y = b[i];
    return (
      x.id === y.id &&
      x.kind === y.kind &&
      x.state === y.state &&
      x.mode === y.mode &&
      (x.tools?.join(",") ?? "") === (y.tools?.join(",") ?? "")
    );
  });
}

function handleFrame(frame: ServerFrame): void {
  switch (frame.type) {
    case "sessions": {
      if (!frame.sessions) {
        LOG("WARNING: sessions frame has no 'sessions' field");
        return;
      }
      if (!sameSessions(frame.sessions, snapshot.sessions)) {
        update({ sessions: frame.sessions });
      }
      followActiveDialogue(frame.sessions);
      break;
    }

    case "transcript": {
      const id = frame.session_id;
      if (!id || !frame.entries) return;
      const known = snapshot.transcripts[id] ?? [];
      // Length is enough: the transcript is append-only until a compaction
      // shortens it, and either way the count changes.
      if (known.length === frame.entries.length) return;
      update({
        transcripts: { ...snapshot.transcripts, [id]: frame.entries },
      });
      break;
    }

    case "session_info": {
      const id = frame.session_id;
      if (!id) return;
      update({ infos: { ...snapshot.infos, [id]: frame.info ?? null } });
      break;
    }

    case "stage": {
      if (typeof frame.stage === "number" && frame.stage !== snapshot.stage) {
        update({ stage: frame.stage });
      }
      break;
    }

    case "error": {
      update({ status: frame.text || "server error" });
      break;
    }

    default:
      LOG("unknown frame type:", frame.type);
  }
}

/**
 * Keep the view on the session the user can actually talk to.
 *
 * Every stage creates exactly one `dialogue` session (Stage 0/1/2/3/5 dialogue,
 * Stage 4 orchestrator); everything else is internal work. When a stage
 * advances, a new dialogue session appears -- follow it, otherwise the user
 * keeps staring at the finished stage's transcript. A manual selection is
 * respected until the next stage brings up its own dialogue session.
 */
function followActiveDialogue(list: SessionMeta[]): void {
  const dialogues = list.filter((s) => s.mode === "dialogue").map((s) => s.id);
  // The server sorts by id, so the last dialogue is the furthest stage reached.
  const active = dialogues.length ? dialogues[dialogues.length - 1] : "";

  if (active && active !== followedDialogueId) {
    LOG("following dialogue session:", active);
    followedDialogueId = active;
    selectSession(active);
    return;
  }
  // No dialogue session yet (or none at all): fall back to the first session so
  // the view is never blank.
  if (!snapshot.currentSessionId && list.length > 0) {
    selectSession(list[0].id);
  }
}

// ── Actions ─────────────────────────────────────────────────────────────────

export function selectSession(id: string): void {
  if (id !== snapshot.currentSessionId) update({ currentSessionId: id });
  requestTranscript(id);
  if (snapshot.subTab === "info") requestSessionInfo(id);
}

export function setTab(tab: Tab): void {
  if (tab !== snapshot.tab) update({ tab });
}

export function setSubTab(sub: SubTab): void {
  if (sub !== snapshot.subTab) update({ subTab: sub });
  // Fetched on entry, not polled: a system prompt is kilobytes and does not
  // change while a session runs.
  if (sub === "info" && snapshot.currentSessionId) {
    requestSessionInfo(snapshot.currentSessionId);
  }
}

export function setStage(stage: number): void {
  update({ stage });
  send({ type: "set_stage", stage });
}

export function sendMessage(text: string): void {
  const trimmed = text.trim();
  const id = snapshot.currentSessionId;
  if (!trimmed || !id) {
    LOG("cannot send: text=", !!trimmed, "session=", id);
    return;
  }
  LOG("send message to", id, ":", trimmed.slice(0, 50));
  send({ type: "send", session_id: id, text: trimmed });
  // Poll early so the reply shows up without waiting for the next tick.
  setTimeout(() => requestTranscript(id), 500);
}

export function dismissStatus(): void {
  if (snapshot.status) update({ status: "" });
}

export function setApiBase(raw: string): void {
  const base = (raw.trim() || defaultApiBase()).replace(/\/+$/, "");
  localStorage.setItem(API_BASE_KEY, base);
  update({ apiBase: base });
  // Reset the backoff and drop the socket -- the close handler reconnects to
  // the new endpoint.
  reconnectDelay = 1000;
  if (ws) {
    ws.close();
  } else {
    connect();
  }
}
