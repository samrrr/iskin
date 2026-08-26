//! Stage 4 plan-execution helpers: item status tracking and result files.
//!
//! Stage 2's plan directory (`stage_2/`) is the source of truth for WHAT to
//! build. Stage 4 keeps its own working copy under `stage_4/` with a `Status`
//! column, plus one result file per item. The filesystem is the shared memory
//! between the impl sessions (which write results) and the Stage 4 code
//! (which reads them).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::stages::plan;

// ── Paths ───────────────────────────────────────────────────────────

/// Stage 4 working directory (`storage/state/plan/stage_4`).
pub fn stage4_dir() -> PathBuf {
    iskin_config::storage_path()
        .join("state")
        .join("plan")
        .join("stage_4")
}

/// The status-tracked plan index.
pub fn plan_path() -> PathBuf {
    stage4_dir().join("plan.md")
}

/// Per-item result files.
pub fn results_dir() -> PathBuf {
    stage4_dir().join("results")
}

/// The result file for one item.
pub fn result_path(item_id: &str) -> PathBuf {
    results_dir().join(format!("{item_id}.json"))
}

// ── Status values ───────────────────────────────────────────────────

pub const STATUS_QUEUED: &str = "⏳ queued";
pub const STATUS_IN_PROGRESS: &str = "🔄 in progress";
pub const STATUS_DONE: &str = "✅ done";
pub const STATUS_FAILED: &str = "❌ failed";
pub const STATUS_NEED_INFO: &str = "ℹ️ need info";

/// An impl session's reported outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemStatus {
    Done,
    Failed,
    NeedInfo,
}

/// A per-item impl result, persisted as `stage_4/results/{id}.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemResult {
    pub status: ItemStatus,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub question: String,
}

// ── Plan directory init ─────────────────────────────────────────────

/// Copy the Stage 2 plan into `dst`, appending a `Status` column (all items
/// start `⏳ queued`). Item files are copied so impl sessions read a stable,
/// self-contained `stage_4/` directory.
pub fn init_plan_dir(src: &Path, dst: &Path) -> Result<(), String> {
    let parsed = plan::parse_plan(src)?;

    std::fs::create_dir_all(dst).map_err(|e| format!("cannot create {}: {e}", dst.display()))?;
    std::fs::create_dir_all(dst.join("results"))
        .map_err(|e| format!("cannot create results dir: {e}"))?;

    let mut md = format!(
        "# {}\n\n## Items\n\n| ID | Description | File | Status |\n|----|-------------|------|--------|\n",
        parsed.title
    );
    for item in &parsed.items {
        md.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            item.id, item.description, item.file, STATUS_QUEUED
        ));
    }
    std::fs::write(dst.join("plan.md"), md).map_err(|e| format!("cannot write plan.md: {e}"))?;

    for item in &parsed.items {
        let src_file = src.join(&item.file);
        let dst_file = dst.join(&item.file);
        std::fs::copy(&src_file, &dst_file)
            .map_err(|e| format!("cannot copy {}: {e}", src_file.display()))?;
    }

    Ok(())
}

// ── Status table ────────────────────────────────────────────────────

/// Parse the `plan.md` status table into `(id, status)` pairs, in plan order.
pub fn parse_status_table(content: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            continue;
        }
        let cells: Vec<&str> = trimmed.split('|').map(str::trim).collect();
        if cells.len() < 5 {
            continue;
        }
        let id = cells[1];
        if id.is_empty() || id.eq_ignore_ascii_case("id") || id.chars().all(|c| c == '-') {
            continue;
        }
        out.push((id.to_string(), cells[4].to_string()));
    }
    out
}

/// Set the status of one item in `dir/plan.md`.
pub fn set_status(dir: &Path, item_id: &str, status: &str) -> Result<(), String> {
    let path = dir.join("plan.md");
    let content = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let updated = set_status_in_content(&content, item_id, status)?;
    std::fs::write(&path, updated).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(())
}

