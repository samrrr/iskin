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
use serde::{Deserialize, Serialize};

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
    /// WebSocket server port (default 8080).
    #[arg(long, default_value = "8080")]
    port: u16,
}

// ── Config types ─────────────────────────────────────────────────────────

/// User-provided settings loaded from `storage/config/api.json`.
#[derive(Debug, Deserialize, Serialize)]
struct UserConfig {
    /// LLM provider name. Default: "deepseek".
    #[serde(default = "default_provider")]
    provider: String,
    /// API key for the LLM provider.
    api_key: String,
    /// LLM model name. Default: "deepseek-v4-flash".
    #[serde(default = "default_model")]
    model: String,
    /// Whether RunCommand (shell) actions are allowed. Defaults to
    /// `false` when the field is missing.
    #[serde(default)]
    allow_shell_commands: bool,
}

fn default_provider() -> String {
    "deepseek".to_string()
}

fn default_model() -> String {
    "deepseek-v4-flash".to_string()
}

// ── main ─────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    // Resolve storage and workspace directories from cwd (fixed defaults).
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let storage_path = cwd.join("data");
    let workspace_path = cwd.join("project");

    // Set process-wide paths before anything else needs them.
    iskin_config::set_storage_path(storage_path.clone());
    iskin_config::set_workspace_path(workspace_path.clone());

    // Create storage dir up front so the log file can be written.
    if let Err(error) = std::fs::create_dir_all(&storage_path) {
        eprintln!(
            "iskin: cannot create storage directory '{}': {error}",
            storage_path.display()
        );
        std::process::exit(1);
    }
    // Ensure the config subdirectory exists for api.json.
    if let Err(error) = std::fs::create_dir_all(storage_path.join("config")) {
        eprintln!(
            "iskin: cannot create config directory '{}': {error}",
            storage_path.join("config").display()
        );
        std::process::exit(1);
    }

    // Load user config from storage/config/api.json.
    let user_config = match load_user_config(&storage_path) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("iskin: {message}");
            std::process::exit(2);
        }
    };

    // Logger init — log file resolves to an absolute path under storage.
    let log_path = storage_path.join(LOG_FILE_NAME);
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
        "storage={} workspace={}",
        storage_path.display(),
        workspace_path.display(),
    );
    println!("iskin log: {}", log_path_abs.display());

    let components =
        match build_orchestrator_components(&user_config, &storage_path, &workspace_path) {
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

/// Load user settings from `{storage_path}/config/api.json`.
///
/// Required: `storage/config/api.json` with at least `provider` and `api_key`.
/// Optional: `storage/config/config.json.user` — merged on top (deep merge).
fn load_user_config(storage_path: &std::path::Path) -> Result<UserConfig, String> {
    let api_json_path = storage_path.join("config").join("api.json");
    let api_path_str = api_json_path.to_string_lossy();

    let content = std::fs::read_to_string(&api_json_path)
        .map_err(|error| format!("{api_path_str}: {error}"))?;
    let mut config: UserConfig = serde_json::from_str(&content)
        .map_err(|error| format!("{api_path_str}: invalid config: {error}"))?;

    // Optional merge from config.json.user if it exists.
    let user_json_path = storage_path.join("config").join("config.json.user");
    if user_json_path.exists() {
        let user_content = std::fs::read_to_string(&user_json_path)
            .map_err(|error| format!("{}: {error}", user_json_path.display()))?;
        let mut base: serde_json::Value =
            serde_json::to_value(&config).map_err(|e| format!("serialize: {e}"))?;
        let override_val: serde_json::Value = serde_json::from_str(&user_content)
            .map_err(|error| format!("{}: invalid config: {error}", user_json_path.display()))?;
        deep_merge_json(&mut base, &override_val);
        config = serde_json::from_value(base).map_err(|error| format!("merged config: {error}"))?;
    }

    let key = config.api_key.trim();
    if key.is_empty() || key.contains("your-") {
        return Err("api_key is empty or a placeholder. \
             Create storage/config/api.json with your real API key."
            .to_string());
    }
    Ok(UserConfig {
        api_key: key.to_string(),
        ..config
    })
}

/// Deep-merge `override_val` into `base`, taking values from override for
/// keys present in both, and adding new keys from override.
fn deep_merge_json(base: &mut serde_json::Value, override_val: &serde_json::Value) {
    match (base, override_val) {
        (serde_json::Value::Object(base_map), serde_json::Value::Object(override_map)) => {
            for (key, val) in override_map {
                match base_map.get_mut(key) {
                    Some(base_val) => deep_merge_json(base_val, val),
                    None => {
                        base_map.insert(key.clone(), val.clone());
                    }
                }
            }
        }
        (base_val, override_val) => *base_val = override_val.clone(),
    }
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
    storage_path: &std::path::Path,
    workspace_path: &std::path::Path,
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
    std::fs::create_dir_all(workspace_path).map_err(|error| {
        IskinError::Env(format!(
            "cannot create workspace dir '{}': {error}",
            workspace_path.display()
        ))
    })?;

    let settings = Arc::new(LayerSettings {
        model: user_config.model.clone(),
        thinking: ThinkingLevel::High,
        temperature: 0.4,
    });
    let limits = Arc::new(Limits::test_default());

    // Shared channel for API interaction logs → Web UI.
    let (log_tx, _log_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    // Shared SQLite LLM cache — one database, one connection per caller.
    let cache_db = prepare_cache_db(storage_path)?;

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
    std::env::set_current_dir(workspace_path).map_err(|error| {
        IskinError::Env(format!(
            "cannot enter workspace directory '{}': {error}",
            workspace_path.display()
        ))
    })?;
    let env = Env::new_default();
    let tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>> = Arc::new(Mutex::new(Box::new(
        ToolExecutorImpl::new(Box::new(env), user_config.allow_shell_commands),
    )));

    // M3.4: load sessions from disk on startup.
    let session_registry = iskin_session::SessionRegistry::load_from_disk(storage_path)
        .unwrap_or_else(|err| {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "cannot load sessions from disk: {err}; starting with empty registry"
            );
            iskin_session::SessionRegistry::new()
        });

    // Load system prompts from .md files in prompts_dir.
    let prompts_dir_for_load = prompts_dir.clone();
    let _system_prompts = SystemPrompts::load(&prompts_dir_for_load).unwrap_or_else(|err| {
        iskin_logger::log!(
            iskin_logger::Level::Warning,
            "cannot load system prompts from '{}': {err}; using defaults",
            prompts_dir_for_load.display()
        );
        SystemPrompts::defaults()
    });

    // Stage 0 creates the dialogue session — no need to pre-seed
    // conversation/main sessions.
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
        data_dir: storage_path.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::{load_user_config, UserConfig};

    #[test]
    fn user_config_parses_allow_shell() {
        let json = r#"{"api_key": "test", "allow_shell_commands": true}"#;
        let config: UserConfig = serde_json::from_str(json).unwrap();
        assert!(config.allow_shell_commands);
        assert_eq!(config.api_key, "test");
        assert_eq!(config.provider, "deepseek");
    }

    #[test]
    fn user_config_defaults_shell_to_false() {
        let json = r#"{"api_key": "test"}"#;
        let config: UserConfig = serde_json::from_str(json).unwrap();
        assert!(!config.allow_shell_commands);
        assert_eq!(config.provider, "deepseek");
    }

    #[test]
    fn load_user_config_reads_api_json() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config_dir = tmp.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("api.json"),
            r#"{"provider":"deepseek","api_key":"sk-test-1234"}"#,
        )
        .unwrap();

        let config = load_user_config(tmp.path()).expect("load user config");
        assert_eq!(config.api_key, "sk-test-1234");
        assert_eq!(config.provider, "deepseek");
        assert!(!config.allow_shell_commands);
    }

    #[test]
    fn load_user_config_merges_user_json() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config_dir = tmp.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("api.json"),
            r#"{"provider":"deepseek","api_key":"sk-test-1234"}"#,
        )
        .unwrap();
        std::fs::write(
            config_dir.join("config.json.user"),
            r#"{"model":"deepseek-v4-pro","allow_shell_commands":true}"#,
        )
        .unwrap();

        let config = load_user_config(tmp.path()).expect("load user config");
        assert_eq!(config.api_key, "sk-test-1234");
        assert_eq!(config.model, "deepseek-v4-pro");
        assert!(config.allow_shell_commands);
    }

    #[test]
    fn load_user_config_missing_api_json() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let result = load_user_config(tmp.path());
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("/config/api.json"));
    }

    #[test]
    fn load_user_config_empty_api_key() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config_dir = tmp.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("api.json"),
            r#"{"provider":"deepseek","api_key":""}"#,
        )
        .unwrap();

        let result = load_user_config(tmp.path());
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("api_key is empty"));
    }

    #[test]
    fn load_user_config_placeholder_api_key() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config_dir = tmp.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("api.json"),
            r#"{"provider":"deepseek","api_key":"sk-your-key-here"}"#,
        )
        .unwrap();

        let result = load_user_config(tmp.path());
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("api_key is empty or a placeholder"));
    }
}
