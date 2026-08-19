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
//! spawns tokio tasks; results land in shared slots polled by tick().

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iskin_config;
use iskin_session::{
    persist_session_to_disk, MessageVariant, Session, SessionId, SessionKind, SessionRegistry,
};
use iskin_types::config::ThinkingLevel;
use iskin_types::stream::{InboundUserMessage, OutboundAgentMessage, SessionState, StreamEvent};
use iskin_types::traits::{LlmCaller, LlmMessage, LlmRequest};
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc, Mutex as TokioMutex, RwLock};

use crate::stage_machine::{Stage, StageResult};

// ── Type aliases ───────────────────────────────────────────────────────

type StrategySlot = Arc<Mutex<Option<Vec<Strategy>>>>;
type ReviewedSlot = Arc<Mutex<Option<Vec<(Strategy, ReviewResult)>>>>;
type ReviewedPlanSlot = Arc<Mutex<Option<(Strategy, ReviewResult)>>>;
type RankedSlot = Arc<Mutex<Option<String>>>;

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
            .map(|(i, s)| format!("{}. {}", i + 1, s))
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

/// Parse a strategy document from markdown. Returns `None` if invalid.
fn parse_strategy(text: &str) -> Option<Strategy> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }

    // Must have # Title
    let title = text
        .lines()
        .find(|l| l.starts_with("# "))
        .map(|l| l[2..].trim().to_string())?;

    // Must have ## Plan with numbered items
    let plan_section = extract_section(text, "## Plan")?;
    if plan_section.trim().is_empty() {
        return None;
    }
    let plan: Vec<String> = plan_section
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty()
                && t.chars().next().is_some_and(|c| c.is_ascii_digit())
                && t.contains(". ")
        })
        .map(|l| {
            let trimmed = l.trim();
            // Strip leading number + ". "
            trimmed[trimmed.find(". ").unwrap() + 2..].to_string()
        })
        .collect();

    if plan.is_empty() {
        return None;
    }

    // Must have ## Pros (non-empty, at minimum "none identified")
    let pros_section = extract_section(text, "## Pros").unwrap_or_default();
    let pros: Vec<String> = pros_section
        .lines()
        .filter(|l| l.trim().starts_with("- "))
        .map(|l| l.trim()[2..].to_string())
        .collect();
    if pros.is_empty() {
        return None;
    }

    // Must have ## Cons (non-empty, at minimum "none identified")
    let cons_section = extract_section(text, "## Cons").unwrap_or_default();
    let cons: Vec<String> = cons_section
        .lines()
        .filter(|l| l.trim().starts_with("- "))
        .map(|l| l.trim()[2..].to_string())
        .collect();
    if cons.is_empty() {
        return None;
    }

    Some(Strategy {
        title,
        plan,
        pros,
        cons,
    })
}

/// Extract a markdown section between `heading` and next `## ` or `# `.
fn extract_section<'a>(text: &'a str, heading: &str) -> Option<&'a str> {
    let start = text.find(heading)? + heading.len();
    let rest = &text[start..];
    // Find next heading of same or higher level.
    let end = rest
        .find("\n## ")
        .or_else(|| rest.find("\n# "))
        .unwrap_or(rest.len());
    Some(rest[..end].trim())
}

/// Parse multiple strategies separated by `---`.
fn parse_strategies(text: &str) -> Vec<Strategy> {
    text.split("\n---\n")
        .filter_map(|chunk| parse_strategy(chunk.trim()))
        .collect()
}

// ── Review result ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
struct ReviewResult {
    verdict: String, // "ok" | "fixable" | "destroy"
    #[serde(default)]
    issues: Vec<String>,
}

