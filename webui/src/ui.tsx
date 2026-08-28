// React components. Rendering only: every piece of state comes from the store.
//
// Why React here: the panels are re-rendered on every 2-second poll, and hand
// written DOM rebuilding dropped text selection, hover state and scroll
// position each time. Reconciliation touches only what changed.

import { Fragment, useEffect, useRef, useState, useSyncExternalStore } from "react";

import type { SessionInfo, SessionMeta, TranscriptEntry } from "./protocol.js";
import {
  dismissStatus,
  getSnapshot,
  selectSession,
  sendMessage,
  setApiBase,
  setStage,
  setSubTab,
  setTab,
  subscribe,
} from "./store.js";

function useStore() {
  return useSyncExternalStore(subscribe, getSnapshot);
}

const STAGES = [0, 1, 2, 3, 4, 5];

// ── Header ──────────────────────────────────────────────────────────────────

function Header() {
  const s = useStore();
  const [draft, setDraft] = useState(s.apiBase);

  return (
    <header>
      <h1>IskIn</h1>
      <button
        id="tab-stage"
        type="button"
        className={s.tab === "stage" ? "active" : ""}
        onClick={() => setTab("stage")}
      >
        Stage
      </button>
      <button
        id="tab-sessions"
        type="button"
        className={s.tab === "sessions" ? "active" : ""}
        onClick={() => setTab("sessions")}
      >
        Sessions
      </button>
      <span
        id="connection-dot"
        className={s.connection === "connected" ? "connected" : s.connection === "disconnected" ? "disconnected" : ""}
        title={s.connection}
      />
      <label htmlFor="api-base">WS</label>
      <input
        id="api-base"
        type="text"
        spellCheck={false}
        value={draft}
        onChange={(e) => setDraft(e.target.value)}
        onBlur={() => setApiBase(draft)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !e.nativeEvent.isComposing) setApiBase(draft);
        }}
      />
    </header>
  );
}

function StatusLine() {
  const s = useStore();
  return (
    <div id="status-line" role="alert" className={s.status ? "visible" : ""}>
      <span id="status-text">{s.status}</span>
      <button id="status-dismiss" type="button" onClick={dismissStatus}>
        Dismiss
      </button>
    </div>
  );
}

// ── Stage panel ─────────────────────────────────────────────────────────────

function StagePanel() {
  const s = useStore();
  return (
    <div id="stage-panel" className={s.tab === "stage" ? "visible" : ""}>
      <div id="stage-info">Stage {s.stage}</div>
      <div id="stage-switch">
        {STAGES.map((i) => (
          <button
            key={i}
            type="button"
            className={`stage-btn${i === s.stage ? " active" : ""}`}
            data-stage={i}
            onClick={() => setStage(i)}
          >
            Stage {i}
          </button>
        ))}
      </div>
      <div id="stage-sessions">
        {s.sessions.map((session) => (
          <StageSessionRow key={session.id} session={session} />
        ))}
      </div>
    </div>
  );
}

function StageSessionRow({ session }: { session: SessionMeta }) {
  const tools = session.tools ?? [];
  return (
    <div
      className="stage-session-row"
      onClick={() => {
        selectSession(session.id);
        setTab("sessions");
      }}
    >
      <div className="stage-session-head">
        {session.label || session.id}
        {session.mode === "dialogue" && (
          <span className="stage-session-mode">dialogue</span>
        )}
        {session.state && (
          <span className={`stage-session-state ${session.state}`}>
            {session.state}
          </span>
        )}
      </div>
      {/* Operator-facing tool list: the LLM gets tools via the API tools array. */}
      <div className="stage-session-tools">
        {tools.length ? tools.join(", ") : "no tools"}
      </div>
    </div>
  );
}

// ── Session list ────────────────────────────────────────────────────────────

