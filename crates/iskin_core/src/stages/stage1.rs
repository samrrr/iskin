//! Stage 1 — Strategy Generation.
//!
//! 5-step pipeline:
//!   1. 3 parallel strategy streams (Minimal / Balanced / Deep)
//!   2. Dedup merge — remove near-duplicates
//!   3. N parallel reviews with 3-round fix loop
//!   4. Ranking merge — sort by quality
//!   5. User-LLM dialogue — select, modify, or reject
//!
//! Non-blocking tick() drives the internal state machine. Each phase
//! spawns tokio tasks that write their results to disk; tick() polls for
//! completion markers (the filesystem is the working memory between phases).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use iskin_config;
use iskin_logger::ExpectLog;
use iskin_session::{
    persist_session_to_disk, MessageVariant, Session, SessionId, SessionKind, SessionRegistry,
};
use iskin_types::config::ThinkingLevel;
use iskin_types::stream::{InboundUserMessage, OutboundAgentMessage, SessionState, StreamEvent};
use iskin_types::traits::{LlmCaller, LlmMessage, LlmRequest};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, Mutex as TokioMutex, RwLock};

use crate::stage_machine::{Stage, StageResult};

/// Strategy stream names in index order (matches `stream_done` / `stream_dirs`).
const STREAM_NAMES: [&str; 3] = ["minimal_fix", "balanced", "deep_fix"];

#[derive(Debug, Clone)]
struct Strategy {
    title: String,
    plan: Vec<String>,
    pros: Vec<String>,
    cons: Vec<String>,
}

impl Strategy {
    fn to_markdown(&self) -> String {
        let plan = self
            .plan
            .iter()
            .enumerate()
            .map(|(i, s)| format!("### {}. {}", i + 1, s))
            .collect::<Vec<_>>()
            .join("\n");
        let pros = self
            .pros
            .iter()
            .map(|s| format!("- {}", s))
            .collect::<Vec<_>>()
            .join("\n");
        let cons = self
            .cons
            .iter()
            .map(|s| format!("- {}", s))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "# {}\n\n## Plan\n\n{}\n\n## Pros\n\n{}\n\n## Cons\n\n{}\n",
            self.title, plan, pros, cons
        )
    }
}

/// Parse a strategy document from markdown. Returns a specific error
/// describing what is wrong if invalid.
///
/// Expected structure:
///   # Title            (h1)
///   ## Plan            (h2)
///   ### 1. Step        (h3 — plan items, numbered 1..N sequentially)
///   ## Pros            (h2)
///   - advantage        (bullet list)
///   ## Cons            (h2)
///   - risk             (bullet list)
///
/// Headings follow ATX markdown rules (1-6 `#` then a space/tab or EOL),
/// and `#`/`##`/`###` lines inside fenced code blocks (``` or ~~~) are
/// ignored.
fn parse_strategy(raw: &str) -> Result<Strategy, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("document is empty".to_string());
    }

    let mut title: Option<String> = None;
    let mut section: Option<Section> = None;
    let mut plan: Vec<String> = Vec::new();
    let mut pros: Vec<String> = Vec::new();
    let mut cons: Vec<String> = Vec::new();
    let mut in_fence = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();

        // Toggle fenced code blocks (``` or ~~~) and skip their contents.
        if line.starts_with("```") || line.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }

        if let Some(level) = heading_level(line) {
            let content = line[level as usize..].trim();
            match level {
                1 => {
                    if title.is_none() {
                        title = Some(content.to_string());
                    }
                }
                2 => {
                    section = match content.to_lowercase().as_str() {
                        "plan" => Some(Section::Plan),
                        "pros" => Some(Section::Pros),
                        "cons" => Some(Section::Cons),
                        _ => None,
                    };
                }
                3 => {
                    if let Some(Section::Plan) = section {
                        // Plan items must be numbered "N. " and sequential.
                        let expected = plan.len() + 1;
                        let step = parse_numbered_plan_item(content, expected)
                            .map_err(|e| format!("plan item #{expected}: {e}"))?;
                        plan.push(step.to_string());
                    }
                }
                _ => {}
            }
            continue;
        }

        // Bullet item (only inside Pros/Cons).
        if let Some(rest) = line.strip_prefix("- ") {
            match section {
                Some(Section::Pros) => pros.push(rest.to_string()),
                Some(Section::Cons) => cons.push(rest.to_string()),
                _ => {}
            }
        }
    }

    let title_value = title.ok_or("missing `# Title` heading".to_string())?;
    if plan.is_empty() {
        return Err("missing `## Plan` section or no `### N. ` items".to_string());
    }
    if pros.is_empty() {
        return Err("`## Pros` section is missing or empty".to_string());
    }
    if cons.is_empty() {
        return Err("`## Cons` section is missing or empty".to_string());
    }

    Ok(Strategy {
        title: title_value,
        plan,
        pros,
        cons,
    })
}

/// Which strategy section the parser is currently inside.
#[derive(Clone, Copy)]
enum Section {
    Plan,
    Pros,
    Cons,
}

/// ATX heading level (1-6 `#` followed by a space/tab or end of line),
/// or `None` if `line` is not a heading.
fn heading_level(line: &str) -> Option<u8> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &line[hashes..];
    if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
        Some(hashes as u8)
    } else {
        None
    }
}

/// Parse a plan-item heading like "3. Do the thing", requiring the number
/// to equal `expected` (1-based). Returns the step text, or a specific error
/// describing the mismatch.
fn parse_numbered_plan_item(content: &str, expected: usize) -> Result<&str, String> {
    let digits = content.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return Err(format!(
            "missing `{expected}. ` numbering prefix (got `{content}`)"
        ));
    }
    if !content[digits..].starts_with(". ") {
        return Err(format!(
            "missing `. ` separator after the number (got `{content}`)"
        ));
    }
    let number: usize = content[..digits]
        .parse()
        .map_err(|_| format!("invalid number `{}`", &content[..digits]))?;
    if number != expected {
        return Err(format!("wrong number: expected {expected}, got {number}"));
    }
    Ok(&content[digits + 2..])
}

/// Parse multiple strategies separated by `---`.
fn parse_strategies(text: &str) -> Vec<Strategy> {
    text.split("\n---\n")
        .filter_map(|chunk| match parse_strategy(chunk.trim()) {
            Ok(strategy) => Some(strategy),
            Err(error) => {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage1] skipped malformed strategy: {error}"
                );
                None
            }
        })
        .collect()
}

/// Validate the plan files a generation session wrote into `dir`.
/// Returns `Ok(())` if at least one valid plan file exists, otherwise a
/// specific error describing what is wrong.
fn validate_generated_strategies(dir: &Path) -> Result<(), String> {
    let mut found_any = false;
    let mut errors = Vec::new();
    for index in 1..=3 {
        let path = dir.join(format!("plan_{index}.md"));
        if !path.exists() {
            continue;
        }
        found_any = true;
        let content = std::fs::read_to_string(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        if let Err(error) = parse_strategy(&content) {
            errors.push(format!("{}: {error}", path.display()));
        }
    }
    if !found_any {
        return Err(
            "no plan files written — write at least one `plan_N.md` before signalling completion"
                .to_string(),
        );
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

/// Call the LLM to deduplicate `strategies` and return the deduped list.
///
/// Falls back to the originals if the LLM errors or returns no parseable
/// strategies — dedup is best-effort and must not lose work.
async fn dedup_via_llm(
    llm: &(dyn LlmCaller + Send + Sync),
    model: &str,
    strategies: &[Strategy],
) -> Vec<Strategy> {
    let strategies_text: String = strategies
        .iter()
        .enumerate()
        .map(|(i, s)| format!("### Strategy {}\n\n{}", i + 1, s.to_markdown()))
        .collect::<Vec<_>>()
        .join("\n---\n");

    let prompt = iskin_prompts::STAGE_1_DEDUP.replace("{STRATEGIES}", &strategies_text);

    let request = LlmRequest {
        messages: vec![
            LlmMessage::system(&prompt),
            LlmMessage::user("Remove duplicates. Return only unique strategies."),
        ],
        model: model.to_string(),
        temperature: Some(0.2),
        max_tokens: 65536,
        thinking: Some(ThinkingLevel::Off),
        top_p: None,
        frequency_penalty: None,
        presence_penalty: None,
        stop_tokens: vec![],
        tools: None,
    };

    match llm.call(request).await {
        Ok(response) => {
            let deduped = parse_strategies(&response.text);
            if deduped.is_empty() {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage1] dedup returned empty — keeping all originals"
                );
                strategies.to_vec()
            } else {
                iskin_logger::log!(
                    iskin_logger::Level::Info,
                    "[stage1] dedup: {} → {} strategies",
                    strategies.len(),
                    deduped.len()
                );
                deduped
            }
        }
        Err(error) => {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage1] dedup LLM error: {error} — keeping all"
            );
            strategies.to_vec()
        }
    }
}

