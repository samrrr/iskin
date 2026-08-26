//! Stage 2 plan model: parse + validate the `plan/` directory, the review
//! sidecar, and the deterministic mandatory-step append.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The review verdict for one review round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// Plan is clean.
    Ok,
    /// Plan survives, issues attached.
    Fixable,
    /// Plan eliminated.
    Destroy,
}

/// A review result, persisted as `plan.review.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewResult {
    pub verdict: Verdict,
    #[serde(default)]
    pub issues: Vec<String>,
}

/// One row of the `## Items` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanItem {
    pub id: String,
    pub description: String,
    pub file: String,
}

/// A parsed plan (title + items).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub title: String,
    pub items: Vec<PlanItem>,
}

/// IDs reserved for the system's mandatory testing/review/fix steps. The
/// architect must not use them; the system appends them deterministically.
pub const RESERVED_IDS: [&str; 3] = ["tst", "rev", "fix"];

/// The three mandatory steps appended after expansion.
pub const MANDATORY_STEPS: [(&str, &str, &str); 3] = [
    ("tst", "Verify the changes work correctly", "Testing"),
    ("rev", "Code review of all changed files", "Review"),
    ("fix", "Address issues found during review", "Fix"),
];

/// The Stage 2 output directory (`plan.md` + item files + review sidecar).
pub fn stage2_dir() -> PathBuf {
    iskin_config::storage_path()
        .join("state")
        .join("plan")
        .join("stage_2")
}

/// The Stage 3 verified-plan directory (`plan.md` + item files) — the input
/// Stage 4 consumes.
pub fn stage3_dir() -> PathBuf {
    iskin_config::storage_path()
        .join("state")
        .join("plan")
        .join("stage_3")
}

/// The review sidecar path within the plan directory.
pub fn review_path(dir: &Path) -> PathBuf {
    dir.join("plan.review.json")
}

// ── Parse ────────────────────────────────────────────────────────────

/// Parse `plan.md`'s `## Items` table into a [`Plan`].
pub fn parse_plan(dir: &Path) -> Result<Plan, String> {
    let plan_md = dir.join("plan.md");
    let content = std::fs::read_to_string(&plan_md)
        .map_err(|e| format!("cannot read {}: {e}", plan_md.display()))?;

    let mut title = String::new();
    let mut items = Vec::new();
    let mut in_items = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("## ") {
            in_items = rest.trim().eq_ignore_ascii_case("items");
        } else if let Some(rest) = trimmed.strip_prefix("# ") {
            title = rest.trim().to_string();
        } else if in_items && trimmed.starts_with('|') {
            if let Some(item) = parse_table_row(trimmed) {
                items.push(item);
            }
        }
    }

    if title.is_empty() {
        return Err("plan.md has no `# Title` heading".to_string());
    }
    if items.is_empty() {
        return Err("plan.md has no items in the `## Items` table".to_string());
    }
    Ok(Plan { title, items })
}

/// Parse a single markdown table row `| ID | Description | File |`.
fn parse_table_row(line: &str) -> Option<PlanItem> {
    let cells: Vec<&str> = line.split('|').map(str::trim).collect();
    if cells.len() < 4 {
        return None;
    }
    let id = cells[1];
    let description = cells[2];
    let file = cells[3];
    // Skip the header (`ID`) and separator (`----`) rows.
    if id.is_empty() || id.eq_ignore_ascii_case("id") || id.chars().all(|c| c == '-') {
        return None;
    }
    if file.is_empty() {
        return None;
    }
    Some(PlanItem {
        id: id.to_string(),
        description: description.to_string(),
        file: file.to_string(),
    })
}

// ── Validation ──────────────────────────────────────────────────────

