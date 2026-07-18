# Directory Layout

IskIn uses three separate directories with clear responsibilities:

```
workspace/                   ← config dir (where iskin is run, holds config.user)
├── config.user              ← user config (API key, paths, limits)
├── prompts/                 ← prompt templates for LLM layers
├── data/                    ← data dir (runtime artifacts)
│   ├── iskin.log            ← process log
│   ├── memory/              ← world model / fact store (memory.json)
│   ├── cache/               ← LLM cache (llm_cache.db)
│   └── sessions/            ← transcript archives (future)
└── project/                 ← work dir (file operations target)
    └── ...                  ← user project files
```

## Config Directory

The config directory is where IskIn is invoked (`--workspace`) and where
`config.user` lives. It also holds `prompts/`, the prompt template directory
used by each reasoning layer.

- **`config.user`** — JSON file with the API key, shell-command toggle, and
  path overrides (`data_dir`, `project_dir`).
- **`prompts/`** — Markdown prompt templates loaded at startup. Path is
  `config_dir/prompts/` and cannot be overridden in config.user.

## Data Directory

The data directory holds all runtime artifacts: the process log, the world
model database, the LLM request cache, and (in future releases) session
transcript archives.

- **`iskin.log`** — rotating process log. Resolved to an absolute path at
  startup so `set_current_dir` cannot displace it.
- **`memory/`** — the world model persistence directory. Currently holds
  a single `memory.json` with entity graphs and facts.
- **`cache/`** — SQLite-backed LLM request cache (`llm_cache.db`). Shared
  across all LLM caller instances; each holds an independent connection.
- **`sessions/`** — planned location for transcript storage.

Default: `data/` (relative to the config directory). Override with
`data_dir` in `config.user`.

## Project Directory

The project directory is the sandbox for all file operations:
`ReadFile`, `WriteFile`, `ListDirectory`, and `RunCommand` all resolve
paths relative to this directory. Path-escape checks use this directory
as the sandbox boundary.

- The process working directory is set to the project directory at
  startup, so `RunCommand` runs there.
- The `Env` (environment observer) is rooted at the project directory.
- Directory-traversal attempts (`../`, absolute paths) are rejected.

Default: `project/` (relative to the config directory). Override with
`project_dir` in `config.user`.

## Configuration

Paths are resolved in this order:

1. `--workspace` CLI argument sets the **config directory**. Default: `.`
   (current working directory).
2. `data_dir` and `project_dir` default to `"data"` and `"project"`
   respectively, relative to the config directory.
3. Both can be overridden in `config.user`:

```json
{
  "api_key": "sk-...",
  "allow_shell_commands": true,
  "data_dir": "my_data",
  "project_dir": "my_project"
}
```

## Rationale

- **Separation of concerns**: config (infrastructure), data (runtime state),
  and project (user files) have different lifecycles, backup policies, and
  permission requirements.
- **`.gitignore` safety**: `data/` and `project/` are gitignored by default.
  Only `config.user.example` and `prompts/` are tracked in version control.
- **Docker/container-friendly**: each directory can be mounted separately,
  and `project/` can be a volume with user source code while `data/` is
  an ephemeral volume.
- **Config-driven paths**: users with existing directory structures can
  point `data_dir` and `project_dir` at any path without reorganising.

## Upgrade from pre-3-dir layout

If you were using the old layout where everything lived under the workspace
root:

- `workspace_root/iskin.log` → `data/iskin.log`
- `workspace_root/memory/` → `data/memory/`
- `workspace_root/cache/` → `data/cache/`
- `workspace_root/prompts/` → `workspace/prompts/` (unchanged location)
- `workspace_root/*` (user files) → `project/*`

Add these to your existing `config.user` to point at your existing
directories:

```json
{
  "data_dir": ".",
  "project_dir": "."
}
```

This keeps everything in the workspace root (flat layout, no migration).