// ── Review result ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReviewResult {
    verdict: String, // "ok" | "fixable" | "destroy"
    #[serde(default)]
    issues: Vec<String>,
}

// ── Ranked entry ───────────────────────────────────────────────────────

/// Score on one rubric axis (0..=10) plus the rationale that justifies it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Axis {
    score: i32,
    rationale: String,
}

/// Per-strategy scoring on the four rubric axes (LLM output, no rank).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StrategyScore {
    goal_alignment: Axis,
    correctness: Axis,
    complexity: Axis,
    danger: Axis,
}

/// Weights for the aggregate ranking formula (integers — no float drift).
const W_GOAL: i32 = 2;
const W_CORRECT: i32 = 2;
const W_COMPLEX: i32 = 1;
const W_DANGER: i32 = 2;

/// A ranked strategy as persisted to `ranked.json`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct RankedEntry {
    rank: u32,
    title: String,
    overall: i32,
    goal_alignment: Axis,
    correctness: Axis,
    complexity: Axis,
    danger: Axis,
    #[serde(default)]
    flag: Option<String>,
}

// ── Stage 1 phases ─────────────────────────────────────────────────────

enum Stage1Phase {
    /// 3 parallel strategy generation sessions running.
    Generating,
    /// Dedup merge running.
    Deduping,
    /// N parallel review+fix sessions running.
    Reviewing,
    /// Ranking merge running.
    Ranking,
    /// User-LLM dialogue for plan selection (Stage 0 pattern).
    Dialoguing,
}

// ── Disk persistence ──────────────────────────────────────────────────────
//
// Stage 1 uses the filesystem as its working memory between phases. Each
// phase writes its output into a numbered directory and drops a `.done`
// marker file last. tick() polls for the marker instead of holding
// `Arc<Mutex<Option<…>>>` slots for the data.

const DONE_MARKER: &str = ".done";

fn stage1_dir() -> PathBuf {
    iskin_config::storage_path()
        .join("state")
        .join("plan")
        .join("stage_1")
}

fn deduped_dir() -> PathBuf {
    stage1_dir().join("1_deduped")
}

fn reviewed_dir() -> PathBuf {
    stage1_dir().join("2_reviewed")
}

fn ranked_dir() -> PathBuf {
    stage1_dir().join("3_ranked")
}

/// Write strategies as `plan_1.md` … `plan_N.md` into `dir`.
fn write_strategies_to_dir(dir: &Path, strategies: &[Strategy]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for (index, strategy) in strategies.iter().enumerate() {
        std::fs::write(
            dir.join(format!("plan_{}.md", index + 1)),
            strategy.to_markdown(),
        )?;
    }
    Ok(())
}

/// Write the completion marker into `dir`.
fn write_done_marker(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(DONE_MARKER), "")?;
    Ok(())
}

/// Whether `dir` carries a completion marker.
fn done_marker_exists(dir: &Path) -> bool {
    dir.join(DONE_MARKER).exists()
}

/// Write the ranking result as `ranked.json` into `dir`.
fn write_ranked_json(dir: &Path, json: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("ranked.json"), json)?;
    Ok(())
}

/// Read the ranking result; empty array when absent.
fn read_ranked_json(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("ranked.json")).unwrap_or_else(|_| "[]".to_string())
}

/// Compute the aggregate ranking score from the four axis scores.
fn overall_score(s: &StrategyScore) -> i32 {
    W_GOAL * s.goal_alignment.score + W_CORRECT * s.correctness.score
        - W_COMPLEX * s.complexity.score
        - W_DANGER * s.danger.score
}

/// Clamp axis scores to 0..=10 (the LLM may emit out-of-range values).
fn sanitize_score(mut s: StrategyScore) -> StrategyScore {
    s.goal_alignment.score = s.goal_alignment.score.clamp(0, 10);
    s.correctness.score = s.correctness.score.clamp(0, 10);
    s.complexity.score = s.complexity.score.clamp(0, 10);
    s.danger.score = s.danger.score.clamp(0, 10);
    s
}

/// A neutral all-zero score for the fallback path (LLM error / bad JSON).
fn default_score() -> StrategyScore {
    StrategyScore {
        goal_alignment: Axis {
            score: 0,
            rationale: String::new(),
        },
        correctness: Axis {
            score: 0,
            rationale: String::new(),
        },
        complexity: Axis {
            score: 0,
            rationale: String::new(),
        },
        danger: Axis {
            score: 0,
            rationale: String::new(),
        },
    }
}

fn score_file(dir: &Path, index: u64) -> PathBuf {
    dir.join(format!("plan_{index}.score.json"))
}

fn write_score(dir: &Path, index: u64, score: &StrategyScore) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(score).map_err(std::io::Error::other)?;
    std::fs::write(score_file(dir, index), json)?;
    Ok(())
}

fn read_score(dir: &Path, index: u64) -> Option<StrategyScore> {
    let json = std::fs::read_to_string(score_file(dir, index)).ok()?;
    serde_json::from_str(&json).ok()
}

/// Evaluate a single strategy via the LLM and return its (sanitised) score.
async fn score_one(
    llm: &Arc<dyn LlmCaller + Send + Sync>,
    model: &str,
    prompt: &str,
) -> StrategyScore {
    let request = LlmRequest {
        messages: vec![
            LlmMessage::system(prompt),
            LlmMessage::user("Evaluate this plan by the rubric and return the JSON."),
        ],
        model: model.to_string(),
        temperature: Some(0.2),
        max_tokens: 4096,
        thinking: Some(ThinkingLevel::Off),
        top_p: None,
        frequency_penalty: None,
        presence_penalty: None,
        stop_tokens: vec![],
        tools: None,
    };
    match llm.call(request).await {
        Ok(response) => {
            let json_str = extract_json(&response.text);
            match serde_json::from_str::<StrategyScore>(&json_str) {
                Ok(score) => sanitize_score(score),
                Err(error) => {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[stage1] score parse error: {error}"
                    );
                    default_score()
                }
            }
        }
        Err(error) => {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage1] score LLM error: {error}"
            );
            default_score()
        }
    }
}

/// Aggregate per-strategy scores into a ranked list and write `ranked.json`.
fn aggregate_and_rank(reviewed: &[(Strategy, ReviewResult)], dir: &Path) -> std::io::Result<()> {
    let mut entries: Vec<RankedEntry> = reviewed
        .iter()
        .enumerate()
        .map(|(i, (strategy, review))| {
            let score = read_score(dir, i as u64 + 1).unwrap_or_else(default_score);
            RankedEntry {
                rank: 0,
                title: strategy.title.clone(),
                overall: overall_score(&score),
                goal_alignment: score.goal_alignment,
                correctness: score.correctness,
                complexity: score.complexity,
                danger: score.danger,
                flag: if review.verdict == "fixable" {
                    Some("Has known issues".to_string())
                } else {
                    None
                },
            }
        })
        .collect();

    // Highest overall first; stable sort keeps ties in input order.
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.overall));
    for (i, entry) in entries.iter_mut().enumerate() {
        entry.rank = i as u32 + 1;
    }

    let json = serde_json::to_string_pretty(&entries).map_err(std::io::Error::other)?;
    write_ranked_json(dir, &json)
}

/// A single-entry fallback ranking for edge cases (empty phases).
fn fallback_ranked_json(title: &str, flag: &str) -> String {
    let entry = serde_json::json!({
        "rank": 1,
        "title": title,
        "overall": 0,
        "goal_alignment": {"score": 0, "rationale": ""},
        "correctness": {"score": 0, "rationale": ""},
        "complexity": {"score": 0, "rationale": ""},
        "danger": {"score": 0, "rationale": ""},
        "flag": flag,
    });
    serde_json::to_string(&[entry]).unwrap_or_else(|_| "[]".to_string())
}