function SessionList() {
  const s = useStore();
  return (
    <nav id="stream-list" aria-label="Streams">
      {s.sessions.map((session) => {
        const tools = session.tools ?? [];
        const mode =
          session.mode === "dialogue"
            ? "dialogue (you can talk here)"
            : session.mode || "unknown";
        const toolLine = tools.length
          ? `tools (${tools.length}): ${tools.join(", ")}`
          : "tools: none";
        const classes = [
          "stream-row",
          session.id === s.currentSessionId ? "selected" : "",
          session.state === "running" ? "running" : "",
          session.mode === "dialogue" ? "dialogue" : "",
        ]
          .filter(Boolean)
          .join(" ");
        return (
          <div
            key={session.id}
            className={classes}
            title={`${session.label || session.id}\n${mode}\n${session.state || "unknown"}\n${toolLine}`}
            onClick={() => selectSession(session.id)}
          >
            <span className="stream-badge">{session.kind || "?"}</span>
            <span className="stream-label">{session.label || session.id}</span>
          </div>
        );
      })}
    </nav>
  );
}

// ── Content: live / transcript / info ───────────────────────────────────────

function liveRole(variantType: string): string | null {
  if (variantType === "user") return "user";
  if (variantType === "model_message" || variantType === "model_tool_calls") {
    return "agent";
  }
  return null; // thinking, system, tool, facts, compaction — transcript-only
}

