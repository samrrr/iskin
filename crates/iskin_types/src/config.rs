//! Configuration vocabulary (D5: hybrid strategy).
//!
//! Structures deserialized from the JSON config file. Split into two
//! access categories:
//! - [`WorkspacePaths`] — process-wide infrastructure, exposed globally
//!   through `iskin_config::paths()` after forced init in `main()`.
//! - [`LayerSettings`] / [`AllLayerSettings`] / [`Limits`] — behavioral
//!   settings, passed through constructors (`Arc<T>` dependency injection)
//!   so different reasoning streams can use different models.

use std::path::PathBuf;

/// Directory name of the IskIn data root inside the user's home directory.
const DEFAULT_ROOT_DIR_NAME: &str = ".iskin";
/// Subdirectory of the data root holding prompt templates.
const PROMPTS_DIR_NAME: &str = "prompts";

/// Default width limit for one plan group (plan-model.md).
const DEFAULT_MAX_GROUP_CHILDREN: usize = 10;
/// Default nesting-depth limit for a plan graph (plan-model.md).
const DEFAULT_MAX_PLAN_DEPTH: usize = 5;

fn default_max_group_children() -> usize {
    DEFAULT_MAX_GROUP_CHILDREN
}

fn default_max_plan_depth() -> usize {
    DEFAULT_MAX_PLAN_DEPTH
}

/// Default cap on concurrent implementation sessions (plan-model.md — M2.9).
const DEFAULT_MAX_PARALLEL_IMPLS: usize = 4;

fn default_max_parallel_impls() -> usize {
    DEFAULT_MAX_PARALLEL_IMPLS
}

/// Default batch size for FactFeed — max facts injected per system message.
const DEFAULT_FACT_FEED_BATCH_SIZE: usize = 10;
/// Default tail bytes for FactFeed query-LLM window.
const DEFAULT_FACT_FEED_TAIL_BYTES: usize = 2048;
/// Default max context window in tokens.
const DEFAULT_MAX_CONTEXT_TOKENS: usize = 65536;
/// Default recent-token budget kept after compaction (session-structure.md §3.2).
const DEFAULT_KEEP_RECENT_TOKENS: usize = 40000;

fn default_fact_feed_batch_size() -> usize {
    DEFAULT_FACT_FEED_BATCH_SIZE
}

fn default_fact_feed_tail_bytes() -> usize {
    DEFAULT_FACT_FEED_TAIL_BYTES
}

fn default_max_context_tokens() -> usize {
    DEFAULT_MAX_CONTEXT_TOKENS
}

fn default_keep_recent_tokens() -> usize {
    DEFAULT_KEEP_RECENT_TOKENS
}

/// Workspace paths — process-wide infrastructure. Identical for every
/// layer and every reasoning stream, immutable for the process lifetime.
///
/// Three-directory layout:
/// - `config_dir` — where `config.user` and `prompts/` live.
/// - `data_dir`   — runtime artifacts: log, memory/, cache/, sessions/.
/// - `project_dir` — file operations target (read/write/run sandbox).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct WorkspacePaths {
    /// Config directory — where config.user and prompts/ live.
    pub config_dir: PathBuf,
    /// Data directory — log file, memory/, cache/, sessions/.
    pub data_dir: PathBuf,
    /// Project directory — where file operations (read/write/run) happen.
    pub project_dir: PathBuf,
    /// Prompt templates directory (under config_dir).
    pub prompts_dir: PathBuf,
}

impl Default for WorkspacePaths {
    /// Default layout: `~/.iskin/{data,project,prompts}`.
    fn default() -> Self {
        // Falling back to the current directory keeps the default usable in
        // environments without a home directory (e.g. bare containers); the
        // fallback is visible in the resulting paths, not silently absorbed.
        let home_directory = std::env::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let root = home_directory.join(DEFAULT_ROOT_DIR_NAME);
        Self {
            config_dir: root.clone(),
            data_dir: root.join("data"),
            project_dir: root.join("project"),
            prompts_dir: root.join(PROMPTS_DIR_NAME),
        }
    }
}

/// Reasoning-effort level requested from the LLM provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Off,
    Auto,
    High,
    Max,
}

/// LLM settings for one layer (role) or one reasoning stream.
/// Varies between streams — always injected, never global (D5).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct LayerSettings {
    pub model: String,
    pub thinking: ThinkingLevel,
    pub temperature: f64,
}