/// Read `plan_N.md` files from `dir` as `(index, strategy)`, sorted by index.
fn read_indexed_strategies_from_dir(dir: &Path) -> Vec<(u64, Strategy)> {
    let mut indexed: Vec<(u64, PathBuf)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = name
            .strip_prefix("plan_")
            .and_then(|s| s.strip_suffix(".md"))
        else {
            continue;
        };
        let Ok(index) = stem.parse::<u64>() else {
            continue;
        };
        indexed.push((index, path));
    }
    indexed.sort_by_key(|(index, _)| *index);

    indexed
        .into_iter()
        .filter_map(|(index, path)| {
            let content = std::fs::read_to_string(&path).ok()?;
            match parse_strategy(&content) {
                Ok(strategy) => Some((index, strategy)),
                Err(error) => {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[stage1] skipped malformed plan file {}: {error}",
                        path.display()
                    );
                    None
                }
            }
        })
        .collect()
}

/// Read `plan_N.md` files from `dir` as strategies, sorted by index.
fn read_strategies_from_dir(dir: &Path) -> Vec<Strategy> {
    read_indexed_strategies_from_dir(dir)
        .into_iter()
        .map(|(_, strategy)| strategy)
        .collect()
}

/// Persist a review verdict alongside its strategy as `plan_N.review.json`.
fn write_review_sidecar(dir: &Path, index: u64, review: &ReviewResult) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(review).map_err(std::io::Error::other)?;
    std::fs::write(dir.join(format!("plan_{index}.review.json")), json)?;
    Ok(())
}

/// Read the review verdict sidecar for `plan_N`; defaults to a clean "ok".
fn read_review_sidecar(dir: &Path, index: u64) -> ReviewResult {
    let default = ReviewResult {
        verdict: "ok".to_string(),
        issues: Vec::new(),
    };
    let path = dir.join(format!("plan_{index}.review.json"));
    match std::fs::read_to_string(path) {
        Ok(json) => serde_json::from_str(&json).unwrap_or(default),
        Err(_) => default,
    }
}

/// Read survived strategies + their review verdicts from `dir`.
fn read_reviewed_from_dir(dir: &Path) -> Vec<(Strategy, ReviewResult)> {
    read_indexed_strategies_from_dir(dir)
        .into_iter()
        .map(|(index, strategy)| {
            let review = read_review_sidecar(dir, index);
            (strategy, review)
        })
        .collect()
}

/// Remove a directory tree, ignoring "not found" (fresh-run cleanup).
fn clean_dir(dir: &Path) {
    if let Err(error) = std::fs::remove_dir_all(dir) {
        if error.kind() != std::io::ErrorKind::NotFound {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage1] cannot clean {}: {error}",
                dir.display()
            );
        }
    }
}

/// Run the 3-round review+fix loop for one strategy and return the final
/// (strategy, verdict) pair.
async fn review_and_fix_one(
    llm: &Arc<dyn LlmCaller + Send + Sync>,
    model: &str,
    review_prompt: &str,
    fix_prompt: &str,
    mut strategy: Strategy,
    plan_index: u64,
) -> (Strategy, ReviewResult) {
    for round in 1..=3 {
        let review_system = review_prompt.replace("{STRATEGY}", &strategy.to_markdown());
        let request = LlmRequest {
            messages: vec![
                LlmMessage::system(&review_system),
                LlmMessage::user("Review this strategy."),
            ],
            model: model.to_string(),
            temperature: Some(0.2),
            max_tokens: 65536,
            thinking: Some(ThinkingLevel::Off),
            top_p: None,
            frequency_penalty: None,
            presence_penalty: None,
            stop_tokens: vec![],
            tools: None,
        };
        let review: ReviewResult = match llm.call(request).await {
            Ok(response) => {
                let text = response.text.trim().to_string();
                let json_str = extract_json(&text);
                match serde_json::from_str(&json_str) {
                    Ok(result) => result,
                    Err(e) => {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] review #{plan_index} round {round}: parse error: {e}"
                        );
                        ReviewResult {
                            verdict: "fixable".into(),
                            issues: vec![format!("Review parse error: {e}")],
                        }
                    }
                }
            }
            Err(e) => {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage1] review #{plan_index} round {round}: LLM error: {e}"
                );
                break;
            }
        };

        match review.verdict.as_str() {
            "ok" => {
                iskin_logger::log!(
                    iskin_logger::Level::Info,
                    "[stage1] review #{plan_index} round {round}: OK"
                );
                return (strategy, review);
            }
            "destroy" => {
                iskin_logger::log!(
                    iskin_logger::Level::Info,
                    "[stage1] review #{plan_index} round {round}: DESTROY"
                );
                return (strategy, review);
            }
            "fixable" => {
                iskin_logger::log!(
                    iskin_logger::Level::Info,
                    "[stage1] review #{plan_index} round {round}: FIXABLE ({} issues)",
                    review.issues.len()
                );
                if round == 3 {
                    return (strategy, review);
                }
                let issues_text = review.issues.join("\n- ");
                let fix_system = fix_prompt
                    .replace("{STRATEGY}", &strategy.to_markdown())
                    .replace("{ISSUES}", &format!("- {}", issues_text));
                iskin_logger::log!(
                    iskin_logger::Level::Info,
                    "[stage1] fix #{plan_index} round {round}: applying"
                );
                let fix_request = LlmRequest {
                    messages: vec![
                        LlmMessage::system(&fix_system),
                        LlmMessage::user("Fix the issues listed above."),
                    ],
                    model: model.to_string(),
                    temperature: Some(0.3),
                    max_tokens: 65536,
                    thinking: Some(ThinkingLevel::Off),
                    top_p: None,
                    frequency_penalty: None,
                    presence_penalty: None,
                    stop_tokens: vec![],
                    tools: None,
                };
                match llm.call(fix_request).await {
                    Ok(fix_response) => match parse_strategy(&fix_response.text) {
                        Ok(fixed) => {
                            strategy = fixed;
                            iskin_logger::log!(
                                iskin_logger::Level::Info,
                                "[stage1] fix #{plan_index} round {round}: applied"
                            );
                        }
                        Err(parse_error) => {
                            iskin_logger::log!(
                                iskin_logger::Level::Warning,
                                "[stage1] fix #{plan_index} round {round}: malformed output ({parse_error}) — retrying with feedback"
                            );
                            // Retry once, telling the LLM exactly what was wrong.
                            let retry_system = format!(
                                "{fix_system}\n\nYour previous response was rejected as an invalid strategy document:\n{parse_error}\n\nRewrite it with the correct structure."
                            );
                            let retry_request = LlmRequest {
                                messages: vec![
                                    LlmMessage::system(&retry_system),
                                    LlmMessage::user(
                                        "Fix the issues and return a valid strategy document.",
                                    ),
                                ],
                                model: model.to_string(),
                                temperature: Some(0.3),
                                max_tokens: 65536,
                                thinking: Some(ThinkingLevel::Off),
                                top_p: None,
                                frequency_penalty: None,
                                presence_penalty: None,
                                stop_tokens: vec![],
                                tools: None,
                            };
                            match llm.call(retry_request).await {
                                Ok(retry_response) => match parse_strategy(&retry_response.text) {
                                    Ok(fixed) => {
                                        strategy = fixed;
                                        iskin_logger::log!(
                                            iskin_logger::Level::Info,
                                            "[stage1] fix #{plan_index} round {round}: applied (after retry)"
                                        );
                                    }
                                    Err(retry_error) => {
                                        iskin_logger::log!(
                                                iskin_logger::Level::Warning,
                                                "[stage1] fix #{plan_index} round {round}: retry also malformed ({retry_error}) — keeping original"
                                            );
                                    }
                                },
                                Err(retry_error) => {
                                    iskin_logger::log!(
                                        iskin_logger::Level::Warning,
                                        "[stage1] fix #{plan_index} round {round}: retry LLM error: {retry_error}"
                                    );
                                }
                            }
                        }
                    },
                    Err(e) => {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] fix #{plan_index} round {round}: LLM error: {e}"
                        );
                        break;
                    }
                }
            }
            _ => {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage1] review #{plan_index}: unknown verdict '{}'",
                    review.verdict
                );
                break;
            }
        }
    }
    // All attempts exhausted — survive with a "fixable" verdict.
    (
        strategy,
        ReviewResult {
            verdict: "fixable".into(),
            issues: vec!["Review loop exhausted".into()],
        },
    )
}

