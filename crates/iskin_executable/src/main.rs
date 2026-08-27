//! iskin -- binary entry point.
//!
//! WebSocket API server (single `ws://…/ws` endpoint, JSON
//! envelope protocol). Stage machine drives the planning pipeline
//! across stages 0-5.

// The CLI intentionally prints startup errors and the server URL directly
// to the terminal (this is the primary user-facing output channel).
#![allow(clippy::print_stderr, clippy::print_stdout)]

use iskin::api;

use std::sync::{Arc, Mutex};

use clap::Parser;
use serde::{Deserialize, Serialize};

use iskin_core::orchestrator::OrchestratorComponents;
use iskin_env::Env;
use iskin_llm::DeepSeekClient;
use iskin_tools::ToolExecutorImpl;
use iskin_types::config::{LayerSettings, Limits, ThinkingLevel};
use iskin_types::traits::{IskinError, LlmCaller, ToolExecutor};

/// Directory (under the storage path) holding the per-run log files. Each
/// process run writes its own timestamped file inside this directory.
const LOGS_DIR_NAME: &str = "logs";
/// Maximum pipeline iterations before giving up on the goal.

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

    /// Path to folders-config.json. Defaults to cwd/folders-config.json.
    /// Paths inside the file are resolved relative to the directory containing it.
    #[arg(long)]
    folders_config: Option<String>,

    /// Override the LLM API base URL. Only applies to the "deepseek" provider.
    /// Useful for tests that run a mock API server.
    #[arg(long)]
    llm_base_url: Option<String>,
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
    /// Whether `run_command` (shell) is allowed. Defaults to `true` when the
    /// field is missing: reading code in this project means writing and running
    /// scripts, so sessions without a shell cannot do their job. Set it to
    /// `false` to turn the tool off entirely.
    #[serde(default = "default_allow_shell_commands")]
    allow_shell_commands: bool,
}

fn default_provider() -> String {
    "deepseek".to_string()
}

fn default_model() -> String {
    "deepseek-v4-flash".to_string()
}

fn default_allow_shell_commands() -> bool {
    true
}

/// Resolve storage and workspace paths from config file or defaults.
///
/// 1. If `--folders-config <path>` given, load from that file.
///    Paths inside are resolved relative to the directory containing the config.
/// 2. Else if `cwd/folders-config.json` exists, load from it.
/// 3. Else fallback to `cwd/data` and `cwd/project`.
fn resolve_paths(
    cwd: &std::path::Path,
    config_path: Option<&str>,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let config_dir: std::path::PathBuf;
    let config: Option<iskin_types::FoldersConfig>;

    if let Some(provided) = config_path {
        let path = std::path::Path::new(provided);
        config_dir = path.parent().unwrap_or(cwd).to_path_buf();
        config = load_folders_config(path);
    } else {
        let default_path = cwd.join("folders-config.json");
        if default_path.exists() {
            config_dir = cwd.to_path_buf();
            config = load_folders_config(&default_path);
        } else {
            config = None;
            config_dir = cwd.to_path_buf();
        }
    }

    match config {
        Some(cfg) => (
            config_dir.join(&cfg.storage_path),
            config_dir.join(&cfg.workspace_path),
        ),
        None => (cwd.join("data"), cwd.join("project")),
    }
}

fn load_folders_config(path: &std::path::Path) -> Option<iskin_types::FoldersConfig> {
    let contents = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&contents).ok()
}

// ── Machine info ─────────────────────────────────────────────────────────

/// One-line summary of the machine the process runs on (cross-platform via
/// `sysinfo`).
#[must_use]
fn machine_info() -> String {
    let system = sysinfo::System::new_all();
    let host = sysinfo::System::host_name().unwrap_or_else(|| "unknown".to_string());
    let os = sysinfo::System::long_os_version().unwrap_or_else(|| std::env::consts::OS.to_string());
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    let ram_bytes = system.total_memory();

    format!(
        "host={host} os={os} arch={} cpus={cpus} ram={:.1} GB pid={} args={}",
        std::env::consts::ARCH,
        ram_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        std::process::id(),
        std::env::args().collect::<Vec<_>>().join(" "),
    )
}