/// Validate the plan directory structurally: exactly-3-char unique IDs,
/// table↔file consistency, and (when `reject_reserved`) no reserved IDs.
///
/// Returns `Err` with a multi-line message naming every problem so the LLM
/// can fix them in one retry.
pub fn validate_plan(dir: &Path, reject_reserved: bool) -> Result<(), String> {
    let plan = parse_plan(dir)?;
    let mut errors = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();

    for item in &plan.items {
        if item.id.chars().count() != 3 {
            errors.push(format!("ID `{}` is not exactly 3 characters", item.id));
        }
        if reject_reserved && RESERVED_IDS.contains(&item.id.as_str()) {
            errors.push(format!(
                "ID `{}` is reserved — the system adds tst/rev/fix automatically",
                item.id
            ));
        }
        if !seen.insert(item.id.as_str()) {
            errors.push(format!("duplicate ID `{}`", item.id));
        }
        if !dir.join(&item.file).exists() {
            errors.push(format!(
                "item `{}` references missing file `{}`",
                item.id, item.file
            ));
        }
    }

    // Every `.md` file (except plan.md) must appear as a row in the table.
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy().into_owned();
            if name == "plan.md" || !name.ends_with(".md") {
                continue;
            }
            if !plan.items.iter().any(|i| i.file == name) {
                errors.push(format!(
                    "file `{name}` is not listed in the `## Items` table"
                ));
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

/// Validate the review sidecar: must exist and carry a parseable verdict.
pub fn validate_review(dir: &Path) -> Result<(), String> {
    let path = review_path(dir);
    let raw = std::fs::read_to_string(&path).map_err(|_| {
        format!(
            "{} not found — write it before signalling completion",
            path.display()
        )
    })?;
    serde_json::from_str::<ReviewResult>(&raw)
        .map(|_| ())
        .map_err(|e| format!("{} is malformed: {e}", path.display()))
}

// ── Review sidecar ──────────────────────────────────────────────────

/// Read the review result; defaults to `Fixable` with a logged warning when
/// absent or malformed (never silently destroy a plan on a read error).
pub fn read_review(dir: &Path) -> ReviewResult {
    let path = review_path(dir);
    match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|e| {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage2] malformed review file {}: {e} — treating as fixable",
                path.display()
            );
            ReviewResult {
                verdict: Verdict::Fixable,
                issues: vec![],
            }
        }),
        Err(_) => {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage2] review file {} missing — treating as fixable",
                path.display()
            );
            ReviewResult {
                verdict: Verdict::Fixable,
                issues: vec![],
            }
        }
    }
}

// ── Mandatory steps ─────────────────────────────────────────────────