impl LayerSettings {
    /// Deterministic settings for unit tests: cheapest model, no thinking,
    /// temperature 0. Not a `Default` impl on purpose — production code must
    /// take settings from the config file, not from a silent default (P17).
    pub fn test_default() -> Self {
        Self {
            model: "deepseek-chat".to_string(),
            thinking: ThinkingLevel::Off,
            temperature: 0.0,
        }
    }
}

/// Per-layer LLM settings for every role in the system, as loaded from
/// the `layers` section of the config file.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct AllLayerSettings {
    pub ingress: LayerSettings,
    pub selector: LayerSettings,
    pub core: LayerSettings,
    pub recorder: LayerSettings,
    pub monitor: LayerSettings,
}

/// System-wide limits, as loaded from the `limits` section of the config
/// file. Injected as `Arc<Limits>` (D5).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct Limits {
    pub max_context_facts: usize,
    pub max_response_tokens: usize,
    /// Allow the RunCommand action. Defaults to `false` (shell commands
    /// disabled). Set to `true` only in trusted environments — RunCommand
    /// executes arbitrary shell commands with no sandboxing, unlike
    /// WriteFile which is confined to the workspace root.
    #[serde(default)]
    pub allow_shell_commands: bool,
    /// Hard width limit for a plan group: at most this many children per
    /// group (plan-model.md). Enforced by `Plan::validate`, not by the LLM.
    #[serde(default = "default_max_group_children")]
    pub max_group_children: usize,
    /// Hard depth limit for a plan graph: at most this many nesting levels,
    /// root counted as level 1 (plan-model.md). At the bottom level no
    /// further decomposition is allowed.
    #[serde(default = "default_max_plan_depth")]
    pub max_plan_depth: usize,
    /// Maximum number of implementation sessions running concurrently (M2.9).
    /// Independent plan leaves spawn in parallel up to this cap.
    /// A value of 1 forces sequential fallback behaviour.
    #[serde(default = "default_max_parallel_impls")]
    pub max_parallel_impls: usize,
    /// FactFeed: max facts injected per system message (fact-feed.md).
    #[serde(default = "default_fact_feed_batch_size")]
    pub fact_feed_batch_size: usize,
    /// FactFeed: tail bytes for the query-LLM window (fact-feed.md).
    #[serde(default = "default_fact_feed_tail_bytes")]
    pub fact_feed_tail_bytes: usize,
    /// Maximum context window in tokens for transcript rendering.
    #[serde(default = "default_max_context_tokens")]
    pub max_context_tokens: usize,
    /// Recent-token budget kept after compaction — messages from the tail
    /// that stay unchanged. Measured in tokens, not message count
    /// (session-structure.md §3.2).
    #[serde(default = "default_keep_recent_tokens")]
    pub keep_recent_tokens: usize,
}

impl Limits {
    /// Deterministic limits for unit tests. See
    /// [`LayerSettings::test_default`] for why this is not a `Default` impl.
    pub fn test_default() -> Self {
        Self {
            max_context_facts: 50,
            max_response_tokens: 4096,
            allow_shell_commands: false,
            max_group_children: DEFAULT_MAX_GROUP_CHILDREN,
            max_plan_depth: DEFAULT_MAX_PLAN_DEPTH,
            max_parallel_impls: DEFAULT_MAX_PARALLEL_IMPLS,
            fact_feed_batch_size: DEFAULT_FACT_FEED_BATCH_SIZE,
            fact_feed_tail_bytes: DEFAULT_FACT_FEED_TAIL_BYTES,
            max_context_tokens: DEFAULT_MAX_CONTEXT_TOKENS,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
        }
    }
}