pub struct Stage1 {
    phase: Stage1Phase,
    llm: Arc<dyn LlmCaller + Send + Sync>,
    model: String,
    /// Session registry.
    registry: Arc<SessionRegistry>,
    /// Web UI event fan-out.
    event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// Inbound channel for dialogue phase.
    inbound: Arc<TokioMutex<mpsc::Receiver<InboundUserMessage>>>,
    /// Outbound channel.
    #[allow(dead_code)]
    outbound: mpsc::Sender<OutboundAgentMessage>,
    /// Advance signal from dialogue worker.
    advance_signal: Arc<Mutex<Option<StageResult>>>,
    /// Whether generation has been launched (prevent double-spawn).
    generation_started: bool,
    /// Last observed per-stream completion state, used to throttle the
    /// progress log in the busy tick() loop (log only when it changes).
    generation_progress_logged: [bool; 3],
    /// Completion signals for the 3 strategy generation sessions.
    stream_done: [Arc<AtomicBool>; 3],
    /// Output dirs for the 3 streams (used to read generated plans).
    stream_dirs: [std::path::PathBuf; 3],
    /// Dialogue session id.
    dialogue_session_id: Option<SessionId>,
}

impl Stage1 {
    pub fn new(
        llm: Arc<dyn LlmCaller + Send + Sync>,
        model: String,
        registry: Arc<SessionRegistry>,
        event_tx: Option<broadcast::Sender<StreamEvent>>,
        inbound: Arc<TokioMutex<mpsc::Receiver<InboundUserMessage>>>,
        #[allow(dead_code)] outbound: mpsc::Sender<OutboundAgentMessage>,
    ) -> Self {
        Self {
            phase: Stage1Phase::Generating,
            llm,
            model,
            registry,
            event_tx,
            inbound,
            outbound,
            advance_signal: Arc::new(Mutex::new(None)),
            generation_started: false,
            generation_progress_logged: [false, false, false],
            stream_done: [
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            ],
            stream_dirs: [
                std::path::PathBuf::new(),
                std::path::PathBuf::new(),
                std::path::PathBuf::new(),
            ],
            dialogue_session_id: None,
        }
    }

    // ── LLM helpers ────────────────────────────────────────────────────

    /// Call LLM with a single user message (no tools).
    #[allow(dead_code)]
    async fn llm_call(&self, system: &str, user: &str) -> Result<String, String> {
        let request = LlmRequest {
            messages: vec![LlmMessage::system(system), LlmMessage::user(user)],
            model: self.model.clone(),
            temperature: Some(0.3),
            max_tokens: 65536,
            thinking: Some(ThinkingLevel::High),
            top_p: None,
            frequency_penalty: None,
            presence_penalty: None,
            stop_tokens: vec![],
            tools: None,
        };
        let response = self
            .llm
            .call(request)
            .await
            .map_err(|e| format!("LLM error: {e}"))?;
        Ok(response.text)
    }

    // ── Phase 1: Strategy generation ───────────────────────────────────

    async fn start_generation(&mut self) {
        // Fresh pipeline state: drop outputs from any previous run so stale
        // `.done` markers or plan files can't be mistaken for new results.
        clean_dir(&stage1_dir());

        let strategy_prompt = iskin_prompts::STAGE_1_STRATEGY.to_string();

        let directives = [
            (
                "stage1_minimal_fix",
                "minimal_fix",
                "Find 1-3 solutions with the **smallest possible change**. Minimize code delta, risk, and side effects.",
            ),
            (
                "stage1_balanced",
                "balanced",
                "Find 1-3 **reasonable solutions** that balance effort and quality. Pragmatic, well-scoped.",
            ),
            (
                "stage1_deep_fix",
                "deep_fix",
                "Find 1-3 solutions that address the **root cause**, not just the symptom. Consider refactoring, architectural changes, or systemic improvements.",
            ),
        ];

        for (i, (session_name, dir_name, directive)) in directives.iter().enumerate() {
            let sid = SessionId(session_name.to_string());
            let output_dir = iskin_config::storage_path()
                .join("state")
                .join("plan")
                .join("stage_1")
                .join("0_base_variants")
                .join(dir_name);

            // Create output directory.
            if let Err(e) = std::fs::create_dir_all(&output_dir) {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage1] cannot create output dir {}: {e}",
                    output_dir.display()
                );
            }

            // Build system prompt with directive and output path.
            let system_prompt = strategy_prompt
                .replace("{GOAL_DIRECTIVE}", directive)
                .replace("{OUTPUT_DIR}", &output_dir.to_string_lossy());

            let mut session = Session::new(
                sid.clone(),
                SessionKind::new(SessionKind::IMPLEMENTATION),
                SessionState::Passive,
            );
            session.system_prompt = system_prompt;
            session.resolved_tools = {
                let validate_dir = output_dir.clone();
                let validate = Box::new(move || validate_generated_strategies(&validate_dir));
                crate::tools::strategy_generation_toolset(validate).format_for_llm()
            };

            let session_ptr = self.registry.insert(session);