/// Pure helper: rewrite `content`'s table row for `item_id` with `status`.
fn set_status_in_content(content: &str, item_id: &str, status: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut found = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('|') {
            let cells: Vec<&str> = trimmed.split('|').map(str::trim).collect();
            if cells.len() >= 5 && cells[1] == item_id {
                out.push_str(&format!(
                    "| {} | {} | {} | {} |\n",
                    cells[1], cells[2], cells[3], status
                ));
                found = true;
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if !found {
        return Err(format!("item `{item_id}` not found in plan table"));
    }
    Ok(out)
}

fn read_plan(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("plan.md")).ok()
}

/// The next `⏳ queued` item id, in plan order, or `None`.
pub fn next_queued(dir: &Path) -> Option<String> {
    parse_status_table(&read_plan(dir)?)
        .into_iter()
        .find(|(_, status)| status == STATUS_QUEUED)
        .map(|(id, _)| id)
}

/// Whether every item is `done` or `failed` (nothing still queued,
/// in-progress, or awaiting info).
pub fn all_resolved(dir: &Path) -> bool {
    let Some(content) = read_plan(dir) else {
        return false;
    };
    let items = parse_status_table(&content);
    !items.is_empty()
        && items
            .iter()
            .all(|(_, status)| status == STATUS_DONE || status == STATUS_FAILED)
}

// ── Result files ────────────────────────────────────────────────────

/// Validate a written result file: it must exist and parse to a known status.
pub fn validate_result(path: &Path) -> Result<(), String> {
    let content = std::fs::read_to_string(path).map_err(|e| {
        format!(
            "result file {} missing — write it first: {e}",
            path.display()
        )
    })?;
    serde_json::from_str::<ItemResult>(&content)
        .map(|_| ())
        .map_err(|e| format!("result file {} malformed: {e}", path.display()))
}

/// Read a result file; defaults to `Failed` on a missing/malformed file
/// (never silently report success on a read error).
pub fn read_result(path: &Path) -> ItemResult {
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|e| {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage4] malformed result file {}: {e} — treating as failed",
                path.display()
            );
            ItemResult {
                status: ItemStatus::Failed,
                summary: format!("unreadable result: {e}"),
                question: String::new(),
            }
        }),
        Err(_) => {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage4] result file {} missing — treating as failed",
                path.display()
            );
            ItemResult {
                status: ItemStatus::Failed,
                summary: "no result file written".to_string(),
                question: String::new(),
            }
        }
    }
}

// ── Need-info answers ──────────────────────────────────────────────

/// Per-item answer sidecars (the user's reply to a `need info` question).
/// Path is shared with the `provide_item_info` tool handler in `iskin_tools`.
pub fn answers_dir() -> PathBuf {
    stage4_dir().join("answers")
}

pub fn answer_path(item_id: &str) -> PathBuf {
    answers_dir().join(format!("{item_id}.json"))
}

