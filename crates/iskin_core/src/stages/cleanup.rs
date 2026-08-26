//! Stage 5 cleanup model: parse + validate the reviewer reports and the
//! merged master report.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Severity of a finding: trivial/minor (auto-fix) → medium (needs judgment).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Trivial,
    Minor,
    Medium,
}

/// One cleanliness finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub id: String,
    pub file: String,
    #[serde(default)]
    pub line: Option<u32>,
    pub severity: Severity,
    #[serde(rename = "type")]
    pub kind: String,
    pub description: String,
    pub suggested_fix: String,
}

/// A review report: a list of findings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewReport {
    pub findings: Vec<Finding>,
}

/// Number of parallel reviewer sessions.
pub const REVIEWER_COUNT: usize = 5;

/// The Stage 5 output directory (`reports/` + `master_report.json`).
pub fn stage5_dir() -> PathBuf {
    iskin_config::storage_path()
        .join("state")
        .join("plan")
        .join("stage_5")
}

/// Directory holding the individual reviewer reports.
pub fn reports_dir() -> PathBuf {
    stage5_dir().join("reports")
}

/// Path of one reviewer's report.
#[must_use]
pub fn review_report_path(i: usize) -> PathBuf {
    reports_dir().join(format!("review_{i}.json"))
}

/// Path of the merged master report.
#[must_use]
pub fn master_report_path() -> PathBuf {
    stage5_dir().join("master_report.json")
}

/// Validate a reviewer report: it must exist and parse to a [`ReviewReport`].
/// An empty `findings` list is valid (a reviewer may find nothing).
pub fn validate_report(path: &Path) -> Result<(), String> {
    let raw = std::fs::read_to_string(path).map_err(|_| {
        format!(
            "{} not found — write your findings before signalling completion",
            path.display()
        )
    })?;
    serde_json::from_str::<ReviewReport>(&raw)
        .map(|_| ())
        .map_err(|e| format!("{} is malformed: {e}", path.display()))
}

/// Read the master report into its findings; defaults to an empty list with a
/// logged warning when absent or malformed.
pub fn parse_master(path: &Path) -> Vec<Finding> {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<ReviewReport>(&raw)
            .map(|r| r.findings)
            .unwrap_or_else(|e| {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage5] malformed master report {}: {e}",
                    path.display()
                );
                Vec::new()
            }),
        Err(e) => {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage5] master report {} missing: {e}",
                path.display()
            );
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_report_accepts_valid_and_rejects_malformed() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let path = tmp.path().join("review_0.json");

        // Missing file.
        assert!(validate_report(&path).is_err());

        // Empty findings is valid.
        std::fs::write(&path, r#"{"findings":[]}"#).expect("write report");
        assert!(validate_report(&path).is_ok());

        // Malformed JSON.
        std::fs::write(&path, "{not json").expect("write report");
        assert!(validate_report(&path).is_err());
    }

    #[test]
    fn finding_serde_roundtrip_uses_type_key() {
        let f = Finding {
            id: "f1".to_string(),
            file: "src/lib.rs".to_string(),
            line: Some(42),
            severity: Severity::Minor,
            kind: "dead_code".to_string(),
            description: "unused fn".to_string(),
            suggested_fix: "remove it".to_string(),
        };
        let json = serde_json::to_string(&f).expect("serialize");
        assert!(json.contains("\"type\":\"dead_code\""), "json: {json}");
        let back: Finding = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, f);
    }

    #[test]
    fn severity_is_lowercase() {
        assert_eq!(
            serde_json::to_string(&Severity::Trivial).expect("serde"),
            "\"trivial\""
        );
        assert_eq!(
            serde_json::to_string(&Severity::Medium).expect("serde"),
            "\"medium\""
        );
    }

    #[test]
    fn parse_master_defaults_empty_when_missing() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let findings = parse_master(&tmp.path().join("nope.json"));
        assert!(findings.is_empty());
    }
}
