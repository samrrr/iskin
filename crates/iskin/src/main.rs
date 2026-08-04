//! iskin — binary entry point.
//!
//! Two modes:
//! - `--demo` — M1 hardcoded end-to-end pipeline run (hello-world project).
//! - default  — WebSocket API server (single `ws://…/ws` endpoint, JSON
//!   envelope protocol; see `docs/design/interface.md`). M2.3b wires
//!   the server to the Conversation stream (`api::spawn_conversation_stream`),
//!   a simple acknowledging loop — LLM intent decomposition and forwarding
//!   to the main session arrive in M2.6.

mod api;

use std::sync::{Arc, Mutex};

use clap::Parser;
use serde::Deserialize;

use iskin_core::orchestrator::OrchestratorComponents;
use iskin_env::Env;
use iskin_llm::cache::CacheLayer;
use iskin_llm::DeepSeekClient;
use iskin_prompts::SystemPrompts;
use iskin_tools::ToolExecutorImpl;
use iskin_types::config::{LayerSettings, Limits, ThinkingLevel};
use iskin_types::traits::{IskinError, LlmRequest, ToolExecutor};

/// Log file name for the process-wide iskin_logger. Resolved against
/// the data directory at init time, so later `set_current_dir` calls
/// (project-directory entry) cannot displace it.
const LOG_FILE_NAME: &str = "iskin.log";
/// Maximum pipeline iterations before giving up on the goal.
const MAX_STEPS: usize = 8;

// ── CLI ──────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "iskin",
    version = "0.1.0",
    about = "Cognitive architecture agent"
)]
struct Cli {
    /// Path to config.user JSON file.
    #[arg(long)]
    config: Option<String>,

    /// WebSocket server port (default 8080).
    #[arg(long, default_value = "8080")]
    port: u16,
}

// ── Demo types (unchanged from M1) ───────────────────────────────────────

/// User-provided settings loaded from `config.user` (JSON).
///
/// See `config.user.example` for the expected shape.
#[derive(Deserialize)]
struct UserConfig {
    /// API key for the LLM provider.
    api_key: String,
    /// LLM model name. Default: "deepseek-v4-flash".
    #[serde(default = "default_model")]
    model: String,
    /// Whether RunCommand (shell) actions are allowed. Defaults to
    /// `false` when the field is missing.
    #[serde(default)]
    allow_shell_commands: bool,
    /// Path to data directory (log, memory, cache). Relative to the
    /// workspace (config) directory. Default: "data".
    #[serde(default = "default_data_dir")]
    data_dir: String,
    /// Path to project/work directory (file operations). Relative to
    /// the workspace (config) directory. Default: "project".
    #[serde(default = "default_project_dir")]
    project_dir: String,
}

fn default_model() -> String {
    "deepseek-v4-flash".to_string()
}

fn default_data_dir() -> String {
    "data".to_string()
}

fn default_project_dir() -> String {
    "project".to_string()
}