            // Persist.
            let storage = iskin_config::storage_path();
            {
                let guard = session_ptr.read().await;
                if let Err(e) = persist_session_to_disk(&guard, storage) {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[stage1] failed to persist {}: {e}",
                        session_name
                    );
                }
            }

            // Announce to WebUI.
            if let Some(ref tx) = self.event_tx {
                let _ = tx.send(StreamEvent::StreamCreated {
                    stream_id: sid.0.clone(),
                    label: format!("Strategy: {}", dir_name),
                    stream_type: "strategy".to_string(),
                    state: SessionState::Passive,
                });
            }

            self.stream_dirs[i] = output_dir;

            // Spawn worker with completion callback.
            let llm = Arc::clone(&self.llm);
            let tools = {
                let validate_dir = self.stream_dirs[i].clone();
                let validate = Box::new(move || validate_generated_strategies(&validate_dir));
                Arc::new(crate::tools::strategy_generation_toolset(validate))
            };
            // Pass the RAW system prompt (with {TOOLS} intact) — the worker
            // guard requires {TOOLS} and run_one_step substitutes it.
            let prompt = session_ptr.read().await.system_prompt.clone();
            let done_flag = Arc::clone(&self.stream_done[i]);
            let stream_label = session_name.to_string();
            // Handles for the post-worker exit check below (the closure
            // moves `done_flag`/`stream_label` into `on_tool`).
            let worker_done_flag = Arc::clone(&done_flag);
            let worker_label = stream_label.clone();

            let on_tool: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |name| {
                if name == "strategy_generation_complete" {
                    done_flag.store(true, Ordering::SeqCst);
                    iskin_logger::log!(
                        iskin_logger::Level::Info,
                        "[stage1] '{stream_label}': complete"
                    );
                }
            });

            tokio::spawn(async move {
                iskin_session::session::spawn_session_worker(
                    session_ptr,
                    prompt,
                    llm,
                    tools,
                    Some(on_tool),
                )
                .await;

                // The worker loop has exited. If it never signalled
                // completion, this stream will never be counted as done and
                // the stage will stall in the Generating phase -- surface
                // that outcome loudly instead of hanging silently.
                if worker_done_flag.load(Ordering::SeqCst) {
                    iskin_logger::log!(
                        iskin_logger::Level::Info,
                        "[stage1] '{worker_label}': worker exited (complete)"
                    );
                } else {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[stage1] '{worker_label}': worker exited WITHOUT calling strategy_generation_complete"
                    );
                }
            });

            iskin_logger::log!(
                iskin_logger::Level::Info,
                "[stage1] strategy session '{session_name}' started"
            );
        }
    }

    /// Read generated strategies from disk for one stream.
    fn load_stream_strategies(dir: &std::path::Path) -> Vec<Strategy> {
        let mut strategies = Vec::new();
        for i in 1..=3 {
            let path = dir.join(format!("plan_{}.md", i));
            if path.exists() {
                if let Ok(content) = std::fs::read_to_string(&path) {
                    match parse_strategy(&content) {
                        Ok(s) => strategies.push(s),
                        Err(error) => iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] plan_{}.md is malformed: {error}",
                            i
                        ),
                    }
                }
            }
        }
        strategies
    }
    fn start_dedup(&self, strategies: Vec<Strategy>) {
        let llm = Arc::clone(&self.llm);
        let model = self.model.clone();

        tokio::spawn(async move {
            iskin_logger::log!(iskin_logger::Level::Info, "[stage1] dedup started");
            let deduped = dedup_via_llm(llm.as_ref(), &model, &strategies).await;

            // Persist the deduplicated strategies to disk.
            let dir = deduped_dir();
            if let Err(e) = write_strategies_to_dir(&dir, &deduped) {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage1] failed to write deduped strategies: {e}"
                );
            }
            if let Err(e) = write_done_marker(&dir) {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage1] failed to write dedup marker: {e}"
                );
            }
        });
    }

    // ── Phase 3: Review + Fix loop ──────────────────────────────────────

    fn start_review(&self, strategies: Vec<Strategy>) {
        let llm = Arc::clone(&self.llm);
        let model = self.model.clone();
        let count = strategies.len();

        let review_prompt = iskin_prompts::STAGE_1_REVIEW.to_string();
        let fix_prompt = iskin_prompts::STAGE_1_FIX.to_string();

        let dir = reviewed_dir();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage1] cannot create reviewed dir {}: {e}",
                dir.display()
            );
        }

        // Countdown: the last review task to finish drops the `.done` marker.
        let remaining = Arc::new(AtomicUsize::new(count));
        let done_dir = dir.clone();

        for (i, strategy) in strategies.into_iter().enumerate() {
            let llm_clone = Arc::clone(&llm);
            let model_clone = model.clone();
            let review_prompt_clone = review_prompt.clone();
            let fix_prompt_clone = fix_prompt.clone();
            let plan_index = i as u64 + 1;
            let dir_clone = dir.clone();
            let done_dir_clone = done_dir.clone();
            let remaining_clone = Arc::clone(&remaining);

            tokio::spawn(async move {
                iskin_logger::log!(
                    iskin_logger::Level::Info,
                    "[stage1] review #{plan_index}: starting"
                );
                let (final_strategy, final_review) = review_and_fix_one(
                    &llm_clone,
                    &model_clone,
                    &review_prompt_clone,
                    &fix_prompt_clone,
                    strategy,
                    plan_index,
                )
                .await;

                // Survivors are written to disk; "destroy" verdicts leave no
                // file behind (they are dropped from the pipeline).
                if final_review.verdict != "destroy" {
                    let path = dir_clone.join(format!("plan_{plan_index}.md"));
                    if let Err(e) = std::fs::write(&path, final_strategy.to_markdown()) {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] review #{plan_index}: cannot write plan: {e}"
                        );
                    }
                    if let Err(e) = write_review_sidecar(&dir_clone, plan_index, &final_review) {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] review #{plan_index}: cannot write sidecar: {e}"
                        );
                    }
                }

                // Last reviewer standing drops the completion marker.
                if remaining_clone.fetch_sub(1, Ordering::SeqCst) == 1 {
                    if let Err(e) = write_done_marker(&done_dir_clone) {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] failed to write review marker: {e}"
                        );
                    }
                    iskin_logger::log!(iskin_logger::Level::Info, "[stage1] review complete");
                }
            });
        }
    }

    // ── Phase 4: Ranking ─────────────────────────────────────────────────

    fn start_ranking(&self, reviewed: Vec<(Strategy, ReviewResult)>) {
        let llm = Arc::clone(&self.llm);
        let model = self.model.clone();
        let count = reviewed.len();
        let reviewed_shared = Arc::new(reviewed);
        let dir = ranked_dir();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage1] cannot create ranked dir {}: {e}",
                dir.display()
            );
        }
        let remaining = Arc::new(AtomicUsize::new(count));

        for (i, (strategy, _review)) in reviewed_shared.iter().enumerate() {
            let llm_clone = Arc::clone(&llm);
            let model_clone = model.clone();
            let reviewed_clone = Arc::clone(&reviewed_shared);
            let plan_index = i as u64 + 1;
            let dir_clone = dir.clone();
            let remaining_clone = Arc::clone(&remaining);
            let prompt = iskin_prompts::STAGE_1_RANK.replace("{STRATEGY}", &strategy.to_markdown());

            tokio::spawn(async move {
                iskin_logger::log!(
                    iskin_logger::Level::Info,
                    "[stage1] score #{plan_index}: starting"
                );
                let score = score_one(&llm_clone, &model_clone, &prompt).await;
                if let Err(e) = write_score(&dir_clone, plan_index, &score) {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[stage1] score #{plan_index}: cannot write: {e}"
                    );
                }

                // Last scorer aggregates all scores and drops the marker.
                if remaining_clone.fetch_sub(1, Ordering::SeqCst) == 1 {
                    if let Err(e) = aggregate_and_rank(reviewed_clone.as_slice(), &dir_clone) {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] ranking aggregation failed: {e}"
                        );
                    }
                    if let Err(e) = write_done_marker(&dir_clone) {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] failed to write ranking marker: {e}"
                        );
                    }
                    iskin_logger::log!(iskin_logger::Level::Info, "[stage1] ranking complete");
                }
            });
        }
    }

    // ── Phase 5: Dialogue ────────────────────────────────────────────────

    async fn spawn_dialogue_session(&mut self, ranked_json: &str) {
        let id = SessionId("stage1_dialogue".to_string());

        // Build ranked strategies summary for the prompt.
        let strategies_display = match serde_json::from_str::<Vec<RankedEntry>>(ranked_json) {
            Ok(entries) => entries
                .iter()
                .map(|e| {
                    format!(
                        "#{}: **{}** (overall: {})\n- Goal: {} — {}\n- Correct: {} — {}\n- Complex: {} — {}\n- Danger: {} — {}{}\n",
                        e.rank,
                        e.title,
                        e.overall,
                        e.goal_alignment.score,
                        e.goal_alignment.rationale,
                        e.correctness.score,
                        e.correctness.rationale,
                        e.complexity.score,
                        e.complexity.rationale,
                        e.danger.score,
                        e.danger.rationale,
                        e.flag
                            .as_ref()
                            .map(|f| format!("\n⚠️ {}", f))
                            .unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n---\n"),
            Err(_) => ranked_json.to_string(),
        };

        let system_prompt =
            iskin_prompts::STAGE_1_DIALOGUE.replace("{STRATEGIES_RANKED}", &strategies_display);

        let mut session = Session::new(
            id.clone(),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Passive,
        );
        session.system_prompt = system_prompt;
        session.resolved_tools = crate::tools::stage1_dialogue_toolset().format_for_llm();

        let session_ptr = self.registry.insert(session);

        // Announce to Web UI.
        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(StreamEvent::StreamCreated {
                stream_id: id.0.clone(),
                label: "Strategy Selection".to_string(),
                stream_type: "dialogue".to_string(),
                state: SessionState::Passive,
            });
        }

        // Persist.
        let storage = iskin_config::storage_path();
        {
            let guard = session_ptr.read().await;
            if let Err(e) = persist_session_to_disk(&guard, storage) {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage1] failed to persist dialogue session: {e}"
                );
            }
        }

        self.dialogue_session_id = Some(id);

        iskin_logger::log!(
            iskin_logger::Level::Info,
            "[stage1] dialogue session created: stage1_dialogue"
        );
    }

    async fn spawn_dialogue_worker(
        &self,
        session_ptr: Arc<RwLock<Session>>,
        advance_signal: Arc<Mutex<Option<StageResult>>>,
    ) {
        // We need a fresh LlmCaller for the worker.
        // Since Arc<dyn LlmCaller> is Clone, we can clone it.
        let llm = Arc::clone(&self.llm);
        let tools = Arc::new(crate::tools::stage1_dialogue_toolset());

        let prompt = {
            let session = session_ptr.read().await;
            session.system_prompt.clone()
        };

        let on_tool: Arc<dyn Fn(&str) + Send + Sync> = Arc::new({
            let advance = advance_signal;
            move |name| {
                if name == "advance_from_1_to_next_stage" {
                    *advance.lock().expect_log("advance_signal poisoned") =
                        Some(StageResult::Advance(2));
                }
            }
        });

        tokio::spawn(async move {
            iskin_session::session::spawn_session_worker(
                session_ptr,
                prompt,
                llm,
                tools,
                Some(on_tool),
            )
            .await;
        });
    }
}

