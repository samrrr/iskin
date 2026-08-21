//! Configuration vocabulary (D5).
//!
//! Structures deserialized from config files:
//! - [`LayerSettings`] -- per-stream LLM settings, passed through constructors.
//! - [`Limits`] -- system-wide limits, injected as `Arc<Limits>`.
//!
//! M4.1: `WorkspacePaths` replaced by `FoldersConfig` (2 fields: storage_path,
//! workspace_path) loaded from `bin/folders-config.json`.

use serde::{Deserialize, Serialize};

/// Directory layout configuration.
///
/// Loaded from `folders-config.json`. Both paths are resolved relative
/// to the directory containing the config file. Overridable via
/// `--folders-config <path>` CLI flag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FoldersConfig {
    /// Agent-owned state: sessions, plans, config, logs.
    pub storage_path: String,
    /// Session sandbox: where tools operate, cwd at startup.
    pub workspace_path: String,
}

/// Default batch size for FactFeed -- max facts injected per system message.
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
/// Varies between streams -- always injected, never global (D5).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct LayerSettings {
    pub model: String,
    pub thinking: ThinkingLevel,
    pub temperature: f64,
}

impl LayerSettings {
    /// Deterministic settings for unit tests: cheapest model, no thinking,
    /// temperature 0. Not a `Default` impl on purpose -- production code must
    /// take settings from the config file, not from a silent default (P17).
    #[must_use]
    pub fn test_default() -> Self {
        Self {
            model: "deepseek-chat".to_string(),
            thinking: ThinkingLevel::Off,
            temperature: 0.0,
        }
    }
}

/// System-wide limits, as loaded from the config
/// file. Injected as `Arc<Limits>` (D5).
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct Limits {
    pub max_context_facts: usize,
    pub max_response_tokens: usize,
    /// Allow the RunCommand action. Defaults to `false` (shell commands
    /// disabled). Set to `true` only in trusted environments -- RunCommand
    /// executes arbitrary shell commands with no sandboxing, unlike
    /// WriteFile which is confined to the workspace root.
    #[serde(default)]
    pub allow_shell_commands: bool,
    /// FactFeed: max facts injected per system message (fact-feed.md).
    #[serde(default = "default_fact_feed_batch_size")]
    pub fact_feed_batch_size: usize,
    /// FactFeed: tail bytes for the query-LLM window (fact-feed.md).
    #[serde(default = "default_fact_feed_tail_bytes")]
    pub fact_feed_tail_bytes: usize,
    /// Maximum context window in tokens for transcript rendering.
    #[serde(default = "default_max_context_tokens")]
    pub max_context_tokens: usize,
    /// Recent-token budget kept after compaction -- messages from the tail
    /// that stay unchanged. Measured in tokens, not message count
    /// (session-structure.md §3.2).
    #[serde(default = "default_keep_recent_tokens")]
    pub keep_recent_tokens: usize,
}

impl Limits {
    /// Deterministic limits for unit tests. See
    /// [`LayerSettings::test_default`] for why this is not a `Default` impl.
    #[must_use]
    pub fn test_default() -> Self {
        Self {
            max_context_facts: 50,
            max_response_tokens: 4096,
            allow_shell_commands: false,
            fact_feed_batch_size: DEFAULT_FACT_FEED_BATCH_SIZE,
            fact_feed_tail_bytes: DEFAULT_FACT_FEED_TAIL_BYTES,
            max_context_tokens: DEFAULT_MAX_CONTEXT_TOKENS,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
        }
    }
}

/// System-wide limits, as loaded from the config
/// file. Injected as `Arc<Limits>` (D5).
///
#[cfg(test)]
mod tests {
    use super::*;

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
    fn test_layer_settings_test_default_is_deterministic() {
        let settings = LayerSettings::test_default();
        assert_eq!(settings.model, "deepseek-chat");
        assert_eq!(settings.thinking, ThinkingLevel::Off);
        assert_eq!(settings.temperature, 0.0);
    }
}
