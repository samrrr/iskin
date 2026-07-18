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

use clap::Parser;
use serde::Deserialize;

use iskin_core::intent::IntentDecomposer;
use iskin_core::orchestrator::OrchestratorComponents;
use iskin_core::planner::Planner;
use iskin_env::Env;
use iskin_llm::cache::CacheLayer;
use iskin_llm::DeepSeekClient;
use iskin_memory::WorldModel;
use iskin_tools::ToolExecutorImpl;
use iskin_types::config::{LayerSettings, Limits, WorkspacePaths};
use iskin_types::traits::{FactStore, IskinError, LlmCaller, LlmRequest, ToolExecutor};

/// Log file name for the process-wide iskin_logger. Resolved to an
/// absolute path against the startup working directory at init time, so
/// later `set_current_dir` calls (workspace entry) cannot displace it.
const LOG_FILE_NAME: &str = "iskin.log";
/// Maximum pipeline iterations before giving up on the goal.
const MAX_STEPS: usize = 8;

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
    // Logger init is the VERY FIRST thing — even a CLI parse failure
    // leaves a trace. Resolve to an absolute path so the file location
    // does not silently move when the process later enters the workspace
    // directory (`set_current_dir` in build_orchestrator_components).
    let log_path = std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join(LOG_FILE_NAME);
    iskin_logger::init(log_path.to_str().unwrap_or(LOG_FILE_NAME));
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "log file opened: {}",
        log_path.display()
    );
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "iskin v{} starting",
        env!("CARGO_PKG_VERSION")
    );
    println!("iskin log: {}", log_path.display());

    let cli = Cli::parse();

    if cli.demo {
        let user_config = match load_user_config(cli.config.as_deref()) {
            Ok(config) => config,
            Err(message) => {
                eprintln!("iskin demo: {message} (see iskin.log for details)");
                iskin_logger::log!(iskin_logger::Level::Error, "demo config error: {message}");
                std::process::exit(2);
            }
        };

        if let Err(error) = run_demo(&user_config, cli.workspace.as_str()).await {
            eprintln!("iskin demo failed: {error} (see iskin.log for details)");
            iskin_logger::log!(iskin_logger::Level::Error, "demo failed: {error}");
            std::process::exit(1);
        }
    } else {
        let user_config = match load_user_config(cli.config.as_deref()) {
            Ok(config) => config,
            Err(message) => {
                eprintln!("iskin server: {message} (see iskin.log for details)");
                iskin_logger::log!(iskin_logger::Level::Error, "config error: {message}");
                std::process::exit(2);
            }
        };

        let components = match build_orchestrator_components(&user_config, cli.workspace.as_str()) {
            Ok(components) => components,
            Err(error) => {
                eprintln!(
                    "iskin server: failed to build orchestrator: {error} \
                     (see iskin.log for details)"
                );
                iskin_logger::log!(
                    iskin_logger::Level::Error,
                    "failed to build orchestrator: {error}"
                );
                std::process::exit(1);
            }
        };

        let bind_address = format!("127.0.0.1:{}", cli.port);
        let state = api::spawn_orchestrated_stream(components);
        let router = api::build_router(state);

        println!("iskin Web UI listening on http://{bind_address}");
        println!("iskin WebSocket API listening on ws://{bind_address}/ws");
        iskin_logger::log!(
            iskin_logger::Level::Info,
            "listening on {bind_address} (HTTP + WS)"
        );

        let listener = match tokio::net::TcpListener::bind(&bind_address).await {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("iskin: cannot bind {bind_address}: {error} (see iskin.log for details)");
                iskin_logger::log!(
                    iskin_logger::Level::Error,
                    "cannot bind {bind_address}: {error}"
                );
                std::process::exit(1);
            }
        };

        if let Err(error) = axum::serve(listener, router).await {
            eprintln!("iskin: server error: {error} (see iskin.log for details)");
            iskin_logger::log!(iskin_logger::Level::Error, "server error: {error}");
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

    // FactFeed query LLM — lightweight keyword extraction between steps.
    let query_llm = make_cached_llm(api_key, &settings, &cache_db)?;
    let query_llm: Arc<dyn LlmCaller + Send + Sync> = Arc::new(query_llm);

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
        tool_executor,
        limits,
        session_entity,
        max_impl_steps: MAX_STEPS,
        planner: Some(planner),
        intent_decomposer: Some(intent_decomposer),
        two_stage_decomposer: None,
        stream_event_tx: None,
        query_llm,
    })
}

// ── Demo pipeline ────────────────────────────────────────────────────────
/// Wire all crates together and loop the pipeline until the LLM reports the
/// goal complete (termination action) or `MAX_STEPS` is exhausted.
async fn run_demo(user_config: &UserConfig, workspace_override: &str) -> Result<(), IskinError> {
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

    // RunCommand executes in the process working directory.
    std::env::set_current_dir(&workspace_root).map_err(|error| {
        IskinError::Env(format!(
            "cannot enter workspace '{}': {error}",
            workspace_root.display()
        ))
    })?;

    // Build components the same way the server does.
    let components =
        build_orchestrator_components(user_config, workspace_root.to_str().unwrap_or("."))?;
    let orchestrator = iskin_core::orchestrator::Orchestrator::new(components);

    println!("iskin demo: workspace {}", workspace_root.display());
    println!("goal: {}", GOAL_STATEMENT);

    let (inbound_sender, inbound_receiver) = tokio::sync::mpsc::channel(1);
    let (outbound_sender, mut outbound_receiver) = tokio::sync::mpsc::channel(1);

    let demo_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

    inbound_sender
        .send(iskin_types::stream::InboundUserMessage {
            id: format!("msg_demo_{}", uuid::Uuid::new_v4()),
            text: GOAL_STATEMENT.to_string(),
            timestamp: chrono::Utc::now(),
        })
        .await
        .expect("demo orchestrator must accept inbound message");

    drop(inbound_sender);

    // Collect all responses from the orchestrator.
    while let Some(response) = outbound_receiver.recv().await {
        println!(
            "
[demo] result: {}",
            response.text
        );
    }

    // Start the orchestrator and wait for the single response.
    demo_handle
        .await
        .expect("demo orchestrator panicked")
        .expect("demo orchestrator failed");

    println!(
        "
iskin demo completed; check {} for results",
        workspace_root.display()
    );
    Ok(())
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