/// The whole config file as deserialized from JSON, before validation.
/// Loading and validation live in the binary crate (`iskin_types` is
/// zero-IO vocabulary).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct RawConfig {
    pub workspace: WorkspacePaths,
    pub layers: AllLayerSettings,
    pub limits: Limits,
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL_CONFIG_JSON: &str = r#"{
        "workspace": {
            "config_dir": "/home/user/.iskin",
            "data_dir": "/home/user/.iskin/data",
            "project_dir": "/home/user/.iskin/project",
            "prompts_dir": "/home/user/.iskin/prompts"
        },
        "layers": {
            "ingress":  { "model": "deepseek-chat", "thinking": "auto", "temperature": 0.3 },
            "selector": { "model": "deepseek-chat", "thinking": "off",  "temperature": 0.1 },
            "core":     { "model": "deepseek-reasoner", "thinking": "high", "temperature": 0.4 },
            "recorder": { "model": "deepseek-chat", "thinking": "off",  "temperature": 0.2 },
            "monitor":  { "model": "deepseek-chat", "thinking": "off",  "temperature": 0.0 }
        },
        "limits": {
            "max_context_facts": 50,
            "max_response_tokens": 4096
        }
    }"#;

    #[test]
    fn test_raw_config_deserializes_from_json() {
        let config: RawConfig =
            serde_json::from_str(FULL_CONFIG_JSON).expect("full config JSON must deserialize");

        assert_eq!(
            config.workspace.config_dir,
            PathBuf::from("/home/user/.iskin")
        );
        assert_eq!(config.layers.ingress.thinking, ThinkingLevel::Auto);
        assert_eq!(config.layers.core.model, "deepseek-reasoner");
        assert_eq!(config.layers.core.thinking, ThinkingLevel::High);
        assert_eq!(config.layers.monitor.temperature, 0.0);
        assert_eq!(config.limits.max_context_facts, 50);
        assert_eq!(config.limits.max_response_tokens, 4096);
        // Flag absent from JSON — must default to false (shell disabled).
        assert!(!config.limits.allow_shell_commands);
        // Plan limits absent from JSON — must take the documented defaults.
        assert_eq!(config.limits.max_group_children, 10);
        assert_eq!(config.limits.max_plan_depth, 5);
    }

    #[test]
    fn test_plan_limits_parse_when_present() {
        let json = r#"{ "max_context_facts": 1, "max_response_tokens": 1,
                      "max_group_children": 3, "max_plan_depth": 2 }"#;
        let limits: Limits = serde_json::from_str(json).expect("limits must parse");
        assert_eq!(limits.max_group_children, 3);
        assert_eq!(limits.max_plan_depth, 2);
    }

    #[test]
    fn test_allow_shell_commands_parses_when_present() {
        let json = r#"{ "max_context_facts": 1, "max_response_tokens": 1,
                      "allow_shell_commands": true }"#;
        let limits: Limits = serde_json::from_str(json).expect("limits must parse");
        assert!(limits.allow_shell_commands);
    }

    #[test]
    fn test_thinking_level_rejects_unknown_value() {
        let parse_result: Result<ThinkingLevel, _> = serde_json::from_str(r#""maximum""#);
        assert!(parse_result.is_err(), "unknown thinking level must fail");
    }

    #[test]
    fn test_thinking_level_is_lowercase_in_json() {
        let parsed: ThinkingLevel =
            serde_json::from_str(r#""high""#).expect("lowercase value must parse");
        assert_eq!(parsed, ThinkingLevel::High);
    }

    #[test]
    fn test_raw_config_rejects_missing_layer() {
        // "monitor" layer removed — deserialization must fail, not default.
        let incomplete_json = r#"{
            "workspace": {
                "config_dir": "/w", "data_dir": "/w/data",
                "project_dir": "/w/project", "prompts_dir": "/w/p"
            },
            "layers": {
                "ingress":  { "model": "m", "thinking": "off", "temperature": 0.0 },
                "selector": { "model": "m", "thinking": "off", "temperature": 0.0 },
                "core":     { "model": "m", "thinking": "off", "temperature": 0.0 },
                "recorder": { "model": "m", "thinking": "off", "temperature": 0.0 }
            },
            "limits": { "max_context_facts": 1, "max_response_tokens": 1 }
        }"#;
        let parse_result: Result<RawConfig, _> = serde_json::from_str(incomplete_json);
        assert!(parse_result.is_err(), "missing layer must fail (P16)");
    }

    #[test]
    fn test_workspace_paths_default_layout() {
        let paths = WorkspacePaths::default();
        assert!(paths.config_dir.ends_with(".iskin"));
        assert_eq!(paths.data_dir, paths.config_dir.join("data"));
        assert_eq!(paths.project_dir, paths.config_dir.join("project"));
        assert_eq!(paths.prompts_dir, paths.config_dir.join("prompts"));
    }

    #[test]
    fn test_layer_settings_test_default_is_deterministic() {
        let settings = LayerSettings::test_default();
        assert_eq!(settings.model, "deepseek-chat");
        assert_eq!(settings.thinking, ThinkingLevel::Off);
        assert_eq!(settings.temperature, 0.0);
    }
}
