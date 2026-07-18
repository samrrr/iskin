//! iskin — binary entry point.
//!
//! Two modes:
//! - `--demo` — M1 hardcoded end-to-end pipeline run (hello-world project).
//! - default  — WebSocket API server (single `ws://…/ws` endpoint, JSON
//!   envelope protocol; see `docs/design/interface.md`). M2.3b wires
//!   the server to the Conversation stream (`api::spawn_conversation_stream`),
//!   a simple acknowledging loop — LLM intent decomposition and forwarding
//!   to the Main stream arrive in M2.6.

mod api;

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Parser;
use serde::Deserialize;

use iskin_core::intent::IntentDecomposer;
use iskin_core::orchestrator::OrchestratorComponents;
use iskin_core::planner::Planner;
use iskin_core::AgentCore;
use iskin_env::Env;
use iskin_ingress::IngressEngine;
use iskin_llm::cache::CacheLayer;
use iskin_llm::DeepSeekClient;
use iskin_memory::WorldModel;
use iskin_selector::PushSelector;
use iskin_tools::ToolExecutorImpl;
use iskin_types::config::{LayerSettings, Limits, WorkspacePaths};
use iskin_types::traits::{
    EntityGraph, FactStore, IskinError, LlmCaller, LlmRequest, Selector, ToolExecutor,
};
use iskin_types::{
    Action, ActionResult, EntityId, Fact, FactId, FactKind, FactSource, Goal, GoalId, Timestamp,
};

/// Log file for the process-wide iskin_logger, relative to the startup
/// working directory.
const LOG_FILE_PATH: &str = "iskin.log";

/// Maximum pipeline iterations before giving up on the goal.
const MAX_STEPS: usize = 8;

/// How many facts the push selector may pack into one context block.
const SELECTOR_MAX_FACTS: usize = 20;

/// Maximum characters of an action result quoted back into a feedback fact.
const RESULT_SUMMARY_MAX_CHARS: usize = 400;

/// Hardcoded demo goal.
const GOAL_STATEMENT: &str = "Create a Rust hello world program in the current directory. \
     Write Cargo.toml and src/main.rs (paths relative to the workspace root, \
     one WriteFile action per file). Then run `cargo build` with RunCommand \
     to verify it compiles. Once the build has succeeded, respond with TaskSolved.";

// ── CLI ──────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "iskin",
    version = "0.1.0",
    about = "Cognitive architecture agent"
)]
struct Cli {
    /// Workspace directory for file operations (server mode or demo root).
    #[arg(long, default_value = ".")]
    workspace: String,

    /// Path to config.user JSON file (demo requires an API key).
    #[arg(long)]
    config: Option<String>,

    /// WebSocket server port (default 8080). Only used in server mode.
    #[arg(long, default_value = "8080")]
    port: u16,

    /// Run the M1 hardcoded demo pipeline (hello-world project).
    #[arg(long)]
    demo: bool,
}

// ── Demo types (unchanged from M1) ───────────────────────────────────────

/// Entity graph with no edges. The demo binds every fact to a single session
/// entity and records no relations, so graph expansion has nothing to add.
struct EmptyEntityGraph;

impl EntityGraph for EmptyEntityGraph {
    fn related(&self, _id: EntityId, _relation: &str) -> Result<Vec<EntityId>, IskinError> {
        Ok(Vec::new())
    }

    fn neighbors(&self, _id: EntityId) -> Result<Vec<EntityId>, IskinError> {
        Ok(Vec::new())
    }
}

/// User-provided settings loaded from `config.user` (JSON).
///
/// See `config.user.example` for the expected shape.
#[derive(Deserialize)]
struct UserConfig {
    /// API key for the LLM provider.
    api_key: String,
    /// Whether RunCommand (shell) actions are allowed. Defaults to
    /// `false` when the field is missing.
    #[serde(default)]
    allow_shell_commands: bool,
}

