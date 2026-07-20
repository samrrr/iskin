# Storage Layout — Three Separate Stores

Status: decided with Nikita, 2026-07-18.

IskIn keeps three kinds of files, and they must never be mixed:

## 1. Static Config (read-only at runtime)

What the agent is configured with: `config.user` (API key, permissions),
prompts. Owned by the user/repo. The agent never writes here.

## 2. Dynamic Data (the agent's own state)

What the agent knows and does: fact memory (world model snapshots), plans,
logs, the session workspace where implementation sessions create files. This IS the
agent — deleting it means losing the agent's memory and identity.

Runtime area on disk: `field/` (gitignored) — `field/project` (session
workspace the agent works in) and `field/data` (agent-owned data such as
fact memory).

## 3. Cache (disposable, third-party)

The LLM API call cache (`llm_cache.db`, SQLite, SHA256 key over all call
params). **This is neither agent config nor agent state.** It is a cache of
someone else's API responses, kept only to avoid paying for the same call
twice. Rules:

- Lives in its own `cache/` directory, **gitignored**, outside the agent's
  data and outside any session workspace.
- Deleting it at any moment must lose nothing except money/time on repeated
  API calls. No agent state may ever live in the cache.
- **Shared across runs — including integration test runs.** Integration
  tests get a fresh, clean memory dir / workspace per run, but they must
  all point at the SAME cache database, so a re-run of the test suite hits
  the cache instead of re-calling the real API.

## The Bug This Section Exists to Prevent (audit 2026-07-18)

Current code in `crates/iskin/src/main.rs` mixes the stores into the
workspace root:

- `memory/` and `prompts/` are created *inside* `workspace_root` — agent
  data (#2) and config (#1) live inside the session workspace;
- `prepare_cache_db()` resolves the cache as
  `workspace_root/cache/llm_cache.db` — cache (#3) mixed in too.

Consequences:

- any test or run with a fresh workspace silently starts with an empty
  cache → inter-run caching never happens (integration tests get a clean
  temp memory dir / workspace per run, so the cache dies with every run);
- wiping a session workspace wipes the agent's memory and the cache with
  it;
- the agent's own implementation sessions work inside `workspace_root` and can touch
  `memory/` / `cache/` as ordinary files.

Fix direction:

- `field/project` — session workspace only (working files);
- `field/data` — fact memory, plans, logs (#2, agent state), NOT inside
  the session workspace;
- `field/cache/llm_cache.db` — LLM cache (#3), resolved independently of
  `workspace_root`/`memory_dir`: own config key with a stable default,
  overridable so tests can point at a shared location explicitly (and they
  share one cache DB by default across runs).
