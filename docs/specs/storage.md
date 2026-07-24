# Storage Layout

Status: decided with Nikita, 2026-07-24.

## Root Structure

IskIn lives in a single application directory. Inside it:

```
iskin/
├── bin/                       ← static app data (executables, libs, prompts)
│   ├── iskin.exe              ← main binary
│   ├── *.dll / *.so           ← runtime libraries
│   ├── prompts/               ← prompt templates for LLM layers
│   └── folders-config.json    ← the only mutable file in bin/
├── storage/                   ← agent-owned dynamic state
│   ├── state/
│   │   ├── sessions/          ← current active sessions
│   │   ├── plan/              ← current plans (stages)
│   │   ├── history/           ← archived old sessions & plans
│   │   └── state.json         ← current agent state (one file)
│   └── tmp/                   ← temporary files (deletable at any time)
└── workspace/                 ← session sandbox (where the agent works on user files)
```

## `bin/` — Static Application Data

Read-only at runtime. Contains the executable, dynamic libraries, prompt
templates, and any other bundled resources.

The **only** mutable file is `folders-config.json`:

```json
{
  "storage_path": "../storage",
  "workspace_path": "../workspace"
}
```

Both paths are resolved relative to `bin/`. This is the single
configuration file — no other config files exist.

## `storage/` — Agent-Owned Dynamic State

Everything the agent knows and remembers. Deleting `storage/` means losing
the agent's identity, state, plans, and session history.

### `storage/state/sessions/` — Current Active Sessions

Each session is a folder named with a random 16-character string:

```
sessions/
├── a1b2c3d4e5f6g7h8/
│   ├── index.json            ← session metadata
│   ├── transcript-000.json   ← transcript chunk 0
│   ├── transcript-001.json   ← transcript chunk 1
│   └── ...
├── i9j8k7l6m5n4o3p2/
│   └── ...
└── ...
```

- `index.json` — session metadata (id, goal, state, timestamps).
- `transcript-NNN.json` — immutable transcript chunks. Each chunk holds a
  fixed number of messages. Chunks are append-only.

### `storage/state/plan/` — Current Plans

Plans are organised by stage. Each stage is a folder:

```
plan/
├── stage_0/
│   └── plan.md               ← understanding document
├── stage_1/
│   └── plan.md               ← planning overview
├── stage_2/
│   ├── plan.md               ← plan overview
│   ├── auy.md                 ← sub-plan (review)
│   ├── ocy.md                 ← sub-plan (implementation step)
│   └── ...
└── stage_N/
    └── plan.md
```

- **stage_0** — Understanding phase. One `plan.md`.
- **stage_1** — Planning phase. One `plan.md`.
- **stage_2+** — Implementation phases. One `plan.md` plus
  per-step sub-plans (`auy.md`, `ocy.md`, etc.).

Names `auy.md`, `ocy.md` are examples — actual names are
human-readable slugs derived from the step description.

### `storage/state/history/` — Archived Sessions & Plans

When a session completes or a plan stage is superseded, its data moves here:

```
history/
├── sessions/                 ← completed/abandoned session folders
│   ├── a1b2c3d4e5f6g7h8/
│   └── ...
└── plan/                     ← superseded plan stages
    ├── stage_2_2026-07-20/
    └── ...
```

This directory exists for audit and debugging. It is never read at runtime
(except by debugging tools).

### `storage/state/state.json` — Agent State

A single JSON file representing the agent's current state:

```json
{
  "active_session_id": "a1b2c3d4e5f6g7h8",
  "current_plan_stage": 2,
  "status": "working",
  "updated_at": "2026-07-24T03:00:00Z"
}
```

Schema will evolve with the agent's capabilities.

### `storage/tmp/` — Temporary Files

Scratch space. May be emptied at any time without data loss. Used for
intermediate computation artifacts, downloads, etc.

## `workspace/` — Session Sandbox

The working directory where the agent performs file operations on the
user's project: `read`, `write`, `edit`, `delete`, `run_command`.

- All file paths in tool calls resolve relative to `workspace/`.
- Path-escape checks use `workspace/` as the sandbox boundary.
- The process working directory is set to `workspace/` at session start.
- Multiple sessions may share one workspace or use separate workspaces
  (configured per session).

## Rationale

- **Three clear zones**: `bin/` (static, barely changes), `storage/`
  (agent brain, persists across runs), `workspace/` (project files,
  disposable between sessions).
- **Session = folder**: natural isolation, easy to archive to `history/`,
  easy to inspect with any file browser.
- **Plan = stage folders**: each planning stage is self-contained,
  previous stages stay readable while the next stage executes.
- **Single config file**: `folders-config.json` is the only place where
  paths are declared. No scattered config files.
- **No mixing**: agent state never lives in `workspace/`. User files
  never live in `storage/`. Cache is not a concern (the application
  does not maintain a local LLM cache).

## Migration from Previous Layouts

| Old location | New location |
|---|---|
| `config.user` | `bin/folders-config.json` |
| `prompts/` | `bin/prompts/` |
| `data/sessions/` | `storage/state/sessions/` |
| `data/memory/` | `storage/state/` (merged into `state.json`) |
| `data/cache/` | removed (no local LLM cache) |
| `data/iskin.log` | `storage/iskin.log` (or OS log facility) |
| `project/` | `workspace/` |
