//! Stage 5 cleanup model: parse + validate the reviewer reports and the
//! merged master report, plus the question/request sidecars that carry the
//! fix sessions' escalations and the user's own fix requests.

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

impl Severity {
    /// Trivial and minor findings are fixed without asking the user; medium
    /// ones must be escalated through the dialogue session (see `stage-5.md`).
    #[must_use]
    pub fn is_auto_fixable(self) -> bool {
        matches!(self, Self::Trivial | Self::Minor)
    }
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

/// Make an LLM-supplied id safe to use as a file name and session id.
///
/// Keeps ASCII alphanumerics, `-` and `_`; everything else becomes `_`. An
/// empty result falls back to `unnamed`.
#[must_use]
pub fn sanitize_id(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "unnamed".to_string()
    } else {
        cleaned
    }
}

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

/// Directory holding escalated fix questions (one file per finding).
#[must_use]
pub fn questions_dir() -> PathBuf {
    stage5_dir().join("questions")
}

/// Path of one finding's question sidecar.
#[must_use]
pub fn question_path(dir: &Path, finding_id: &str) -> PathBuf {
    dir.join(format!("{finding_id}.json"))
}

/// Directory holding user-requested fixes (one file per request).
#[must_use]
pub fn requests_dir() -> PathBuf {
    stage5_dir().join("requests")
}

/// A fix session's question to the user, plus the answer once it arrives.
///
/// Written by the `need_info` tool, answered by `provide_fix_info`, consumed by
/// the Stage 5 code when it re-spawns the fix session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub finding_id: String,
    pub question: String,
    /// Present once the user has answered through the dialogue session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// Set once the answer has been handed back to a re-spawned fix session,
    /// so the same answer is never replayed twice.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resumed: bool,
}

/// A fix the user asked for during the dialogue — work the reviewers never
/// proposed. Written by the `request_fix` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixRequest {
    pub request_id: String,
    pub request: String,
    /// Set once Stage 5 has spawned an impl session for this request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spawned: bool,
}

/// Read every `*.json` in `dir`, parsed as `T`, sorted by file name.
///
/// Unreadable and malformed files are logged and skipped: a half-written
/// sidecar must not take down the stage.
fn read_json_dir<T: serde::de::DeserializeOwned>(dir: &Path) -> Vec<T> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();

    let mut out = Vec::new();
    for path in paths {
        match std::fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<T>(&raw) {
                Ok(value) => out.push(value),
                Err(e) => iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage5] malformed {}: {e}",
                    path.display()
                ),
            },
            Err(e) => iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage5] cannot read {}: {e}",
                path.display()
            ),
        }
    }
    out
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Questions still waiting for the user — no answer recorded yet.
#[must_use]
pub fn unanswered_questions(dir: &Path) -> Vec<Question> {
    read_json_dir::<Question>(dir)
        .into_iter()
        .filter(|q| q.answer.is_none())
        .collect()
}

/// Questions the user has answered but whose fix session has not been resumed.
///
/// Marks each returned question `resumed` before handing it over, so the caller
/// re-spawns the fix session exactly once.
#[must_use]
pub fn take_answered_questions(dir: &Path) -> Vec<Question> {
    let mut out = Vec::new();
    for mut question in read_json_dir::<Question>(dir) {
        if question.answer.is_none() || question.resumed {
            continue;
        }
        question.resumed = true;
        let path = question_path(dir, &question.finding_id);
        if let Err(e) = write_json(&path, &question) {
            iskin_logger::log!(iskin_logger::Level::Warning, "[stage5] {e}");
            continue;
        }
        out.push(question);
    }
    out
}