// ── main ─────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    iskin_logger::init(LOG_FILE_PATH);

    let cli = Cli::parse();

    if cli.demo {
        let user_config = match load_user_config(cli.config.as_deref()) {
            Ok(config) => config,
            Err(message) => {
                eprintln!("iskin demo: {message}");
                std::process::exit(2);
            }
        };

        if let Err(error) = run_demo(&user_config, cli.workspace.as_str()) {
            eprintln!("iskin demo failed: {error}");
            std::process::exit(1);
        }
    } else {
        let user_config = match load_user_config(cli.config.as_deref()) {
            Ok(config) => config,
            Err(message) => {
                eprintln!("iskin server: {message}");
                std::process::exit(2);
            }
        };

        let components = match build_orchestrator_components(&user_config, cli.workspace.as_str()) {
            Ok(components) => components,
            Err(error) => {
                eprintln!("iskin server: failed to build orchestrator: {error}");
                std::process::exit(1);
            }
        };

        let bind_address = format!("127.0.0.1:{}", cli.port);
        let state = api::spawn_orchestrated_stream(components);
        let router = api::build_router(state);

        println!("iskin WebSocket API listening on ws://{bind_address}/ws");

        let listener = match tokio::net::TcpListener::bind(&bind_address).await {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("iskin: cannot bind {bind_address}: {error}");
                std::process::exit(1);
            }
        };

        if let Err(error) = axum::serve(listener, router).await {
            eprintln!("iskin: server error: {error}");
            std::process::exit(1);
        }
    }
}

// ── Config loading ───────────────────────────────────────────────────────

/// Load user settings from a config.user JSON file.
///
/// If `path` is provided via `--config`, loads that exact file. Otherwise
/// looks in the current directory, then walks up two levels.
fn load_user_config(path: Option<&str>) -> Result<UserConfig, String> {
    const CANDIDATES: [&str; 3] = ["config.user", "../config.user", "../../config.user"];

    if let Some(path) = path {
        return parse_config_file(path);
    }

    for path in CANDIDATES {
        match parse_config_file(path) {
            Ok(config) => return Ok(config),
            Err(_) => continue,
        }
    }

    Err(
        "config.user not found. Copy config.user.example to config.user \
         and add your API key."
            .to_string(),
    )
}

/// Parse a config.user JSON file at `path`.
fn parse_config_file(path: &str) -> Result<UserConfig, String> {
    let content = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    let config: UserConfig = serde_json::from_str(&content)
        .map_err(|error| format!("{path}: invalid config: {error}"))?;
    let key = config.api_key.trim();
    if key.is_empty() || key.contains("your-") {
        return Err(format!(
            "{path}: api_key is empty or a placeholder. \
             Edit config.user with your real API key."
        ));
    }
    Ok(UserConfig {
        api_key: key.to_string(),
        ..config
    })
}

// ── LLM cache wiring ─────────────────────────────────────────────────────

/// Canonical cache-key parameters derived from layer settings. The prompt
/// is empty — the actual prompt is supplied per call and hashed separately.
fn cache_params_from_settings(settings: &LayerSettings) -> LlmRequest {
    let mut params = LlmRequest::from_prompt(String::new());
    params.model = settings.model.clone();
    params.temperature = settings.temperature;
    params.thinking = settings.thinking;
    params
}

/// Build a DeepSeek client wrapped in the SQLite-backed [`CacheLayer`].
/// All wrapped clients share one database file (SQLite handles multiple
/// connections); each layer holds its own connection.
fn make_cached_llm(
    api_key: &str,
    settings: &Arc<LayerSettings>,
    cache_db: &std::path::Path,
) -> Result<CacheLayer, IskinError> {
    let inner = DeepSeekClient::new(api_key.to_string(), Arc::clone(settings))?;
    CacheLayer::new(
        Box::new(inner),
        cache_params_from_settings(settings),
        Some(cache_db.to_path_buf()),
    )
}

/// Resolve the shared LLM cache database path inside the workspace,
/// creating the `cache/` directory if needed.
fn prepare_cache_db(workspace_root: &std::path::Path) -> Result<std::path::PathBuf, IskinError> {
    let cache_db = workspace_root.join("cache").join("llm_cache.db");
    if let Some(parent) = cache_db.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            IskinError::Env(format!(
                "cannot create cache dir '{}': {error}",
                parent.display()
            ))
        })?;
    }
    Ok(cache_db)
}

