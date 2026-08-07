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
    /// Plan from Stage 0.
    plan_md: String,
    /// Shared slot: generated strategies.
    strategies_slot: StrategySlot,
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
    /// Whether dialogue session is set up.
    dialogue_spawned: bool,
    /// Whether generation has been launched (prevent double-spawn).
    generation_started: bool,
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
        let plan_md = Self::load_plan_md();
        Self {
            phase: Stage1Phase::Generating,
            llm,
            model,
            plan_md,
            strategies_slot: Arc::new(Mutex::new(None)),
            deduped_slot: Arc::new(Mutex::new(None)),
            reviewed_slot: Arc::new(Mutex::new(None)),
            ranked_slot: Arc::new(Mutex::new(None)),
            registry,
            event_tx,
            inbound,
            outbound,
            advance_signal: Arc::new(Mutex::new(None)),
            dialogue_spawned: false,
            generation_started: false,
            dialogue_session_id: None,
        }
    }

    /// Load plan.md from Stage 0 output.
    fn load_plan_md() -> String {
        let path = iskin_config::storage_path()
            .join("state")
            .join("plan")
            .join("stage_0")
            .join("plan.md");
        std::fs::read_to_string(&path).unwrap_or_else(|_| {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage1] plan.md not found at {}",
                path.display()
            );
            String::from("No plan was provided from Stage 0.")
        })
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

    fn start_generation(&self) {
        let llm = Arc::clone(&self.llm);
        let model = self.model.clone();
        let plan_md = self.plan_md.clone();
        let slot = Arc::clone(&self.strategies_slot);

        let strategy_prompt = iskin_prompts::STAGE_1_STRATEGY.to_string();

        let directives = [
            (
                "Minimal Fix",
                "Find 1-3 solutions with the **smallest possible change**. Minimize code delta, risk, and side effects.",
            ),
            (
                "Balanced",
                "Find 1-3 **reasonable solutions** that balance effort and quality. Pragmatic, well-scoped.",
            ),
            (
                "Deep Fix",
                "Find 1-3 solutions that address the **root cause**, not just the symptom. Consider refactoring, architectural changes, or systemic improvements.",
            ),
        ];

        let slots: Vec<Arc<Mutex<Option<Vec<Strategy>>>>> =
            (0..3).map(|_| Arc::new(Mutex::new(None))).collect();

        let dirs = ["minimal_fix", "balanced", "deep_fix"];

        for (i, (name, directive)) in directives.iter().enumerate() {
            let llm = Arc::clone(&llm);
            let model = model.clone();
            let plan = plan_md.clone();
            let prompt = strategy_prompt.clone();
            let dir = directive.to_string();
            let stream_slot = Arc::clone(&slots[i]);
            let stream_name = name.to_string();
            let variant_dir = dirs[i].to_string();

            tokio::spawn(async move {
                iskin_logger::log!(
                    iskin_logger::Level::Info,
                    "[stage1] strategy stream '{stream_name}' started"
                );
                let system = prompt.replace("{GOAL_DIRECTIVE}", &dir);
                let mut strategies: Vec<Strategy> = Vec::new();
                let mut attempts = 0;
                while attempts < 20 {
                    attempts += 1;
                    let request = LlmRequest {
                        messages: vec![
                            LlmMessage::system(&system),
                            LlmMessage::user(format!(
                                "Requirements:\n\n{plan}\n\nGenerate strategy (attempt {attempts}/20):",
                            )),
                        ],
                        model: model.clone(),
                        temperature: 0.4,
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
                            let text = response.text.trim().to_string();
                            if text.is_empty() {
                                iskin_logger::log!(
                                    iskin_logger::Level::Info,
                                    "[stage1] '{stream_name}': empty (no viable strategies)"
                                );
                                break;
                            }
                            strategies = parse_strategies(&text);
                            if !strategies.is_empty() {
                                iskin_logger::log!(
                                    iskin_logger::Level::Info,
                                    "[stage1] '{stream_name}': {} strategies generated (attempt {attempts})",
                                    strategies.len()
                                );
                                // Persist to disk immediately.
                                let base = iskin_config::storage_path()
                                    .join("state")
                                    .join("plan")
                                    .join("stage_1")
                                    .join("0_base_variants")
                                    .join(&variant_dir);
                                if let Err(e) = std::fs::create_dir_all(&base) {
                                    iskin_logger::log!(
                                        iskin_logger::Level::Warning,
                                        "[stage1] '{stream_name}': cannot create dir {}: {e}",
                                        base.display()
                                    );
                                } else {
                                    let md = strategies
                                        .iter()
                                        .map(|s| s.to_markdown())
                                        .collect::<Vec<_>>()
                                        .join("\n---\n");
                                    if let Err(e) = std::fs::write(base.join("plan.md"), &md) {
                                        iskin_logger::log!(
                                            iskin_logger::Level::Warning,
                                            "[stage1] '{stream_name}': cannot write plan.md: {e}"
                                        );
                                    }
                                }
                                break;
                            }
                            iskin_logger::log!(
                                iskin_logger::Level::Debug,
                                "[stage1] '{stream_name}': parse failed, retry {attempts}/20"
                            );
                        }
                        Err(e) => {
                            iskin_logger::log!(
                                iskin_logger::Level::Warning,
                                "[stage1] '{stream_name}': LLM error (attempt {attempts}): {e}"
                            );
                        }
                    }
                }
                let mut guard = stream_slot.lock().unwrap();
                *guard = Some(strategies);
            });
        }

        // Collector task: wait for all 3, merge, write to main slot.
        let main_slot = Arc::clone(&slot);
        tokio::spawn(async move {
            let mut all: Vec<Strategy> = Vec::new();
            for s in &slots {
                loop {
                    let done = {
                        let guard = s.lock().unwrap();
                        guard.is_some()
                    };
                    if done {
                        let mut guard = s.lock().unwrap();
                        if let Some(strategies) = guard.take() {
                            all.extend(strategies);
                        }
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            iskin_logger::log!(
                iskin_logger::Level::Info,
                "[stage1] generation complete: {} total strategies from 3 streams",
                all.len()
            );
            *main_slot.lock().unwrap() = Some(all);
        });
    }

    // ── Phase 2: Dedup ──────────────────────────────────────────────────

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
        self.dialogue_spawned = true;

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
            session.resolved_system_prompt()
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
                let done = { self.strategies_slot.lock().unwrap().is_some() };
                if done {
                    let strategies = self.strategies_slot.lock().unwrap().take().unwrap();
                    if strategies.is_empty() {
                        iskin_logger::log!(
                            iskin_logger::Level::Warning,
                            "[stage1] no strategies generated — advancing to dialogue with empty list"
                        );
                        // Go directly to dialogue.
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