// ── Ranked entry ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
struct RankedEntry {
    rank: u32,
    title: String,
    summary: String,
    strength: String,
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

pub struct Stage1 {
    phase: Stage1Phase,
    llm: Arc<dyn LlmCaller + Send + Sync>,
    model: String,
    /// Shared slot: deduplicated strategies.
    deduped_slot: StrategySlot,
    /// Shared slot: reviewed strategies + verdicts.
    reviewed_slot: ReviewedSlot,
    /// Shared slot: ranked JSON string.
    ranked_slot: RankedSlot,
    /// Session registry.
    registry: Arc<RwLock<SessionRegistry>>,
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
        registry: Arc<RwLock<SessionRegistry>>,
        event_tx: Option<broadcast::Sender<StreamEvent>>,
        inbound: Arc<TokioMutex<mpsc::Receiver<InboundUserMessage>>>,
        #[allow(dead_code)] outbound: mpsc::Sender<OutboundAgentMessage>,
    ) -> Self {
        Self {
            phase: Stage1Phase::Generating,
            llm,
            model,
            deduped_slot: Arc::new(Mutex::new(None)),
            reviewed_slot: Arc::new(Mutex::new(None)),
            ranked_slot: Arc::new(Mutex::new(None)),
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
            temperature: 0.3,
            max_tokens: 65536,
            thinking: ThinkingLevel::High,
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

    fn start_generation(&mut self) {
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
            session.resolved_tools = crate::tools::strategy_generation_toolset().format_for_llm();

            let session_ptr = {
                let mut registry = self.registry.try_write().expect("registry lock");
                registry.insert(session)
            };

            // Persist.
            let storage = iskin_config::storage_path();
            {
                let guard = session_ptr.try_read().expect("session just created");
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
            let tools = Arc::new(crate::tools::strategy_generation_toolset());
            // Pass the RAW system prompt (with {TOOLS} intact) — the worker
            // guard requires {TOOLS} and run_one_step substitutes it.
            let prompt = session_ptr
                .try_read()
                .expect("available")
                .system_prompt
                .clone();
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
                    if let Some(s) = parse_strategy(&content) {
                        strategies.push(s);
                    }
                }
            }
        }
        strategies
    }
    fn start_dedup(&self, strategies: Vec<Strategy>) {
        let llm = Arc::clone(&self.llm);
        let model = self.model.clone();
        let slot = Arc::clone(&self.deduped_slot);

        let strategies_text: String = strategies
            .iter()
            .enumerate()
            .map(|(i, s)| format!("### Strategy {}\n\n{}", i + 1, s.to_markdown()))
            .collect::<Vec<_>>()
            .join("\n---\n");

        let prompt = iskin_prompts::STAGE_1_DEDUP.replace("{STRATEGIES}", &strategies_text);

        tokio::spawn(async move {
            iskin_logger::log!(iskin_logger::Level::Info, "[stage1] dedup started");
            let request = LlmRequest {
                messages: vec![
                    LlmMessage::system(&prompt),
                    LlmMessage::user("Remove duplicates. Return only unique strategies."),
                ],
                model,
                temperature: 0.2,
                max_tokens: 65536,
                thinking: ThinkingLevel::High,
                top_p: None,
                frequency_penalty: None,
                presence_penalty: None,
                stop_tokens: vec![],
                tools: None,
            };
            let deduped = match llm.call(request).await {
                Ok(response) => {
                    let text = response.text;
                    let s = parse_strategies(&text);
                    if s.is_empty() {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] dedup returned empty — keeping all originals"
                        );
                        strategies
                    } else {
                        iskin_logger::log!(
                            iskin_logger::Level::Info,
                            "[stage1] dedup: {} → {} strategies",
                            strategies.len(),
                            s.len()
                        );
                        s
                    }
                }
                Err(e) => {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[stage1] dedup LLM error: {e} — keeping all"
                    );
                    strategies
                }
            };
            *slot.lock().unwrap() = Some(deduped);
        });
    }

    // ── Phase 3: Review + Fix loop ──────────────────────────────────────

    fn start_review(&self, strategies: Vec<Strategy>) {
        let llm = Arc::clone(&self.llm);
        let model = self.model.clone();
        let slot = Arc::clone(&self.reviewed_slot);
        let count = strategies.len();

        let review_prompt = iskin_prompts::STAGE_1_REVIEW.to_string();
        let fix_prompt = iskin_prompts::STAGE_1_FIX.to_string();

        // One task per strategy, each runs 3-round review loop.
        let results_per_plan: Vec<ReviewedPlanSlot> =
            (0..count).map(|_| Arc::new(Mutex::new(None))).collect();

        for (i, strategy) in strategies.into_iter().enumerate() {
            let llm = Arc::clone(&llm);
            let model = model.clone();
            let review_prompt = review_prompt.clone();
            let fix_prompt = fix_prompt.clone();
            let result_slot = Arc::clone(&results_per_plan[i]);
            let plan_index = i + 1;

            tokio::spawn(async move {
                iskin_logger::log!(
                    iskin_logger::Level::Info,
                    "[stage1] review #{plan_index}: starting"
                );
                let mut current = strategy;

                for round in 1..=3 {
                    // Review
                    let review_system = review_prompt.replace("{STRATEGY}", &current.to_markdown());
                    let request = LlmRequest {
                        messages: vec![
                            LlmMessage::system(&review_system),
                            LlmMessage::user("Review this strategy."),
                        ],
                        model: model.clone(),
                        temperature: 0.2,
                        max_tokens: 65536,
                        thinking: ThinkingLevel::High,
                        top_p: None,
                        frequency_penalty: None,
                        presence_penalty: None,
                        stop_tokens: vec![],
                        tools: None,
                    };
                    let review: ReviewResult = match llm.call(request).await {
                        Ok(response) => {
                            let text = response.text.trim().to_string();
                            // Try to extract JSON from response.
                            let json_str = extract_json(&text);
                            match serde_json::from_str(&json_str) {
                                Ok(r) => r,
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
                            *result_slot.lock().unwrap() = Some((current, review));
                            return;
                        }
                        "destroy" => {
                            iskin_logger::log!(
                                iskin_logger::Level::Info,
                                "[stage1] review #{plan_index} round {round}: DESTROY"
                            );
                            *result_slot.lock().unwrap() = Some((current, review));
                            return;
                        }
                        "fixable" => {
                            iskin_logger::log!(
                                iskin_logger::Level::Info,
                                "[stage1] review #{plan_index} round {round}: FIXABLE ({} issues)",
                                review.issues.len()
                            );
                            if round == 3 {
                                // Last round — survive with errors.
                                *result_slot.lock().unwrap() = Some((current, review));
                                return;
                            }
                            // Fix
                            let issues_text = review.issues.join("\n- ");
                            let fix_system = fix_prompt
                                .replace("{STRATEGY}", &current.to_markdown())
                                .replace("{ISSUES}", &format!("- {}", issues_text));
                            let fix_req = LlmRequest {
                                messages: vec![
                                    LlmMessage::system(&fix_system),
                                    LlmMessage::user("Fix the issues listed above."),
                                ],
                                model: model.clone(),
                                temperature: 0.3,
                                max_tokens: 65536,
                                thinking: ThinkingLevel::High,
                                top_p: None,
                                frequency_penalty: None,
                                presence_penalty: None,
                                stop_tokens: vec![],
                                tools: None,
                            };
                            match llm.call(fix_req).await {
                                Ok(fix_response) => {
                                    if let Some(fixed) = parse_strategy(&fix_response.text) {
                                        current = fixed;
                                    } else {
                                        iskin_logger::log!(
                                            iskin_logger::Level::Warning,
                                            "[stage1] fix #{plan_index} round {round}: parse failed — keeping original"
                                        );
                                    }
                                }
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
                // If we get here (all attempts exhausted), keep current.
                *result_slot.lock().unwrap() = Some((
                    current,
                    ReviewResult {
                        verdict: "fixable".into(),
                        issues: vec!["Review loop exhausted".into()],
                    },
                ));
            });
        }

        // Collector: wait for all reviews.
        let main_slot = Arc::clone(&slot);
        tokio::spawn(async move {
            let mut reviewed: Vec<(Strategy, ReviewResult)> = Vec::new();
            for r in &results_per_plan {
                loop {
                    let done = {
                        let guard = r.lock().unwrap();
                        guard.is_some()
                    };
                    if done {
                        let mut guard = r.lock().unwrap();
                        if let Some(result) = guard.take() {
                            if result.1.verdict != "destroy" {
                                reviewed.push(result);
                            }
                        }
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            iskin_logger::log!(
                iskin_logger::Level::Info,
                "[stage1] review complete: {} survived, {} destroyed",
                reviewed.len(),
                count - reviewed.len()
            );
            *main_slot.lock().unwrap() = Some(reviewed);
        });
    }

    // ── Phase 4: Ranking ─────────────────────────────────────────────────

    fn start_ranking(&self, reviewed: Vec<(Strategy, ReviewResult)>) {
        let llm = Arc::clone(&self.llm);
        let model = self.model.clone();
        let slot = Arc::clone(&self.ranked_slot);

        let strategies_text: String = reviewed
            .iter()
            .enumerate()
            .map(|(i, (s, r))| {
                let flag = if r.verdict == "fixable" {
                    format!("\n⚠️ Reviewer notes: {}", r.issues.join("; "))
                } else {
                    String::new()
                };
                format!("### Strategy {}\n{flag}\n{}", i + 1, s.to_markdown())
            })
            .collect::<Vec<_>>()
            .join("\n---\n");

        let prompt = iskin_prompts::STAGE_1_RANK.replace("{STRATEGIES}", &strategies_text);

        tokio::spawn(async move {
            iskin_logger::log!(iskin_logger::Level::Info, "[stage1] ranking started");
            let request = LlmRequest {
                messages: vec![
                    LlmMessage::system(&prompt),
                    LlmMessage::user("Rank these strategies from best to worst. Output only JSON."),
                ],
                model,
                temperature: 0.2,
                max_tokens: 65536,
                thinking: ThinkingLevel::High,
                top_p: None,
                frequency_penalty: None,
                presence_penalty: None,
                stop_tokens: vec![],
                tools: None,
            };
            match llm.call(request).await {
                Ok(response) => {
                    let json_str = extract_json(&response.text);
                    iskin_logger::log!(iskin_logger::Level::Info, "[stage1] ranking complete");
                    *slot.lock().unwrap() = Some(json_str);
                }
                Err(e) => {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[stage1] ranking LLM error: {e}"
                    );
                    // Fallback: simple numbered list.
                    let fallback: Vec<serde_json::Value> = reviewed
                        .iter()
                        .enumerate()
                        .map(|(i, (s, r))| {
                            serde_json::json!({
                                "rank": i + 1,
                                "title": s.title,
                                "summary": s.plan.first().cloned().unwrap_or_default(),
                                "strength": "See full plan for details",
                                "flag": if r.verdict == "fixable" { serde_json::json!("Has known issues") } else { serde_json::Value::Null }
                            })
                        })
                        .collect();
                    *slot.lock().unwrap() = Some(serde_json::to_string_pretty(&fallback).unwrap());
                }
            }
        });
    }

    // ── Phase 5: Dialogue ────────────────────────────────────────────────

    fn spawn_dialogue_session(&mut self, ranked_json: &str) {
        let id = SessionId("stage1_dialogue".to_string());

        // Build ranked strategies summary for the prompt.
        let strategies_display = match serde_json::from_str::<Vec<RankedEntry>>(ranked_json) {
            Ok(entries) => entries
                .iter()
                .map(|e| {
                    format!(
                        "#{}: **{}**\nSummary: {}\nStrength: {}{}\n",
                        e.rank,
                        e.title,
                        e.summary,
                        e.strength,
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

        let session_ptr = {
            let mut registry = self.registry.try_write().expect("registry lock");
            registry.insert(session)
        };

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
            let guard = session_ptr
                .try_read()
                .expect("session just created, not locked");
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

    fn spawn_dialogue_worker(
        &self,
        session_ptr: Arc<RwLock<Session>>,
        advance_signal: Arc<Mutex<Option<StageResult>>>,
    ) {
        // We need a fresh LlmCaller for the worker.
        // Since Arc<dyn LlmCaller> is Clone, we can clone it.
        let llm = Arc::clone(&self.llm);
        let tools = Arc::new(crate::tools::stage1_dialogue_toolset());

        let prompt = {
            let session = session_ptr.try_read().expect("session available");
            session.system_prompt.clone()
        };

        let on_tool: Arc<dyn Fn(&str) + Send + Sync> = Arc::new({
            let advance = advance_signal;
            move |name| {
                if name == "advance_from_1_to_next_stage" {
                    *advance.lock().unwrap() = Some(StageResult::Advance(2));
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
fn extract_json(text: &str) -> String {
    let text = text.trim();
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
        if let Some(end) = end {
            return rest[..=end].to_string();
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
            .expect("advance_signal poisoned")
            .take()
        {
            return result;
        }

        match self.phase {
            Stage1Phase::Generating => {
                // Guard: spawn only once.
                if !self.generation_started {
                    self.generation_started = true;
                    self.start_generation();
                    return StageResult::Running;
                }
                // Check if all 3 sessions completed.
                let done: [bool; 3] = [
                    self.stream_done[0].load(Ordering::SeqCst),
                    self.stream_done[1].load(Ordering::SeqCst),
                    self.stream_done[2].load(Ordering::SeqCst),
                ];
                let all_done = done.iter().all(|done| *done);

                // tick() is a busy loop -- log progress only when the
                // completion state changes, otherwise it spams the log.
                if !all_done && done != self.generation_progress_logged {
                    self.generation_progress_logged = done;
                    let waiting: Vec<&str> = STREAM_NAMES
                        .iter()
                        .zip(done.iter())
                        .filter(|(_, done)| !**done)
                        .map(|(name, _)| *name)
                        .collect();
                    iskin_logger::log!(
                        iskin_logger::Level::Info,
                        "[stage1] generation progress: {}/3 complete; waiting for: {}",
                        done.iter().filter(|done| **done).count(),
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
                        let fallback = r#"[{"rank":1,"title":"No strategies found","summary":"The LLM was unable to generate any strategies.","strength":"N/A","flag":"All three streams returned empty"}]"#;
                        self.spawn_dialogue_session(fallback);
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
                let done = {
                    let guard = self.deduped_slot.lock().unwrap();
                    guard.is_some()
                };
                if done {
                    let deduped = self.deduped_slot.lock().unwrap().take().unwrap();
                    if deduped.is_empty() {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] dedup returned empty"
                        );
                        let fallback = r#"[{"rank":1,"title":"Deduplication failed","summary":"All strategies were eliminated during dedup.","strength":"N/A","flag":"Dedup returned empty"}]"#;
                        self.spawn_dialogue_session(fallback);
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
                let done = {
                    let guard = self.reviewed_slot.lock().unwrap();
                    guard.is_some()
                };
                if done {
                    let reviewed = self.reviewed_slot.lock().unwrap().take().unwrap();
                    if reviewed.is_empty() {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] all strategies destroyed during review"
                        );
                        let fallback = r#"[{"rank":1,"title":"All strategies rejected","summary":"All strategies were found to be fundamentally flawed during review.","strength":"N/A","flag":"All strategies destroyed during review"}]"#;
                        self.spawn_dialogue_session(fallback);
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
                let done = {
                    let guard = self.ranked_slot.lock().unwrap();
                    guard.is_some()
                };
                if done {
                    let ranked_json = self.ranked_slot.lock().unwrap().take().unwrap();
                    iskin_logger::log!(
                        iskin_logger::Level::Info,
                        "[stage1] ranking phase complete"
                    );
                    self.spawn_dialogue_session(&ranked_json);
                    self.phase = Stage1Phase::Dialoguing;
                }
            }

            Stage1Phase::Dialoguing => {
                // Same pattern as Stage 0 dialogue.
                let session_ptr = match self.registry.try_read() {
                    Ok(registry) => {
                        let sid = self
                            .dialogue_session_id
                            .as_ref()
                            .expect("dialogue_session_id set");
                        registry.get(sid)
                    }
                    Err(_) => return StageResult::Running,
                };

                let Some(session_ptr) = session_ptr else {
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
                            let rs = session.run_state.try_lock().expect("run_state");
                            !rs.is_running
                        };
                        if should_spawn {
                            self.spawn_dialogue_worker(
                                session_ptr,
                                Arc::clone(&self.advance_signal),
                            );
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => {
                        let should_spawn = {
                            let session = session_ptr.read().await;
                            let rs = session.run_state.try_lock().expect("run_state");
                            !rs.is_running && !rs.pending_messages.is_empty()
                        };
                        if should_spawn {
                            self.spawn_dialogue_worker(
                                session_ptr,
                                Arc::clone(&self.advance_signal),
                            );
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

    const VALID_STRATEGY: &str = "# Fix the build\n\n## Plan\n\n1. Add a missing import\n2. Recompile\n\n## Pros\n\n- Small change\n- Low risk\n\n## Cons\n\n- Only fixes symptom\n";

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
        assert!(parse_strategy("").is_none());
        assert!(parse_strategy("   \n  ").is_none());
    }

    #[test]
    fn parse_strategy_missing_title() {
        let text = "## Plan\n\n1. Step\n\n## Pros\n\n- P\n\n## Cons\n\n- C\n";
        assert!(parse_strategy(text).is_none());
    }

    #[test]
    fn parse_strategy_missing_plan() {
        let text = "# Title\n\n## Pros\n\n- P\n\n## Cons\n\n- C\n";
        assert!(parse_strategy(text).is_none());
    }

    #[test]
    fn parse_strategy_plan_without_numbers() {
        let text =
            "# Title\n\n## Plan\n\njust prose no numbers\n\n## Pros\n\n- P\n\n## Cons\n\n- C\n";
        assert!(parse_strategy(text).is_none());
    }

    #[test]
    fn parse_strategy_empty_pros_or_cons() {
        let no_pros = "# T\n\n## Plan\n\n1. Step\n\n## Pros\n\n\n## Cons\n\n- C\n";
        assert!(parse_strategy(no_pros).is_none());
        let no_cons = "# T\n\n## Plan\n\n1. Step\n\n## Pros\n\n- P\n\n## Cons\n\n\n";
        assert!(parse_strategy(no_cons).is_none());
    }

    #[test]
    fn parse_strategy_none_identified_counts() {
        let text = "# T\n\n## Plan\n\n1. Step\n\n## Pros\n\n- none identified\n\n## Cons\n\n- none identified\n";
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
    fn extract_section_grabs_until_next_heading() {
        let md = "## Plan\n\n1. A\n2. B\n\n## Pros\n\n- P\n";
        let section = extract_section(md, "## Plan").expect("section");
        assert!(section.contains("1. A"));
        assert!(section.contains("2. B"));
        assert!(!section.contains("## Pros"));
    }

    #[test]
    fn extract_json_handles_fences_and_bare() {
        assert_eq!(extract_json("```json\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(extract_json("prefix {\"a\":1} suffix"), "{\"a\":1}");
        assert_eq!(extract_json("[1,2,3]"), "[1,2,3]");
    }

    #[test]
    fn strategy_roundtrip_markdown() {
        let s = parse_strategy(VALID_STRATEGY).unwrap();
        let md = s.to_markdown();
        let s2 = parse_strategy(&md).expect("roundtrip should parse");
        assert_eq!(s.title, s2.title);
        assert_eq!(s.plan, s2.plan);
    }
}