// ── Demo pipeline ────────────────────────────────────────────────────────

/// Build [`OrchestratorComponents`] for the server mode. Creates all
/// sub-components: WorldModel, Env, three LLM callers (Impl, Planner,
/// Decomposer), PushSelector, ToolExecutorImpl, Planner,
/// IntentDecomposer.
///
/// The session workspace directory is created if it doesn't exist.
fn build_orchestrator_components(
    user_config: &UserConfig,
    workspace_override: &str,
) -> Result<OrchestratorComponents, IskinError> {
    let api_key = &user_config.api_key;
    let workspace_root = if workspace_override == "." {
        std::path::PathBuf::from(".")
    } else {
        std::path::PathBuf::from(workspace_override)
    };

    std::fs::create_dir_all(&workspace_root).map_err(|error| {
        IskinError::Env(format!(
            "cannot create workspace '{}': {error}",
            workspace_root.display()
        ))
    })?;

    let memory_dir = workspace_root.join("memory");
    let prompts_dir = workspace_root.join("prompts");

    std::fs::create_dir_all(&memory_dir).map_err(|error| {
        IskinError::Env(format!(
            "cannot create memory dir '{}': {error}",
            memory_dir.display()
        ))
    })?;
    std::fs::create_dir_all(&prompts_dir).map_err(|error| {
        IskinError::Env(format!(
            "cannot create prompts dir '{}': {error}",
            prompts_dir.display()
        ))
    })?;

    let paths = WorkspacePaths {
        workspace_root: workspace_root.clone(),
        memory_dir,
        prompts_dir,
    };
    iskin_config::init_paths(paths);

    let settings = Arc::new(LayerSettings::test_default());
    let limits = Arc::new(Limits::test_default());

    // Shared world model — also serves as the entity graph (WorldModel
    // implements both FactStore and EntityGraph). A session entity is
    // registered up front so P25 is satisfied from the first fact.
    // Path read from the global iskin_config (D5).
    let mut world_model = WorldModel::load_or_default()?;
    let session_entity = world_model.add_entity("session:server", "session")?;

    // Shared SQLite LLM cache — one database, one connection per caller.
    let cache_db = prepare_cache_db(&workspace_root)?;

    // Impl stream LLM caller (the worker that drives AgentCore).
    let impl_llm = make_cached_llm(api_key, &settings, &cache_db)?;

    match impl_llm.stats() {
        Ok(stats) => println!(
            "LLM cache: {} entries, {} hits, {} estimated tokens saved",
            stats.entries, stats.hits, stats.tokens_saved
        ),
        Err(error) => eprintln!("[cache] stats unavailable: {error}"),
    }

    // Planner LLM caller — separate instance (different reasoning stream,
    // could later use a different model or temperature).
    let planner_llm = make_cached_llm(api_key, &settings, &cache_db)?;
    let planner = Planner::new(Arc::new(planner_llm), Arc::clone(&limits));

    // Intent decomposer LLM caller — third independent instance.
    let decomposer_llm = make_cached_llm(api_key, &settings, &cache_db)?;
    let intent_decomposer = IntentDecomposer::new(Arc::new(decomposer_llm));

    // Selector — push-based, packs facts into context blocks.
    let selector: Arc<dyn Selector + Send + Sync> = Arc::new(PushSelector::new(SELECTOR_MAX_FACTS));

    // Tool executor — all world-mutating code and its safety policy.
    // RunCommand executes in the process working directory; enter the
    // workspace so shell commands (e.g. `cargo build`) operate there.
    std::env::set_current_dir(&workspace_root).map_err(|error| {
        IskinError::Env(format!(
            "cannot enter workspace '{}': {error}",
            workspace_root.display()
        ))
    })?;
    // Path read from the global iskin_config (D5).
    let env = Env::new_default();
    let tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>> = Arc::new(Mutex::new(Box::new(
        ToolExecutorImpl::new(Box::new(env), user_config.allow_shell_commands),
    )));

    Ok(OrchestratorComponents {
        fact_store: Arc::new(Mutex::new(
            Box::new(world_model) as Box<dyn FactStore + Send>
        )),
        llm_caller: Arc::new(impl_llm),
        selector,
        entity_graph: Arc::new(EmptyEntityGraph),
        tool_executor,
        limits,
        session_entity,
        max_impl_steps: MAX_STEPS,
        planner: Some(planner),
        intent_decomposer: Some(intent_decomposer),
        two_stage_decomposer: None,
        stream_event_tx: None,
        query_llm: None,
    })
}