/// Append the three mandatory steps (`tst`/`rev`/`fix`) to `plan.md` and
/// create their item files with a title + one-line description. Concretize
/// overwrites the specifics later.
pub fn append_mandatory_steps(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;

    // Append rows to the plan.md table.
    let plan_md = dir.join("plan.md");
    let content = std::fs::read_to_string(&plan_md)?;
    let mut out = content;
    if !out.ends_with('\n') {
        out.push('\n');
    }
    for (id, description, _title) in MANDATORY_STEPS {
        out.push_str(&format!("| {id} | {description} | {id}.md |\n"));
    }
    std::fs::write(&plan_md, out)?;

    // Create the three item files with a title + one-line description.
    for (id, description, title) in MANDATORY_STEPS {
        std::fs::write(
            dir.join(format!("{id}.md")),
            format!("# {title}\n\n{description}\n"),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_plan(dir: &Path, title: &str, items: &[(&str, &str, &str)]) {
        fs::create_dir_all(dir).unwrap();
        let mut md = format!(
            "# {title}\n\n## Items\n\n| ID | Description | File |\n|----|-------------|------|\n"
        );
        for (id, desc, file) in items {
            md.push_str(&format!("| {id} | {desc} | {file} |\n"));
            fs::write(dir.join(file), format!("# {desc}\n")).unwrap();
        }
        fs::write(dir.join("plan.md"), md).unwrap();
    }

    fn temp() -> tempfile::TempDir {
        tempfile::TempDir::with_prefix("stage2_plan_test").unwrap()
    }

    #[test]
    fn parse_plan_parses_valid_table() {
        let dir = temp();
        write_plan(
            dir.path(),
            "Token refresh",
            &[
                ("a3k", "Update token validation", "a3k.md"),
                ("bf7", "Add refresh logic", "bf7.md"),
            ],
        );
        let plan = parse_plan(dir.path()).unwrap();
        assert_eq!(plan.title, "Token refresh");
        assert_eq!(plan.items.len(), 2);
        assert_eq!(plan.items[0].id, "a3k");
        assert_eq!(plan.items[0].file, "a3k.md");
    }

    #[test]
    fn parse_plan_requires_title() {
        let dir = temp();
        fs::create_dir_all(dir.path()).unwrap();
        fs::write(
            dir.path().join("plan.md"),
            "## Items\n\n| ID | Description | File |\n|---|---|---|\n| a3k | x | a3k.md |\n",
        )
        .unwrap();
        assert!(parse_plan(dir.path()).is_err());
    }

    #[test]
    fn validate_plan_accepts_valid() {
        let dir = temp();
        write_plan(dir.path(), "T", &[("a3k", "d", "a3k.md")]);
        assert!(validate_plan(dir.path(), false).is_ok());
    }

    #[test]
    fn validate_plan_rejects_non_3_char_id() {
        let dir = temp();
        write_plan(dir.path(), "T", &[("a3", "d", "a3.md")]);
        let err = validate_plan(dir.path(), false).unwrap_err();
        assert!(err.contains("a3"), "err: {err}");
    }

    #[test]
    fn validate_plan_rejects_reserved_id_when_requested() {
        let dir = temp();
        write_plan(dir.path(), "T", &[("tst", "testing", "tst.md")]);
        assert!(validate_plan(dir.path(), true).is_err());
        assert!(validate_plan(dir.path(), false).is_ok());
    }

    #[test]
    fn validate_plan_rejects_missing_file() {
        let dir = temp();
        write_plan(dir.path(), "T", &[("a3k", "d", "a3k.md")]);
        fs::remove_file(dir.path().join("a3k.md")).unwrap();
        let err = validate_plan(dir.path(), false).unwrap_err();
        assert!(err.contains("missing file"), "err: {err}");
    }

    #[test]
    fn validate_plan_rejects_unlisted_file() {
        let dir = temp();
        write_plan(dir.path(), "T", &[("a3k", "d", "a3k.md")]);
        fs::write(dir.path().join("zzz.md"), "# orphan\n").unwrap();
        let err = validate_plan(dir.path(), false).unwrap_err();
        assert!(err.contains("zzz.md"), "err: {err}");
    }

    #[test]
    fn append_mandatory_steps_adds_three() {
        let dir = temp();
        write_plan(dir.path(), "T", &[("a3k", "d", "a3k.md")]);
        append_mandatory_steps(dir.path()).unwrap();
        let plan = parse_plan(dir.path()).unwrap();
        assert_eq!(plan.items.len(), 4);
        assert!(plan.items.iter().any(|i| i.id == "tst"));
        assert!(plan.items.iter().any(|i| i.id == "rev"));
        assert!(plan.items.iter().any(|i| i.id == "fix"));
        assert!(dir.path().join("tst.md").exists());
        assert!(dir.path().join("rev.md").exists());
        assert!(dir.path().join("fix.md").exists());
    }

    #[test]
    fn read_review_defaults_fixable() {
        let dir = temp();
        let r = read_review(dir.path());
        assert_eq!(r.verdict, Verdict::Fixable);
    }

    #[test]
    fn verdict_serde_roundtrip() {
        for (v, s) in [
            (Verdict::Ok, "ok"),
            (Verdict::Fixable, "fixable"),
            (Verdict::Destroy, "destroy"),
        ] {
            let json = serde_json::to_string(&v).unwrap();
            assert_eq!(json, format!("\"{s}\""));
            let back: Verdict = serde_json::from_str(&json).unwrap();
            assert_eq!(back, v);
        }
    }
}