function LiveView({ entries }: { entries: TranscriptEntry[] }) {
  const ref = useRef<HTMLDivElement>(null);
  const shown = entries.filter((e) => liveRole(e.variant.type));

  // Follow the tail on new messages. React appends instead of rebuilding, so
  // scrolling is the only thing left to do by hand.
  useEffect(() => {
    const el = ref.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [shown.length]);

  return (
    <div className="stream-content selected" ref={ref}>
      {shown.map((entry, i) => {
        const role = liveRole(entry.variant.type) as string;
        let text = entry.variant.text || "";
        if (role === "agent" && !text && entry.variant.tool_calls) {
          const names = entry.variant.tool_calls.map(
            (c) => c.function?.name || "?",
          );
          text = `[calling: ${names.join(", ")}]`;
        }
        return (
          <div className={`message ${role}`} key={entry.index ?? i}>
            {text}
            {entry.ts && <time>{new Date(entry.ts).toLocaleTimeString()}</time>}
          </div>
        );
      })}
    </div>
  );
}

/** Flatten one entry into the text the transcript shows. */
function transcriptText(entry: TranscriptEntry): string {
  const v = entry.variant;
  if (v.type === "model_tool_calls") {
    const calls = v.tool_calls ?? [];
    if (calls.length === 1 && calls[0].function) {
      const f = calls[0].function;
      let args: unknown = {};
      try {
        args = JSON.parse(f.arguments || "{}");
      } catch {
        args = f.arguments || {};
      }
      return `${f.name}\n${JSON.stringify(args, null, 2)}`;
    }
    return calls
      .map((c) => {
        let args: unknown = {};
        try {
          args = JSON.parse(c.function?.arguments || "{}");
        } catch {
          args = c.function?.arguments || {};
        }
        return `${c.function?.name || "?"}: ${JSON.stringify(args)}`;
      })
      .join("\n---\n");
  }
  if (v.type === "tool_result") {
    const tool = v.tool || "?";
    const out = v.output || "";
    const err = v.error || "";
    return v.ok
      ? `Action ${tool}: ${out || err}`
      : `Action ${tool} error: ${err || out}`;
  }
  return v.text || "";
}

function TranscriptView({ entries }: { entries: TranscriptEntry[] }) {
  return (
    <div className="stream-transcript selected">
      {entries.map((entry, i) => (
        <div
          className={`transcript-entry role-${entry.variant.type}`}
          key={entry.index ?? i}
        >
          <span className="transcript-role-badge">{entry.variant.type}</span>
          {entry.ts && (
            <span className="transcript-ts">
              {new Date(entry.ts).toLocaleTimeString()}
            </span>
          )}
          <pre className="transcript-content">{transcriptText(entry)}</pre>
        </div>
      ))}
    </div>
  );
}

function InfoView({
  sessionId,
  info,
}: {
  sessionId: string;
  info: SessionInfo | null | undefined;
}) {
  if (info === undefined) {
    return <div className="stream-info selected"><div className="info-empty">Loading…</div></div>;
  }
  if (info === null) {
    return (
      <div className="stream-info selected">
        <div className="info-empty">
          Session {sessionId} is not in the registry (it may have finished).
        </div>
      </div>
    );
  }

  const facts: Array<[string, string]> = [
    ["id", info.id],
    ["kind", info.kind],
    ["mode", info.mode === "dialogue" ? "dialogue (you can talk here)" : info.mode],
    ["state", info.state],
    ["messages in context", String(info.message_count)],
    ["tokens (est.)", String(info.token_estimate)],
    ["compactions", String(info.compaction_count)],
    ["transcript file", String(info.transcript_file_index)],
    ["pinned data", String(info.pinned_data_count)],
  ];

  return (
    <div className="stream-info selected">
      <div className="info-facts">
        {facts.map(([key, value]) => (
          // Siblings, not a wrapper: `.info-facts` is a two-column grid.
          <Fragment key={key}>
            <div className="info-key">{key}</div>
            <div className="info-value">{value}</div>
          </Fragment>
        ))}
      </div>

      <div className="info-section">Tools ({info.tools.length})</div>
      {info.tools.length ? (
        <div className="info-tools">
          {info.tools.map((name) => (
            <span className="info-tool" key={name}>
              {name}
            </span>
          ))}
        </div>
      ) : (
        <div className="info-empty">
          No tools — this session has no runtime attached.
        </div>
      )}

      <div className="info-section">System prompt</div>
      {/* The resolved prompt: placeholders already substituted, i.e. what the
          model was actually given. */}
      <pre className="info-prompt">{info.system_prompt || "(empty)"}</pre>
    </div>
  );
}

function SessionsPanel() {
  const s = useStore();
  const entries = s.transcripts[s.currentSessionId] ?? [];

  return (
    <div id="sessions-panel" className={s.tab === "sessions" ? "" : "hidden"}>
      <SessionList />
      <div id="content-area">
        <div id="content-header">
          <button
            id="tab-live"
            type="button"
            className={s.subTab === "live" ? "active" : ""}
            onClick={() => setSubTab("live")}
          >
            Live
          </button>
          <button
            id="tab-transcript"
            type="button"
            className={s.subTab === "transcript" ? "active" : ""}
            onClick={() => setSubTab("transcript")}
          >
            Transcript
          </button>
          <button
            id="tab-info"
            type="button"
            className={s.subTab === "info" ? "active" : ""}
            onClick={() => setSubTab("info")}
          >
            Info
          </button>
        </div>
        {s.subTab === "live" && <LiveView entries={entries} />}
        {s.subTab === "transcript" && <TranscriptView entries={entries} />}
        {s.subTab === "info" && (
          <InfoView
            sessionId={s.currentSessionId}
            info={s.infos[s.currentSessionId]}
          />
        )}
      </div>
    </div>
  );
}

// ── Composer ────────────────────────────────────────────────────────────────

function Composer() {
  const [text, setText] = useState("");
  const submit = () => {
    sendMessage(text);
    setText("");
  };
  return (
    <footer>
      <input
        id="message-input"
        type="text"
        placeholder="Type a message…"
        autoComplete="off"
        autoFocus
        value={text}
        onChange={(e) => setText(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !e.nativeEvent.isComposing) {
            e.preventDefault();
            submit();
          }
        }}
      />
      <button id="send-button" type="button" onClick={submit}>
        Send
      </button>
    </footer>
  );
}

export function App() {
  return (
    <>
      <Header />
      <StatusLine />
      <div id="layout">
        <StagePanel />
        <SessionsPanel />
      </div>
      <Composer />
    </>
  );
}