// ── Demo pipeline ────────────────────────────────────────────────────────

/// Wire all crates together and loop the pipeline until the LLM reports the
/// goal complete (termination action) or `MAX_STEPS` is exhausted.
fn run_demo(user_config: &UserConfig, workspace_override: &str) -> Result<(), IskinError> {
    let api_key = &user_config.api_key;

    let workspace_root = if workspace_override == "." {
        std::env::temp_dir().join("iskin_demo")
    } else {
        std::path::PathBuf::from(workspace_override)
    };

    std::fs::create_dir_all(&workspace_root).map_err(|error| {
        IskinError::Env(format!(
            "cannot create workspace '{}': {error}",
            workspace_root.display()
        ))
    })?;

    let memory_dir = workspace_root.join("memory");
    let prompts_dir = workspace_root.join("prompts");
    std::fs::create_dir_all(&memory_dir).map_err(|error| {
        IskinError::Env(format!(
            "cannot create memory dir '{}': {error}",
            memory_dir.display()
        ))
    })?;
    std::fs::create_dir_all(&prompts_dir).map_err(|error| {
        IskinError::Env(format!(
            "cannot create prompts dir '{}': {error}",
            prompts_dir.display()
        ))
    })?;

    let paths = WorkspacePaths {
        workspace_root: workspace_root.clone(),
        memory_dir,
        prompts_dir,
    };
    iskin_config::init_paths(paths);

    // RunCommand executes in the process working directory; move it into the
    // workspace so commands like `cargo build` act on the demo project.
    std::env::set_current_dir(&workspace_root).map_err(|error| {
        IskinError::Env(format!(
            "cannot enter workspace '{}': {error}",
            workspace_root.display()
        ))
    })?;

    // ── wiring ─────────────────────────────────────────────────────────
    let settings = Arc::new(LayerSettings::test_default());

    // World model doubles as the fact store. Facts must be bound to an
    // existing entity (P25), so a session entity is registered up front.
    // Path read from the global iskin_config (D5).
    let mut world_model = WorldModel::load_or_default()?;
    let session_entity = world_model.add_entity("session:demo", "session")?;

    // Shared SQLite LLM cache for the demo pipeline.
    let cache_db = prepare_cache_db(&workspace_root)?;

    let ingress_llm: Box<dyn LlmCaller> = Box::new(make_cached_llm(api_key, &settings, &cache_db)?);
    let ingress = IngressEngine::new(ingress_llm, vec![session_entity]);

    let core_llm: Box<dyn LlmCaller> = Box::new(make_cached_llm(api_key, &settings, &cache_db)?);
    let selector = PushSelector::new(SELECTOR_MAX_FACTS);
    let mut core = AgentCore::new(
        Box::new(world_model),
        core_llm,
        Box::new(selector),
        Box::new(EmptyEntityGraph),
        Arc::new(Limits::test_default()),
    );

    // Path read from the global iskin_config (D5).
    let env = Env::new_default();
    let mut tools = ToolExecutorImpl::new(Box::new(env), user_config.allow_shell_commands);

    let goal = Goal {
        id: GoalId(1),
        statement: GOAL_STATEMENT.to_string(),
        parent: None,
    };

    println!("iskin demo: workspace {}", workspace_root.display());
    println!("goal: {}", goal.statement);

    // ── ingress: goal statement → structured facts ─────────────────────
    println!("\n[ingress] extracting facts from the goal statement...");
    let mut pending_facts = ingress.ingest(&goal.statement)?;
    for fact in &pending_facts {
        println!(
            "  fact ({:?}, {:.2}): {}",
            fact.kind, fact.confidence, fact.statement
        );
    }

    // ── main loop ──────────────────────────────────────────────────────
    for step in 1..=MAX_STEPS {
        println!("\n[step {step}] running pipeline...");
        let result =
            match core.run_once(std::mem::take(&mut pending_facts), &goal, &mut tools, None) {
                Ok(result) => result,
                // Storage failures mean the world model is broken — stop.
                Err(error @ IskinError::Storage(_)) => return Err(error),
                // LLM hiccups and rejected actions are survivable: tell the
                // model what happened and try the next step.
                Err(error) => {
                    eprintln!("  step failed: {error}");
                    pending_facts.push(observation_fact(
                        format!("Step {step} failed with error: {error}"),
                        FactKind::Experience,
                        session_entity,
                    ));
                    continue;
                }
            };

        println!("  action:   {:?}", result.action);
        println!("  expected: {}", result.transition.expected_state);
        println!(
            "  result:   {}",
            truncate_chars(&result.action_result.summary(), RESULT_SUMMARY_MAX_CHARS)
        );

        if let Action::TaskSolved { summary } = &result.action {
            println!(
                "\niskin demo: goal reported complete (TaskSolved: {summary}) after {step} step(s)"
            );
            println!(
                "check {} for the generated project",
                workspace_root.display()
            );
            return Ok(());
        }

        pending_facts.push(feedback_fact(
            step,
            &result.action,
            &result.action_result,
            session_entity,
        ));
    }

    println!("\niskin demo: stopped after {MAX_STEPS} steps without the goal being reported done");
    println!("check {} for partial results", workspace_root.display());
    Ok(())
}