/// Read the user's recorded answer for an item, if any.
pub fn read_answer(item_id: &str) -> Option<String> {
    let content = std::fs::read_to_string(answer_path(item_id)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&content).ok()?;
    value
        .get("answer")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// Read and consume (delete) the user's answer for an item, if any.
pub fn take_answer(item_id: &str) -> Option<String> {
    let path = answer_path(item_id);
    let answer = read_answer(item_id);
    let _ = std::fs::remove_file(&path);
    answer
}

/// Re-queue any `ℹ️ need info` item whose answer sidecar has arrived.
/// Returns the re-queued item IDs.
pub fn re_queue_answered(dir: &Path) -> Result<Vec<String>, String> {
    let Some(content) = read_plan(dir) else {
        return Ok(Vec::new());
    };
    let answers = dir.join("answers");
    let mut requeued = Vec::new();
    for (id, status) in parse_status_table(&content) {
        if status == STATUS_NEED_INFO && answers.join(format!("{id}.json")).exists() {
            set_status(dir, &id, STATUS_QUEUED)?;
            requeued.push(id);
        }
    }
    Ok(requeued)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_plan(dir: &Path, rows: &[(&str, &str, &str, &str)]) {
        fs::create_dir_all(dir).unwrap();
        let mut md = String::from(
            "# T\n\n## Items\n\n| ID | Description | File | Status |\n|----|-------------|------|--------|\n",
        );
        for (id, desc, file, status) in rows {
            md.push_str(&format!("| {id} | {desc} | {file} | {status} |\n"));
        }
        fs::write(dir.join("plan.md"), md).unwrap();
    }

    fn temp() -> tempfile::TempDir {
        tempfile::TempDir::with_prefix("stage4_exec_test").unwrap()
    }

    #[test]
    fn parse_status_table_reads_ids_and_statuses() {
        let content = "# T\n\n## Items\n\n| ID | Description | File | Status |\n|----|-------------|------|--------|\n| a3k | x | a3k.md | ✅ done |\n| bf7 | y | bf7.md | ⏳ queued |\n";
        let rows = parse_status_table(content);
        assert_eq!(
            rows,
            vec![
                ("a3k".to_string(), "✅ done".to_string()),
                ("bf7".to_string(), "⏳ queued".to_string()),
            ]
        );
    }

    #[test]
    fn set_status_updates_only_target_row() {
        let dir = temp();
        write_plan(
            dir.path(),
            &[
                ("a3k", "x", "a3k.md", STATUS_QUEUED),
                ("bf7", "y", "bf7.md", STATUS_QUEUED),
            ],
        );
        set_status(dir.path(), "a3k", STATUS_DONE).unwrap();
        let content = fs::read_to_string(dir.path().join("plan.md")).unwrap();
        let rows = parse_status_table(&content);
        assert_eq!(rows[0].1, STATUS_DONE);
        assert_eq!(rows[1].1, STATUS_QUEUED);
    }

    #[test]
    fn set_status_missing_item_errors() {
        let dir = temp();
        write_plan(dir.path(), &[("a3k", "x", "a3k.md", STATUS_QUEUED)]);
        assert!(set_status(dir.path(), "zzz", STATUS_DONE).is_err());
    }

    #[test]
    fn next_queued_returns_first_queued_in_order() {
        let dir = temp();
        write_plan(
            dir.path(),
            &[
                ("a3k", "x", "a3k.md", STATUS_DONE),
                ("bf7", "y", "bf7.md", STATUS_QUEUED),
                ("xq2", "z", "xq2.md", STATUS_QUEUED),
            ],
        );
        assert_eq!(next_queued(dir.path()), Some("bf7".to_string()));
    }

    #[test]
    fn all_resolved_true_only_when_all_done_or_failed() {
        let dir = temp();
        write_plan(
            dir.path(),
            &[
                ("a3k", "x", "a3k.md", STATUS_DONE),
                ("bf7", "y", "bf7.md", STATUS_FAILED),
            ],
        );
        assert!(all_resolved(dir.path()));

        write_plan(
            dir.path(),
            &[
                ("a3k", "x", "a3k.md", STATUS_DONE),
                ("bf7", "y", "bf7.md", STATUS_QUEUED),
            ],
        );
        assert!(!all_resolved(dir.path()));
    }

    #[test]
    fn validate_result_accepts_good_and_rejects_bad() {
        let dir = temp();
        let path = dir.path().join("a3k.json");

        assert!(validate_result(&path).is_err()); // missing

        fs::write(&path, r#"{"status":"done","summary":"x"}"#).unwrap();
        assert!(validate_result(&path).is_ok());

        fs::write(&path, r#"{"status":"maybe","summary":"x"}"#).unwrap();
        assert!(validate_result(&path).is_err()); // unknown status

        fs::write(&path, "not json").unwrap();
        assert!(validate_result(&path).is_err()); // malformed
    }

    #[test]
    fn read_result_defaults_failed() {
        let dir = temp();
        let path = dir.path().join("ghost.json");
        assert_eq!(read_result(&path).status, ItemStatus::Failed);
    }

    #[test]
    fn init_plan_dir_copies_items_and_adds_status() {
        let src = temp();
        let dst = temp();
        // Stage-2-style plan: 3-column table + item files.
        fs::create_dir_all(src.path()).unwrap();
        fs::write(
            src.path().join("plan.md"),
            "# T\n\n## Items\n\n| ID | Description | File |\n|----|-------------|------|\n| a3k | x | a3k.md |\n| bf7 | y | bf7.md |\n",
        )
        .unwrap();
        fs::write(src.path().join("a3k.md"), "# item a3k\n").unwrap();
        fs::write(src.path().join("bf7.md"), "# item bf7\n").unwrap();

        init_plan_dir(src.path(), dst.path()).unwrap();

        let content = fs::read_to_string(dst.path().join("plan.md")).unwrap();
        assert!(content.contains("| Status |"));
        let rows = parse_status_table(&content);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|(_, s)| s == STATUS_QUEUED));
        assert!(dst.path().join("a3k.md").exists());
        assert!(dst.path().join("bf7.md").exists());
    }

    #[test]
    fn re_queue_answered_requeues_need_info_items_with_answers() {
        let dir = temp();
        write_plan(
            dir.path(),
            &[
                ("a3k", "x", "a3k.md", STATUS_DONE),
                ("bf7", "y", "bf7.md", STATUS_NEED_INFO),
                ("xq2", "z", "xq2.md", STATUS_NEED_INFO),
            ],
        );
        let ans_dir = dir.path().join("answers");
        fs::create_dir_all(&ans_dir).unwrap();
        fs::write(
            ans_dir.join("bf7.json"),
            r#"{"item_id":"bf7","answer":"use PostgreSQL"}"#,
        )
        .unwrap();

        let requeued = re_queue_answered(dir.path()).unwrap();
        assert_eq!(requeued, vec!["bf7".to_string()]);

        let content = fs::read_to_string(dir.path().join("plan.md")).unwrap();
        let rows = parse_status_table(&content);
        let bf7 = rows.iter().find(|(id, _)| id == "bf7").unwrap();
        assert_eq!(bf7.1, STATUS_QUEUED);
        let xq2 = rows.iter().find(|(id, _)| id == "xq2").unwrap();
        assert_eq!(xq2.1, STATUS_NEED_INFO); // no answer → untouched
    }
}