// ── main ─────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    // Load user config first so we know the resolved data directory
    // before initialising the logger (the log file lives under data_dir).
    let user_config = match load_user_config(cli.config.as_deref()) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("iskin: {message}");
            std::process::exit(2);
        }
    };

    // Resolve directories from current directory and UserConfig overrides.
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let data_dir = cwd.join(&user_config.data_dir);
    let project_dir = cwd.join(&user_config.project_dir);

    // Create data_dir up front so the log file can be written.
    if let Err(error) = std::fs::create_dir_all(&data_dir) {
        eprintln!(
            "iskin: cannot create data directory '{}': {error}",
            data_dir.display()
        );
        std::process::exit(1);
    }

    // Logger init — log file resolves to an absolute path under data_dir.
    let log_path = data_dir.join(LOG_FILE_NAME);
    let log_path_abs = log_path.canonicalize().unwrap_or_else(|_| log_path.clone());
    iskin_logger::init(log_path_abs.to_str().unwrap_or(LOG_FILE_NAME));
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "log file opened: {}",
        log_path_abs.display()
    );
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "iskin v{}",
        env!("CARGO_PKG_VERSION")
    );
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "data_dir={} project_dir={}",
        data_dir.display(),
        project_dir.display(),
    );
    println!("iskin log: {}", log_path_abs.display());

    let components =
        match build_orchestrator_components(&user_config, &data_dir, &project_dir)
        {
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

    iskin_logger::log!(
        iskin_logger::Level::Info,
        "Web UI listening on http://{bind_address}"
    );
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "WebSocket API listening on ws://{bind_address}/ws"
    );
    // ⚠️ DO NOT REMOVE — this is the only way the user knows where to open the browser.
    println!("Open: http://{bind_address}");

    let listener = match tokio::net::TcpListener::bind(&bind_address).await {
        Ok(listener) => listener,
        Err(error) => {
            iskin_logger::log!(
                iskin_logger::Level::Error,
                "cannot bind {bind_address}: {error}"
            );
            std::process::exit(1);
        }
    };

        if let Err(error) = axum::serve(listener, router).await {
            iskin_logger::log!(iskin_logger::Level::Error, "server error: {error}");
            std::process::exit(1);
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
        "config.user not found in workspace. Copy config.user.example to config.user \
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
    log_sender: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
) -> Result<CacheLayer, IskinError> {
    let mut inner = DeepSeekClient::new(api_key.to_string(), Arc::clone(settings))?;
    if let Some(sender) = log_sender {
        inner = inner.with_log_sender(sender.clone());
    }
    CacheLayer::new(
        Box::new(inner),
        cache_params_from_settings(settings),
        Some(cache_db.to_path_buf()),
    )
}
/// Resolve the shared LLM cache database path inside the data directory,
/// creating the `cache/` directory if needed.
fn prepare_cache_db(data_dir: &std::path::Path) -> Result<std::path::PathBuf, IskinError> {
    let cache_db = data_dir.join("cache").join("llm_cache.db");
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
/// Directories are created if they don't exist. Memory and cache live
/// under `data_dir`; prompts under `config_dir`; file operations are
/// sandboxed to `project_dir`.
fn build_orchestrator_components(
    user_config: &UserConfig,
    data_dir: &std::path::Path,
    project_dir: &std::path::Path,
) -> Result<OrchestratorComponents, IskinError> {
    let api_key = &user_config.api_key;

    // Create required subdirectories.
    let prompts_dir = std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join("prompts");

    std::fs::create_dir_all(&prompts_dir).map_err(|error| {
        IskinError::Env(format!(
            "cannot create prompts dir '{}': {error}",
            prompts_dir.display()
        ))
    })?;
    std::fs::create_dir_all(project_dir).map_err(|error| {
        IskinError::Env(format!(
            "cannot create project dir '{}': {error}",
            project_dir.display()
        ))
    })?;

    // M4.1: set static config constants (FoldersConfig in future milestones).
    iskin_config::set_storage_path(data_dir.to_path_buf());
    iskin_config::set_workspace_path(project_dir.to_path_buf());

    let settings = Arc::new(LayerSettings {
        model: user_config.model.clone(),
        thinking: ThinkingLevel::High,
        temperature: 0.4,
    });
    let limits = Arc::new(Limits::test_default());

    // Shared channel for API interaction logs → Web UI.
    let (log_tx, _log_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    // Shared SQLite LLM cache — one database, one connection per caller.
    let cache_db = prepare_cache_db(data_dir)?;

    // implementation session LLM caller (the worker that drives AgentCore).
    let impl_llm = make_cached_llm(api_key, &settings, &cache_db, Some(&log_tx))?;

    match impl_llm.stats() {
        Ok(stats) => iskin_logger::log!(
            iskin_logger::Level::Info,
            "LLM cache: {} entries, {} hits, {} estimated tokens saved",
            stats.entries,
            stats.hits,
            stats.tokens_saved
        ),
        Err(error) => iskin_logger::log!(
            iskin_logger::Level::Error,
            "[cache] stats unavailable: {error}"
        ),
    }

    // Tool executor — all world-mutating code and its safety policy.
    std::env::set_current_dir(project_dir).map_err(|error| {
        IskinError::Env(format!(
            "cannot enter project directory '{}': {error}",
            project_dir.display()
        ))
    })?;
    let env = Env::new_default();
    let tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>> = Arc::new(Mutex::new(Box::new(
        ToolExecutorImpl::new(Box::new(env), user_config.allow_shell_commands),
    )));

    // M3.4: load sessions from disk on startup.
    let mut session_registry = iskin_session::SessionRegistry::load_from_disk(data_dir)
        .unwrap_or_else(|err| {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "cannot load sessions from disk: {err}; starting with empty registry"
            );
            iskin_session::SessionRegistry::new()
        });

    // Load system prompts from .md files in prompts_dir.
    let prompts_dir_for_load = prompts_dir.clone();
    let system_prompts = SystemPrompts::load(&prompts_dir_for_load).unwrap_or_else(|err| {
        iskin_logger::log!(
            iskin_logger::Level::Warning,
            "cannot load system prompts from '{}': {err}; using defaults",
            prompts_dir_for_load.display()
        );
        SystemPrompts::defaults()
    });

    iskin_core::session_registry::ensure_orchestrator_sessions(
        &mut session_registry,
        &system_prompts,
    );

    let session_count = session_registry.len();
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "session registry initialised: {session_count} session(s) loaded"
    );

    let session_registry = Arc::new(tokio::sync::RwLock::new(session_registry));

    Ok(OrchestratorComponents {
        llm_caller: Arc::new(impl_llm),
        conv_llm_caller: None,
        tool_executor,
        limits,
        max_impl_steps: MAX_STEPS,
        stream_event_tx: None,
        session_registry: Some(session_registry),
        data_dir: data_dir.to_path_buf(),
    })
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
        assert_eq!(config.data_dir, "data");
        assert_eq!(config.project_dir, "project");
    }

    #[test]
    fn user_config_defaults_shell_to_false() {
        let json = r#"{"api_key": "test"}"#;
        let config: UserConfig = serde_json::from_str(json).unwrap();
        assert!(!config.allow_shell_commands);
        assert_eq!(config.data_dir, "data");
        assert_eq!(config.project_dir, "project");
    }

    #[test]
    fn user_config_custom_dirs() {
        let json = r#"{"api_key": "test", "data_dir": "mydata", "project_dir": "myproject"}"#;
        let config: UserConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.data_dir, "mydata");
        assert_eq!(config.project_dir, "myproject");
    }
}