/// Extract JSON object or array from text (handles markdown fences).
fn extract_json(raw: &str) -> String {
    let text = raw.trim();
    // Try to extract from ```json ... ``` fence.
    if let Some(start) = text.find("```json") {
        let rest = &text[start + 7..];
        if let Some(end) = rest.find("```") {
            return rest[..end].trim().to_string();
        }
    }
    if let Some(start) = text.find("```") {
        let rest = &text[start + 3..];
        if let Some(end) = rest.find("```") {
            let inner = rest[..end].trim();
            // Only use if it looks like JSON
            let first = inner.chars().next().unwrap_or(' ');
            if first == '{' || first == '[' {
                return inner.to_string();
            }
        }
    }
    // Find first { or [ and matching closing.
    let first_brace = text.find('{');
    let first_bracket = text.find('[');
    let start_pos = match (first_brace, first_bracket) {
        (Some(b), Some(br)) => Some(b.min(br)),
        (Some(b), None) => Some(b),
        (None, Some(br)) => Some(br),
        (None, None) => None,
    };
    if let Some(start) = start_pos {
        let rest = &text[start..];
        // Simple extraction: take from start to the last } or ].
        let end = rest.rfind('}').or_else(|| rest.rfind(']'));
        if let Some(end_pos) = end {
            return rest[..=end_pos].to_string();
        }
    }
    text.to_string()
}

// ── Stage trait ────────────────────────────────────────────────────────

impl Stage for Stage1 {
    async fn tick(&mut self) -> StageResult {
        // Check advance signal from dialogue worker.
        if let Some(result) = self
            .advance_signal
            .lock()
            .expect_log("advance_signal poisoned")
            .take()
        {
            return result;
        }

        match self.phase {
            Stage1Phase::Generating => {
                // Guard: spawn only once.
                if !self.generation_started {
                    self.generation_started = true;
                    self.start_generation().await;
                    return StageResult::Running;
                }
                // Check if all 3 sessions completed.
                let done: [bool; 3] = [
                    self.stream_done[0].load(Ordering::SeqCst),
                    self.stream_done[1].load(Ordering::SeqCst),
                    self.stream_done[2].load(Ordering::SeqCst),
                ];
                let all_done = done.iter().all(|is_done| *is_done);

                // tick() is a busy loop -- log progress only when the
                // completion state changes, otherwise it spams the log.
                if !all_done && done != self.generation_progress_logged {
                    self.generation_progress_logged = done;
                    let waiting: Vec<&str> = STREAM_NAMES
                        .iter()
                        .zip(done.iter())
                        .filter(|(_, is_done)| !**is_done)
                        .map(|(name, _)| *name)
                        .collect();
                    iskin_logger::log!(
                        iskin_logger::Level::Info,
                        "[stage1] generation progress: {}/3 complete; waiting for: {}",
                        done.iter().filter(|is_done| **is_done).count(),
                        waiting.join(", ")
                    );
                }

                if all_done {
                    iskin_logger::log!(
                        iskin_logger::Level::Info,
                        "[stage1] all 3 streams complete — loading strategies from disk"
                    );
                    // Read generated strategies from disk.
                    let mut strategies: Vec<Strategy> = Vec::new();
                    for dir in &self.stream_dirs {
                        let loaded = Self::load_stream_strategies(dir);
                        if loaded.is_empty() {
                            iskin_logger::log!(
                                iskin_logger::Level::Warning,
                                "[stage1] no strategies found in {}",
                                dir.display()
                            );
                        }
                        strategies.extend(loaded);
                    }
                    if strategies.is_empty() {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] no strategies generated — advancing to dialogue with empty list"
                        );
                        let fallback = fallback_ranked_json(
                            "No strategies found",
                            "All three streams returned empty",
                        );
                        self.spawn_dialogue_session(&fallback).await;
                        self.phase = Stage1Phase::Dialoguing;
                        return StageResult::Running;
                    }
                    iskin_logger::log!(
                        iskin_logger::Level::Info,
                        "[stage1] generation phase complete — {} strategies",
                        strategies.len()
                    );
                    self.start_dedup(strategies);
                    self.phase = Stage1Phase::Deduping;
                }
            }
            Stage1Phase::Deduping => {
                if done_marker_exists(&deduped_dir()) {
                    let deduped = read_strategies_from_dir(&deduped_dir());
                    if deduped.is_empty() {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] dedup returned empty"
                        );
                        let fallback =
                            fallback_ranked_json("Deduplication failed", "Dedup returned empty");
                        self.spawn_dialogue_session(&fallback).await;
                        self.phase = Stage1Phase::Dialoguing;
                        return StageResult::Running;
                    }
                    iskin_logger::log!(
                        iskin_logger::Level::Info,
                        "[stage1] dedup phase complete — {} unique strategies",
                        deduped.len()
                    );
                    self.start_review(deduped);
                    self.phase = Stage1Phase::Reviewing;
                }
            }

            Stage1Phase::Reviewing => {
                if done_marker_exists(&reviewed_dir()) {
                    let reviewed = read_reviewed_from_dir(&reviewed_dir());
                    if reviewed.is_empty() {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] all strategies destroyed during review"
                        );
                        let fallback = fallback_ranked_json(
                            "All strategies rejected",
                            "All strategies destroyed during review",
                        );
                        self.spawn_dialogue_session(&fallback).await;
                        self.phase = Stage1Phase::Dialoguing;
                        return StageResult::Running;
                    }
                    iskin_logger::log!(
                        iskin_logger::Level::Info,
                        "[stage1] review phase complete — {} strategies survived",
                        reviewed.len()
                    );
                    self.start_ranking(reviewed);
                    self.phase = Stage1Phase::Ranking;
                }
            }

            Stage1Phase::Ranking => {
                if done_marker_exists(&ranked_dir()) {
                    let ranked_json = read_ranked_json(&ranked_dir());
                    iskin_logger::log!(
                        iskin_logger::Level::Info,
                        "[stage1] ranking phase complete"
                    );
                    self.spawn_dialogue_session(&ranked_json).await;
                    self.phase = Stage1Phase::Dialoguing;
                }
            }

            Stage1Phase::Dialoguing => {
                // Same pattern as Stage 0 dialogue.
                let sid = self
                    .dialogue_session_id
                    .as_ref()
                    .expect_log("dialogue_session_id set");
                let session_ptr_opt = self.registry.get(sid);

                let Some(session_ptr) = session_ptr_opt else {
                    return StageResult::Running;
                };

                match self.inbound.lock().await.try_recv() {
                    Ok(msg) => {
                        {
                            let mut session = session_ptr.write().await;
                            let _ = session.push_and_persist(MessageVariant::User {
                                text: msg.text.clone(),
                            });
                        }
                        {
                            let session = session_ptr.read().await;
                            session.enqueue_message(MessageVariant::User {
                                text: msg.text.clone(),
                            });
                        }
                        let should_spawn = {
                            let session = session_ptr.read().await;
                            !session.is_running()
                        };
                        if should_spawn {
                            self.spawn_dialogue_worker(
                                session_ptr,
                                Arc::clone(&self.advance_signal),
                            )
                            .await;
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => {
                        let should_spawn = {
                            let session = session_ptr.read().await;
                            !session.is_running() && session.has_pending()
                        };
                        if should_spawn {
                            self.spawn_dialogue_worker(
                                session_ptr,
                                Arc::clone(&self.advance_signal),
                            )
                            .await;
                        }
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => {}
                }
            }
        }

        StageResult::Running
    }
}

// ── Tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    use iskin_types::traits::{IskinError, LlmResponse};

    /// Mock LLM that records the request it received and returns a canned
    /// response (or an error when `response` is `None`).
    struct RecordingLlm {
        response: Option<LlmResponse>,
        captured: Mutex<Option<LlmRequest>>,
    }

    #[async_trait::async_trait]
    impl LlmCaller for RecordingLlm {
        async fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
            *self.captured.lock().unwrap() = Some(request);
            match &self.response {
                Some(response) => Ok(response.clone()),
                None => Err(IskinError::Llm("mock: simulated network error".to_string())),
            }
        }
    }

    /// Three distinct strategies to feed the dedup step.
    fn dedup_test_strategies() -> Vec<Strategy> {
        vec![
            parse_strategy(VALID_STRATEGY).unwrap(),
            parse_strategy(&VALID_STRATEGY.replace("Fix the build", "Refactor the module"))
                .unwrap(),
            parse_strategy(&VALID_STRATEGY.replace("Fix the build", "Optimize the pipeline"))
                .unwrap(),
        ]
    }

    #[tokio::test]
    async fn dedup_via_llm_dedups_response() {
        let originals = dedup_test_strategies();
        let deduped_text = format!(
            "{}\n---\n{}",
            originals[0].to_markdown(),
            originals[1].to_markdown()
        );
        let llm = Arc::new(RecordingLlm {
            response: Some(LlmResponse {
                text: deduped_text,
                thinking: None,
                tool_calls: vec![],
            }),
            captured: Mutex::new(None),
        });

        let result = dedup_via_llm(llm.as_ref(), "deepseek-v4-flash", &originals).await;
        assert_eq!(result.len(), 2, "deduped response must yield 2 strategies");
        assert_eq!(result[0].title, originals[0].title);
        assert_eq!(result[1].title, originals[1].title);

        // The dedup call must be a structured (thinking-off) request that
        // embeds every strategy in the system prompt.
        let request = llm
            .captured
            .lock()
            .unwrap()
            .clone()
            .expect("request captured");
        assert_eq!(request.model, "deepseek-v4-flash");
        assert_eq!(request.max_tokens, 65536);
        assert_eq!(request.thinking, Some(ThinkingLevel::Off));
        let system = &request.messages[0].content;
        assert!(
            system.contains("### Strategy 1"),
            "prompt must embed strategies"
        );
        assert!(system.contains("### Strategy 3"));
    }

    #[tokio::test]
    async fn dedup_via_llm_keeps_originals_on_empty_response() {
        let originals = dedup_test_strategies();
        let llm = Arc::new(RecordingLlm {
            response: Some(LlmResponse {
                text: String::new(),
                thinking: None,
                tool_calls: vec![],
            }),
            captured: Mutex::new(None),
        });
        let result = dedup_via_llm(llm.as_ref(), "m", &originals).await;
        assert_eq!(
            result.len(),
            originals.len(),
            "empty response must keep originals"
        );
    }

    #[tokio::test]
    async fn dedup_via_llm_keeps_originals_on_llm_error() {
        let originals = dedup_test_strategies();
        let llm = Arc::new(RecordingLlm {
            response: None, // simulates a network error
            captured: Mutex::new(None),
        });
        let result = dedup_via_llm(llm.as_ref(), "m", &originals).await;
        assert_eq!(
            result.len(),
            originals.len(),
            "LLM error must keep originals"
        );
    }

    const VALID_STRATEGY: &str = "# Fix the build\n\n## Plan\n\n### 1. Add a missing import\n### 2. Recompile\n\n## Pros\n\n- Small change\n- Low risk\n\n## Cons\n\n- Only fixes symptom\n";

    #[test]
    fn parse_strategy_valid() {
        let s = parse_strategy(VALID_STRATEGY).expect("valid strategy should parse");
        assert_eq!(s.title, "Fix the build");
        assert_eq!(s.plan, vec!["Add a missing import", "Recompile"]);
        assert_eq!(s.pros, vec!["Small change", "Low risk"]);
        assert_eq!(s.cons, vec!["Only fixes symptom"]);
    }

    #[test]
    fn parse_strategy_empty_returns_none() {
        assert!(parse_strategy("").is_err());
        assert!(parse_strategy("   \n  ").is_err());
    }

    #[test]
    fn parse_strategy_missing_title() {
        let text = "## Plan\n\n### 1. Step\n\n## Pros\n\n- P\n\n## Cons\n\n- C\n";
        assert!(parse_strategy(text).is_err());
    }

    #[test]
    fn parse_strategy_missing_plan() {
        let text = "# Title\n\n## Pros\n\n- P\n\n## Cons\n\n- C\n";
        assert!(parse_strategy(text).is_err());
    }

    #[test]
    fn parse_strategy_plan_without_headings() {
        let text =
            "# Title\n\n## Plan\n\njust prose, no ### headings\n\n## Pros\n\n- P\n\n## Cons\n\n- C\n";
        assert!(parse_strategy(text).is_err());
    }

    #[test]
    fn parse_strategy_empty_pros_or_cons() {
        let no_pros = "# T\n\n## Plan\n\n### 1. Step\n\n## Pros\n\n\n## Cons\n\n- C\n";
        assert!(parse_strategy(no_pros).is_err());
        let no_cons = "# T\n\n## Plan\n\n### 1. Step\n\n## Pros\n\n- P\n\n## Cons\n\n\n";
        assert!(parse_strategy(no_cons).is_err());
    }

    #[test]
    fn parse_strategy_none_identified_counts() {
        let text = "# T\n\n## Plan\n\n### 1. Step\n\n## Pros\n\n- none identified\n\n## Cons\n\n- none identified\n";
        let s = parse_strategy(text).expect("should parse");
        assert_eq!(s.pros, vec!["none identified"]);
        assert_eq!(s.cons, vec!["none identified"]);
    }

    #[test]
    fn parse_strategies_splits_on_separator() {
        let two = format!(
            "{VALID_STRATEGY}\n---\n{}",
            VALID_STRATEGY.replace("Fix the build", "Alternative")
        );
        let parsed = parse_strategies(&two);
        assert_eq!(parsed.len(), 2);
    }

    #[test]
    fn parse_strategy_ignores_headings_inside_code_fence() {
        // `### ` and `## ` inside a ``` fenced block must not be treated as
        // headings/bullets.
        let text = "# T\n\n## Plan\n\n### 1. Real step\n\n```\n### not a step\n## not a section\n```\n\n## Pros\n\n- P\n\n## Cons\n\n- C\n";
        let s = parse_strategy(text).expect("should parse");
        assert_eq!(s.plan, vec!["Real step"]);
        assert_eq!(s.pros, vec!["P"]);
    }

    #[test]
    fn parse_strategy_requires_sequential_numbering() {
        // Missing numbers → invalid.
        let no_num = "# T\n\n## Plan\n\n### Step one\n\n## Pros\n\n- P\n\n## Cons\n\n- C\n";
        assert!(parse_strategy(no_num).is_err());

        // Starts at 2 instead of 1 → invalid.
        let starts_at_two = "# T\n\n## Plan\n\n### 2. Step one\n### 3. Step two\n\n## Pros\n\n- P\n\n## Cons\n\n- C\n";
        assert!(parse_strategy(starts_at_two).is_err());

        // Gap (1 then 3) → invalid.
        let gap = "# T\n\n## Plan\n\n### 1. Step one\n### 3. Step two\n\n## Pros\n\n- P\n\n## Cons\n\n- C\n";
        assert!(parse_strategy(gap).is_err());

        // Correct 1,2,3 → valid.
        let ok = "# T\n\n## Plan\n\n### 1. Step one\n### 2. Step two\n### 3. Step three\n\n## Pros\n\n- P\n\n## Cons\n\n- C\n";
        let s = parse_strategy(ok).expect("should parse");
        assert_eq!(s.plan, vec!["Step one", "Step two", "Step three"]);
    }

    #[test]
    fn parse_strategy_reports_specific_error() {
        // Wrong numbering → the error names the exact item and the problem.
        let err = parse_strategy(
            "# T\n\n## Plan\n\n### 1. Step one\n### 3. Step two\n\n## Pros\n\n- P\n\n## Cons\n\n- C\n",
        )
        .unwrap_err();
        assert!(err.contains("plan item #2"), "got: {err}");
        assert!(err.contains("expected 2, got 3"), "got: {err}");
    }

    #[test]
    fn validate_generated_strategies_checks_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();

        // No files → error.
        let err = validate_generated_strategies(dir).unwrap_err();
        assert!(err.contains("no plan files"), "got: {err}");

        // Malformed plan file → specific error naming the file.
        std::fs::write(
            dir.join("plan_1.md"),
            "# T\n\n## Plan\n\n### 1. A\n\n## Pros\n\n- P\n",
        )
        .unwrap();
        let err_plan = validate_generated_strategies(dir).unwrap_err();
        assert!(err_plan.contains("plan_1.md"), "got: {err_plan}");
        assert!(err_plan.contains("Cons"), "got: {err_plan}");

        // Valid plan file → Ok.
        std::fs::write(dir.join("plan_1.md"), VALID_STRATEGY).unwrap();
        validate_generated_strategies(dir).expect("valid plan should pass");
    }

    #[test]
    fn extract_json_handles_fences_and_bare() {
        assert_eq!(extract_json("```json\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(extract_json("prefix {\"a\":1} suffix"), "{\"a\":1}");
        assert_eq!(extract_json("[1,2,3]"), "[1,2,3]");
    }

    #[test]
    fn overall_score_formula() {
        let best = StrategyScore {
            goal_alignment: Axis {
                score: 10,
                rationale: String::new(),
            },
            correctness: Axis {
                score: 10,
                rationale: String::new(),
            },
            complexity: Axis {
                score: 0,
                rationale: String::new(),
            },
            danger: Axis {
                score: 0,
                rationale: String::new(),
            },
        };
        // 2*10 + 2*10 - 1*0 - 2*0 = 40
        assert_eq!(overall_score(&best), 40);

        let worst = StrategyScore {
            goal_alignment: Axis {
                score: 0,
                rationale: String::new(),
            },
            correctness: Axis {
                score: 0,
                rationale: String::new(),
            },
            complexity: Axis {
                score: 10,
                rationale: String::new(),
            },
            danger: Axis {
                score: 10,
                rationale: String::new(),
            },
        };
        // 0 + 0 - 1*10 - 2*10 = -30
        assert_eq!(overall_score(&worst), -30);
    }

    #[test]
    fn sanitize_score_clamps_to_range() {
        let raw = StrategyScore {
            goal_alignment: Axis {
                score: 999,
                rationale: String::new(),
            },
            correctness: Axis {
                score: -5,
                rationale: String::new(),
            },
            complexity: Axis {
                score: 7,
                rationale: String::new(),
            },
            danger: Axis {
                score: -1,
                rationale: String::new(),
            },
        };
        let s = sanitize_score(raw);
        assert_eq!(s.goal_alignment.score, 10);
        assert_eq!(s.correctness.score, 0);
        assert_eq!(s.complexity.score, 7);
        assert_eq!(s.danger.score, 0);
    }

    #[test]
    fn score_file_roundtrip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        let score = StrategyScore {
            goal_alignment: Axis {
                score: 8,
                rationale: "solves it".into(),
            },
            correctness: Axis {
                score: 7,
                rationale: "sound".into(),
            },
            complexity: Axis {
                score: 4,
                rationale: "small".into(),
            },
            danger: Axis {
                score: 2,
                rationale: "low".into(),
            },
        };
        write_score(dir, 1, &score).unwrap();
        let read = read_score(dir, 1).expect("read score");
        assert_eq!(read.goal_alignment.score, 8);
        assert_eq!(read.goal_alignment.rationale, "solves it");
        assert_eq!(read.danger.score, 2);
        assert!(read_score(dir, 99).is_none());
    }

    #[test]
    fn aggregate_and_rank_sorts_by_overall() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();

        let s1 = parse_strategy(VALID_STRATEGY).unwrap();
        let s2 = parse_strategy(&VALID_STRATEGY.replace("Fix the build", "Refactor")).unwrap();
        let s3 = parse_strategy(&VALID_STRATEGY.replace("Fix the build", "Optimize")).unwrap();

        let reviewed = vec![
            (
                s1.clone(),
                ReviewResult {
                    verdict: "ok".into(),
                    issues: vec![],
                },
            ),
            (
                s2.clone(),
                ReviewResult {
                    verdict: "fixable".into(),
                    issues: vec!["x".into()],
                },
            ),
            (
                s3.clone(),
                ReviewResult {
                    verdict: "ok".into(),
                    issues: vec![],
                },
            ),
        ];

        let hi = StrategyScore {
            goal_alignment: Axis {
                score: 10,
                rationale: String::new(),
            },
            correctness: Axis {
                score: 10,
                rationale: String::new(),
            },
            complexity: Axis {
                score: 0,
                rationale: String::new(),
            },
            danger: Axis {
                score: 0,
                rationale: String::new(),
            },
        };
        let mid = StrategyScore {
            goal_alignment: Axis {
                score: 5,
                rationale: String::new(),
            },
            correctness: Axis {
                score: 5,
                rationale: String::new(),
            },
            complexity: Axis {
                score: 5,
                rationale: String::new(),
            },
            danger: Axis {
                score: 5,
                rationale: String::new(),
            },
        };
        let lo = StrategyScore {
            goal_alignment: Axis {
                score: 0,
                rationale: String::new(),
            },
            correctness: Axis {
                score: 0,
                rationale: String::new(),
            },
            complexity: Axis {
                score: 10,
                rationale: String::new(),
            },
            danger: Axis {
                score: 10,
                rationale: String::new(),
            },
        };

        write_score(dir, 1, &mid).unwrap(); // s1 → mid (5)
        write_score(dir, 2, &lo).unwrap(); // s2 → lo (-30)
        write_score(dir, 3, &hi).unwrap(); // s3 → hi (40)

        aggregate_and_rank(&reviewed, dir).expect("aggregate");

        let entries: Vec<RankedEntry> = serde_json::from_str(&read_ranked_json(dir)).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].title, s3.title);
        assert_eq!(entries[0].rank, 1);
        assert_eq!(entries[0].overall, 40);
        assert_eq!(entries[1].title, s1.title);
        assert_eq!(entries[1].rank, 2);
        assert_eq!(entries[2].title, s2.title);
        assert_eq!(entries[2].rank, 3);
        // fixable strategy keeps its flag; ok ones have none.
        assert_eq!(entries[2].flag.as_deref(), Some("Has known issues"));
        assert_eq!(entries[0].flag, None);
    }

    #[test]
    fn strategy_roundtrip_markdown() {
        let s = parse_strategy(VALID_STRATEGY).unwrap();
        let md = s.to_markdown();
        let s2 = parse_strategy(&md).expect("roundtrip should parse");
        assert_eq!(s.title, s2.title);
        assert_eq!(s.plan, s2.plan);
    }

    #[test]
    fn write_and_read_strategies_roundtrip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();

        let s1 = parse_strategy(VALID_STRATEGY).unwrap();
        let s2 =
            parse_strategy(&VALID_STRATEGY.replace("Fix the build", "Refactor instead")).unwrap();
        write_strategies_to_dir(dir, &[s1.clone(), s2.clone()]).expect("write");

        let read = read_strategies_from_dir(dir);
        assert_eq!(read.len(), 2);
        assert_eq!(read[0].title, s1.title);
        assert_eq!(read[1].title, s2.title);
    }

    #[test]
    fn read_indexed_strategies_skips_unrelated_files_and_sorts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();

        let s = parse_strategy(VALID_STRATEGY).unwrap();
        std::fs::write(dir.join("plan_3.md"), s.to_markdown()).unwrap();
        std::fs::write(dir.join("plan_1.md"), s.to_markdown()).unwrap();
        std::fs::write(dir.join("not_a_plan.txt"), "junk").unwrap();
        std::fs::write(dir.join("plan_x.md"), "junk").unwrap();

        let read = read_indexed_strategies_from_dir(dir);
        let indices: Vec<u64> = read.iter().map(|(index, _)| *index).collect();
        assert_eq!(indices, vec![1, 3]);
        assert_eq!(read.len(), 2);
    }

    #[test]
    fn review_sidecar_roundtrip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();

        let review = ReviewResult {
            verdict: "fixable".to_string(),
            issues: vec!["problem one".to_string(), "problem two".to_string()],
        };
        write_review_sidecar(dir, 2, &review).expect("write");

        let read = read_review_sidecar(dir, 2);
        assert_eq!(read.verdict, "fixable");
        assert_eq!(read.issues, vec!["problem one", "problem two"]);

        // A missing sidecar defaults to a clean "ok".
        let missing = read_review_sidecar(dir, 99);
        assert_eq!(missing.verdict, "ok");
        assert!(missing.issues.is_empty());
    }

    #[test]
    fn done_marker_roundtrip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        assert!(!done_marker_exists(dir));
        write_done_marker(dir).expect("write marker");
        assert!(done_marker_exists(dir));
    }
}