/// User fix requests with no impl session spawned yet.
///
/// Marks each returned request `spawned` before handing it over, so the caller
/// spawns exactly one session per request.
#[must_use]
pub fn take_new_requests(dir: &Path) -> Vec<FixRequest> {
    let mut out = Vec::new();
    for mut request in read_json_dir::<FixRequest>(dir) {
        if request.spawned {
            continue;
        }
        request.spawned = true;
        let path = dir.join(format!("{}.json", request.request_id));
        if let Err(e) = write_json(&path, &request) {
            iskin_logger::log!(iskin_logger::Level::Warning, "[stage5] {e}");
            continue;
        }
        out.push(request);
    }
    out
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

    #[test]
    fn only_trivial_and_minor_are_auto_fixable() {
        assert!(Severity::Trivial.is_auto_fixable());
        assert!(Severity::Minor.is_auto_fixable());
        assert!(
            !Severity::Medium.is_auto_fixable(),
            "medium must be escalated to the user"
        );
    }

    #[test]
    fn sanitize_id_keeps_safe_chars_and_never_empty() {
        assert_eq!(sanitize_id("f1"), "f1");
        assert_eq!(sanitize_id("a-b_c"), "a-b_c");
        assert_eq!(sanitize_id("../etc/passwd"), "___etc_passwd");
        assert_eq!(sanitize_id(""), "unnamed");
    }

    fn write_question(dir: &Path, id: &str, answer: Option<&str>) {
        let question = Question {
            finding_id: id.to_string(),
            question: format!("question for {id}"),
            answer: answer.map(str::to_string),
            resumed: false,
        };
        write_json(&question_path(dir, id), &question).expect("write question");
    }

    #[test]
    fn unanswered_questions_lists_only_pending_ones() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let dir = tmp.path();
        write_question(dir, "f1", None);
        write_question(dir, "f2", Some("do it"));

        let pending = unanswered_questions(dir);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].finding_id, "f1");
    }

    #[test]
    fn take_answered_questions_returns_each_answer_once() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let dir = tmp.path();
        write_question(dir, "f1", Some("keep session_token"));
        write_question(dir, "f2", None);

        let first = take_answered_questions(dir);
        assert_eq!(first.len(), 1, "only the answered question is taken");
        assert_eq!(first[0].finding_id, "f1");
        assert_eq!(first[0].answer.as_deref(), Some("keep session_token"));

        // The answer must not be replayed on the next tick.
        assert!(
            take_answered_questions(dir).is_empty(),
            "an answer must be handed over exactly once"
        );

        // ...but the audit trail survives, now marked resumed.
        let raw = std::fs::read_to_string(question_path(dir, "f1")).expect("question file");
        let stored: Question = serde_json::from_str(&raw).expect("valid question");
        assert!(stored.resumed);
        assert_eq!(stored.question, "question for f1");
    }

    #[test]
    fn take_new_requests_returns_each_request_once() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let dir = tmp.path();
        let request = FixRequest {
            request_id: "req_1".to_string(),
            request: "revert the rename".to_string(),
            spawned: false,
        };
        write_json(&dir.join("req_1.json"), &request).expect("write request");

        let first = take_new_requests(dir);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].request, "revert the rename");

        assert!(
            take_new_requests(dir).is_empty(),
            "a request must spawn exactly one session"
        );
    }

    #[test]
    fn malformed_sidecar_is_skipped_not_fatal() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let dir = tmp.path();
        std::fs::write(dir.join("broken.json"), "{not json").expect("write junk");
        write_question(dir, "f1", None);

        let pending = unanswered_questions(dir);
        assert_eq!(pending.len(), 1, "the valid question is still returned");
        assert_eq!(pending[0].finding_id, "f1");
    }

    #[test]
    fn question_omits_absent_answer_and_false_resumed() {
        let question = Question {
            finding_id: "f1".to_string(),
            question: "which one?".to_string(),
            answer: None,
            resumed: false,
        };
        let json = serde_json::to_string(&question).expect("serialize");
        assert!(!json.contains("answer"), "json: {json}");
        assert!(!json.contains("resumed"), "json: {json}");

        // The tool writes only finding_id + question; defaults must fill the rest.
        let back: Question = serde_json::from_str(r#"{"finding_id":"f1","question":"which one?"}"#)
            .expect("deserialize tool output");
        assert_eq!(back, question);
    }
}