/// Build a feedback fact describing an executed action and its outcome, so
/// the next pipeline step can see what already happened.
fn feedback_fact(step: usize, action: &Action, result: &ActionResult, entity: EntityId) -> Fact {
    let status = if result.is_success() {
        "succeeded"
    } else {
        "failed"
    };
    let statement = format!(
        "Step {step}: action {} {status} with output: {}",
        action_summary(action),
        truncate_chars(&result.summary(), RESULT_SUMMARY_MAX_CHARS),
    );
    observation_fact(statement, FactKind::Observation, entity)
}

/// Build a fact bound to the demo session entity. The store assigns the
/// real id on insert.
fn observation_fact(statement: String, kind: FactKind, entity: EntityId) -> Fact {
    Fact {
        id: FactId(0),
        kind,
        source: FactSource::ToolReturned,
        entities: vec![entity],
        statement,
        confidence: 1.0,
        valid_from: None,
        valid_until: None,
        recorded_at: current_unix_timestamp(),
        access_count: 0,
    }
}

/// Human-readable one-line summary of an action.
fn action_summary(action: &Action) -> String {
    match action {
        Action::ReadFile { path } => format!("ReadFile {path}"),
        Action::WriteFile { path, .. } => format!("WriteFile {path}"),
        Action::ListDirectory { path } => format!("ListDirectory {path}"),
        Action::RunCommand { command } => format!("RunCommand `{command}`"),
        Action::TaskSolved { summary } => format!("TaskSolved: {summary}"),
        Action::InsufficientData { question } => format!("InsufficientData: {question}"),
        Action::TaskFailed { reason } => format!("TaskFailed: {reason}"),
    }
}

/// Truncate text to at most `max_chars` characters (not bytes, so multi-byte
/// code points are never split), appending a marker when truncated.
fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut truncated: String = trimmed.chars().take(max_chars).collect();
    truncated.push_str(" [...truncated]");
    truncated
}

/// Current wall-clock time as a Unix timestamp in seconds.
fn current_unix_timestamp() -> Timestamp {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is set before the Unix epoch")
        .as_secs() as Timestamp
}

#[cfg(test)]
mod tests {
    use super::UserConfig;

    #[test]
    fn user_config_parses_allow_shell() {
        let json = r#"{"api_key": "test", "allow_shell_commands": true}"#;
        let config: UserConfig = serde_json::from_str(json).unwrap();
        assert!(config.allow_shell_commands);
        assert_eq!(config.api_key, "test");
    }

    #[test]
    fn user_config_defaults_shell_to_false() {
        let json = r#"{"api_key": "test"}"#;
        let config: UserConfig = serde_json::from_str(json).unwrap();
        assert!(!config.allow_shell_commands);
    }
}
