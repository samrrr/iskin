//! Configuration vocabulary (D5).
//!
//! Structures deserialized from config files:
//! - [`LayerSettings`] -- per-stream LLM settings, passed through constructors.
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

#[cfg(test)]
mod tests {
    use super::*;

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