// ── main ─────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    // Resolve storage and workspace directories.
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let (storage_path, workspace_path) = resolve_paths(&cwd, cli.folders_config.as_deref());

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

    // Publish the shell policy before any session can be created: the
    // run_command tool reads it on every call.
    iskin_config::set_shell_allowed(user_config.allow_shell_commands);

    // Logger init -- each run writes its own timestamped log file under storage/logs/.
    let logs_dir = storage_path.join(LOGS_DIR_NAME);
    let log_path = iskin_logger::init(&logs_dir);
    iskin_logger::log!(iskin_logger::Level::Info, "{}", machine_info());
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "log file opened: {}",
        log_path.display()
    );
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "iskin v{}",
        env!("CARGO_PKG_VERSION")
    );
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "git: {} {}",
        env!("GIT_COMMIT"),
        if env!("GIT_DIRTY") == "true" {
            "(dirty -- uncommitted changes)"
        } else {
            "(clean)"
        }
    );
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "storage={} workspace={}",
        storage_path.display(),
        workspace_path.display(),
    );
    iskin_logger::log!(
        iskin_logger::Level::Info,
        "shell (run_command) {}",
        if user_config.allow_shell_commands {
            "enabled"
        } else {
            "DISABLED -- sessions cannot explore the codebase"
        }
    );
    println!("iskin log: {}", log_path.display());

    let components = match build_orchestrator_components(
        &user_config,
        &storage_path,
        &workspace_path,
        cli.llm_base_url.as_deref(),
    ) {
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
    // ⚠️ DO NOT REMOVE -- this is the only way the user knows where to open the browser.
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
/// Optional: `storage/config/config.json.user` -- merged on top (deep merge).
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
    if config.provider != "mock" && (key.is_empty() || key.contains("your-")) {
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
        (base_val, override_value) => *base_val = override_value.clone(),
    }
}

// ── LLM client ─────────────────────────────────────────────────────────
fn make_llm(
    api_key: &str,
    provider: &str,
    settings: &Arc<LayerSettings>,
    log_sender: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
    base_url_override: Option<&str>,
) -> Result<Arc<dyn LlmCaller + Send + Sync>, IskinError> {
    match provider {
        "deepseek" => {
            let mut inner = DeepSeekClient::new(api_key.to_string(), Arc::clone(settings))?;
            if let Some(url) = base_url_override {
                inner = inner.with_base_url(url.to_string());
            }
            if let Some(sender) = log_sender {
                inner = inner.with_log_sender(sender.clone());
            }
            Ok(Arc::new(inner))
        }
        "mock" => Ok(Arc::new(iskin_llm::mock::MockCaller)),
        other => Err(IskinError::Llm(format!(
            "unknown provider '{}'. Supported: deepseek, mock",
            other
        ))),
    }
}

// ── Demo pipeline ────────────────────────────────────────────────────────
/// Build [`OrchestratorComponents`] for the server mode. Creates all
/// sub-components: Env, three LLM callers (Impl, Planner,
/// Decomposer), ToolExecutorImpl, Planner, IntentDecomposer.
///
/// Directories are created if they don't exist. Cache lives
/// under `data_dir`; prompts under `config_dir`; file operations are
/// sandboxed to `project_dir`.
fn build_orchestrator_components(
    user_config: &UserConfig,
    storage_path: &std::path::Path,
    workspace_path: &std::path::Path,
    llm_base_url: Option<&str>,
) -> Result<OrchestratorComponents, IskinError> {
    let api_key = &user_config.api_key;

    // Create required subdirectories.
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

    // implementation session LLM caller.
    let llm_caller = make_llm(
        api_key,
        &user_config.provider,
        &settings,
        Some(&log_tx),
        llm_base_url,
    )?;

    // Tool executor -- all world-mutating code and its safety policy.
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

    // Stage 0 creates the dialogue session -- no need to pre-seed
    // conversation/main sessions.

    Ok(OrchestratorComponents {
        llm_caller,
        model: user_config.model.clone(),
        tool_executor,
        limits,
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
    fn user_config_defaults_shell_to_true() {
        // Sessions explore the codebase by running scripts; a missing flag must
        // not silently blind them.
        let json = r#"{"api_key": "test"}"#;
        let config: UserConfig = serde_json::from_str(json).unwrap();
        assert!(config.allow_shell_commands);
        assert_eq!(config.provider, "deepseek");
    }

    #[test]
    fn user_config_honours_explicit_shell_false() {
        let json = r#"{"api_key": "test", "allow_shell_commands": false}"#;
        let config: UserConfig = serde_json::from_str(json).unwrap();
        assert!(!config.allow_shell_commands);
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
        assert!(config.allow_shell_commands, "shell defaults to on");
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
        assert!(result.unwrap_err().contains("api.json"));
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
