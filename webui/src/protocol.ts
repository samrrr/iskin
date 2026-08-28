// Wire types for the IskIn WebSocket protocol.
// See docs/specs/api/api-contract.md — this file must mirror it exactly.

/** One session as reported by the polled `sessions` frame. */
export interface SessionMeta {
  id: string;
  kind: string;
  label?: string;
  tools?: string[];
  /** `null` when the session was locked at read time. */
  state?: string | null;
  mode?: string | null;
}

/** Answer to `session_info` — operator-facing detail for one session. */
export interface SessionInfo {
  id: string;
  kind: string;
  mode: string;
  state: string;
  tools: string[];
  system_prompt: string;
  message_count: number;
  token_estimate: number;
  compaction_count: number;
  transcript_file_index: number;
  pinned_data_count: number;
}

export interface ToolCall {
  id?: string;
  function?: { name?: string; arguments?: string };
}

/** One transcript record. `variant` mirrors `MessageVariant` in the session model. */
export interface TranscriptEntry {
  variant: {
    type: string;
    text?: string;
    tool_calls?: ToolCall[];
    tool?: string;
    output?: string;
    error?: string;
    ok?: boolean;
    [k: string]: unknown;
  };
  ts?: string | null;
  index?: number;
}

export interface ServerFrame {
  type: string;
  session_id?: string;
  entries?: TranscriptEntry[];
  sessions?: SessionMeta[];
  info?: SessionInfo | null;
  stage?: number;
  text?: string;
}

export type Connection = "connecting" | "connected" | "disconnected";
export type Tab = "stage" | "sessions";
export type SubTab = "live" | "transcript" | "info";
