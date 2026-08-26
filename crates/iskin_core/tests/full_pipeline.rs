//! Integration test: full pipeline Stage 0 → Stage 5 with a scripted mock LLM.
//!
//! Drives the [`StageMachine`] through all six stages in-process, using a
//! content-aware mock [`LlmCaller`] that returns the right terminal tool call
//! (and writes the files each stage's completion tool validates) for every
//! session, plus a canned `{"verdict":"ok"}` for Stage 1's direct
//! dedup/review/rank calls. Verifies the pipeline advances 1→2→3→4→5→6 and
//! that the stage-to-stage file handoffs land on disk.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_crate_dependencies,
    clippy::print_stderr,
    clippy::print_stdout
)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iskin_core::stage_machine::{Stage, StageMachine, StageResult};
use iskin_core::stages::{Stage0, Stage1, Stage2, Stage3, Stage4, Stage5};
use iskin_session::{MessageVariant, SessionId, SessionRegistry};
use iskin_types::traits::{
    IskinError, LlmCaller, LlmRequest, LlmResponse, LlmRole, ToolCall, ToolCallFunction,
};

/// A valid strategy document (Stage 1 generation).
const STRATEGY_MD: &str = "# Minimal fix\n\n## Plan\n\n### 1. Apply the smallest change\n\n## Pros\n\n- Low risk\n\n## Cons\n\n- May not fully solve the issue\n";

/// A valid Stage 2 plan index (2 items: a3k, bf7).
const PLAN_MD: &str = "# Test plan\n\n## Items\n\n| ID | Description | File |\n|----|-------------|------|\n| a3k | First item | a3k.md |\n| bf7 | Second item | bf7.md |\n";

/// Per-item file content.
const ITEM_MD: &str = "# Item\n\nDo the thing.\n";

/// Verdict file content (Stage 3).
const VERDICT_JSON: &str =
    r#"{"item_id":"a3k","verdict":"ok","split_suggested":false,"issues":[],"suggested_fix":""}"#;

/// Impl result file content (Stage 4).
const RESULT_JSON: &str = r#"{"status":"done","summary":"done"}"#;

/// Master report with one finding (Stage 5 — exercises the fix phase).
const MASTER_REPORT_JSON: &str = r#"{"findings":[{"id":"f1","file":"README.md","line":null,"severity":"minor","type":"unused_variable","description":"dummy finding","suggested_fix":"remove it"}]}"#;

static CALL_ID: AtomicU64 = AtomicU64::new(0);

fn next_id() -> String {
    format!("call_{}", CALL_ID.fetch_add(1, Ordering::Relaxed))
}

fn tool_call(name: &str, args: &str) -> ToolCall {
    ToolCall {
        id: next_id(),
        call_type: "function".to_string(),
        function: ToolCallFunction {
            name: name.to_string(),
            arguments: args.to_string(),
        },
    }
}

fn write_call(path: &Path, content: &str) -> ToolCall {
    let args = serde_json::json!({
        "path": path.to_string_lossy(),
        "content": content,
        "overwrite": true
    });
    tool_call("write", &args.to_string())
}

/// The mock LLM. Content-aware: inspects the request's tools (or lack
/// thereof) to decide what to return, so parallel sessions resolve correctly
/// regardless of their completion order.
struct ScriptedLlm {
    storage: PathBuf,
}

impl ScriptedLlm {
    /// Extract the `review_N` index from a Stage 5 review prompt.
    fn report_index(system: &str) -> usize {
        system
            .find("review_")
            .and_then(|pos| {
                let digits: String = system[pos + "review_".len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                digits.parse().ok()
            })
            .unwrap_or(0)
    }

    fn tool_names(tools: &[serde_json::Value]) -> Vec<String> {
        tools
            .iter()
            .filter_map(|t| t.get("function")?.get("name")?.as_str().map(str::to_string))
            .collect()
    }
}

#[async_trait::async_trait]
impl LlmCaller for ScriptedLlm {
    async fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
        let system = request
            .messages
            .iter()
            .find(|m| m.role == LlmRole::System)
            .map(|m| m.content.clone())
            .unwrap_or_default();

        // Direct calls (no tools) → Stage 1's dedup/review/rank. A single
        // canned "ok" review verdict works for all three: dedup keeps
        // originals (no parseable strategies), review accepts, rank falls
        // back to the default score.
        let Some(tools) = request.tools else {
            return Ok(LlmResponse {
                text: r#"{"verdict":"ok","issues":[]}"#.to_string(),
                thinking: None,
                tool_calls: vec![],
            });
        };

        let names = Self::tool_names(&tools);
        let has = |n: &str| names.iter().any(|x| x == n);
        let mut calls = vec![];

        if has("strategy_generation_complete") {
            let dir_name = if system.contains("minimal_fix") {
                "minimal_fix"
            } else if system.contains("balanced") {
                "balanced"
            } else {
                "deep_fix"
            };
            let plan = self
                .storage
                .join("state/plan/stage_1/0_base_variants")
                .join(dir_name)
                .join("plan_1.md");
            calls.push(write_call(&plan, STRATEGY_MD));
            calls.push(tool_call("strategy_generation_complete", "{}"));
        } else if has("expand_complete") {
            let dir = self.storage.join("state/plan/stage_2");
            calls.push(write_call(&dir.join("plan.md"), PLAN_MD));
            calls.push(write_call(&dir.join("a3k.md"), ITEM_MD));
            calls.push(write_call(&dir.join("bf7.md"), ITEM_MD));
            calls.push(tool_call("expand_complete", "{}"));
        } else if has("concretize_complete") {
            calls.push(tool_call("concretize_complete", "{}"));
        } else if has("review_complete") {
            let path = self
                .storage
                .join("state/plan/stage_2")
                .join("plan.review.json");
            calls.push(write_call(&path, r#"{"verdict":"ok","issues":[]}"#));
            calls.push(tool_call("review_complete", "{}"));
        } else if has("fix_complete") {
            calls.push(tool_call("fix_complete", "{}"));
        } else if has("verification_complete") {
            calls.push(tool_call("verification_complete", "{}"));
        } else if has("implementation_complete") {
            calls.push(tool_call("implementation_complete", "{}"));
        } else if has("cleanup_review_complete") {
            let report = self
                .storage
                .join("state/plan/stage_5/reports")
                .join(format!("review_{}.json", Self::report_index(&system)));
            calls.push(write_call(&report, r#"{"findings":[]}"#));
            calls.push(tool_call("cleanup_review_complete", "{}"));
        } else if has("cleanup_merge_complete") {
            calls.push(tool_call("cleanup_merge_complete", "{}"));
        } else if has("cleanup_fix_complete") {
            calls.push(tool_call("cleanup_fix_complete", "{}"));
        } else if has("advance_from_0_to_next_stage") {
            let plan = self.storage.join("state/plan/stage_0/plan.md");
            calls.push(write_call(&plan, "# Plan\n\nConversation plan.\n"));
            calls.push(tool_call("advance_from_0_to_next_stage", "{}"));
        } else if has("advance_from_1_to_next_stage") {
            let plan = self.storage.join("state/plan/stage_1/plan.md");
            calls.push(write_call(&plan, "# Selected plan\n\nChosen strategy.\n"));
            calls.push(tool_call("advance_from_1_to_next_stage", "{}"));
        } else if has("advance_from_2_to_next_stage") {
            calls.push(tool_call("advance_from_2_to_next_stage", "{}"));
        } else if has("advance_from_3_to_next_stage") {
            calls.push(tool_call("advance_from_3_to_next_stage", "{}"));
        } else if has("advance_from_4_to_next_stage") {
            calls.push(tool_call("advance_from_4_to_next_stage", "{}"));
        } else if has("advance_from_5_to_next_stage") {
            calls.push(tool_call("advance_from_5_to_next_stage", "{}"));
        }

        Ok(LlmResponse {
            text: String::new(),
            thinking: None,
            tool_calls: calls,
        })
    }
}

async fn tick(machine: &mut StageMachine) -> StageResult {
    match machine {
        StageMachine::Stage0(s) => s.tick().await,
        StageMachine::Stage1(s) => s.tick().await,
        StageMachine::Stage2(s) => s.tick().await,
        StageMachine::Stage3(s) => s.tick().await,
        StageMachine::Stage4(s) => s.tick().await,
        StageMachine::Stage5(s) => s.tick().await,
        StageMachine::Done => StageResult::Running,
    }
}

fn advance_to(
    n: u8,
    llm: &Arc<dyn LlmCaller + Send + Sync>,
    model: &str,
    registry: &Arc<SessionRegistry>,
) -> StageMachine {
    match n {
        1 => StageMachine::Stage1(Stage1::new(
            Arc::clone(llm),
            model.to_string(),
            Arc::clone(registry),
            None,
        )),
        2 => StageMachine::Stage2(Stage2::new(Arc::clone(llm), Arc::clone(registry), None)),
        3 => StageMachine::Stage3(Stage3::new(Arc::clone(llm), Arc::clone(registry), None)),
        4 => StageMachine::Stage4(Stage4::new(Arc::clone(llm), Arc::clone(registry), None)),
        5 => StageMachine::Stage5(Stage5::new(Arc::clone(llm), Arc::clone(registry), None)),
        _ => StageMachine::Done,
    }
}

/// The user-review dialogue session id for the current stage (Stage 4's
/// orchestrator advances itself once all items are resolved).
fn current_dialogue(machine: &StageMachine) -> Option<&'static str> {
    match machine {
        StageMachine::Stage0(_) => Some("stage0_dialogue"),
        StageMachine::Stage1(_) => Some("stage1_dialogue"),
        StageMachine::Stage2(_) => Some("stage2_dialogue"),
        StageMachine::Stage3(_) => Some("stage3_dialogue"),
        StageMachine::Stage4(_) => None,
        StageMachine::Stage5(_) => Some("stage5_dialogue"),
        StageMachine::Done => None,
    }
}

/// If the stage's dialogue session exists and is idle, wake it with a
/// "proceed" message (once).
async fn try_drive_dialogue(registry: &SessionRegistry, id: &str, driven: &mut HashSet<String>) {
    if driven.contains(id) {
        return;
    }
    if let Some(ptr) = registry.get(&SessionId(id.to_string())) {
        if !ptr.read().await.is_running() {
            driven.insert(id.to_string());
            ptr.read().await.send_message(MessageVariant::User {
                text: "Proceed to the next stage.".to_string(),
            });
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_pipeline_all_six_stages() {
    // ── Isolated storage + workspace ────────────────────────────────
    let temp = tempfile::TempDir::new().expect("tempdir");
    let storage = temp.path().join("storage");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&storage).expect("create storage");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    iskin_config::set_storage_path(storage.clone());
    iskin_config::set_workspace_path(workspace.clone());

    // Pre-create files that later stages read but do NOT wipe. Stage 2's
    // plan is 2 items (a3k, bf7) plus the 3 mandatory steps (tst, rev, fix).
    let item_ids = ["a3k", "bf7", "tst", "rev", "fix"];

    let verdict_dir = storage.join("state/plan/stage_3/verification");
    std::fs::create_dir_all(&verdict_dir).expect("create verdict dir");
    for id in item_ids {
        std::fs::write(verdict_dir.join(format!("{id}.json")), VERDICT_JSON)
            .unwrap_or_else(|e| panic!("write verdict {id}: {e}"));
    }

    let results_dir = storage.join("state/plan/stage_4/results");
    std::fs::create_dir_all(&results_dir).expect("create results dir");
    for id in item_ids {
        std::fs::write(results_dir.join(format!("{id}.json")), RESULT_JSON)
            .unwrap_or_else(|e| panic!("write result {id}: {e}"));
    }

    let stage5 = storage.join("state/plan/stage_5");
    std::fs::create_dir_all(&stage5).expect("create stage_5 dir");
    std::fs::write(stage5.join("master_report.json"), MASTER_REPORT_JSON)
        .expect("write master report");

    // ── Mock LLM + registry ─────────────────────────────────────────
    let llm: Arc<dyn LlmCaller + Send + Sync> = Arc::new(ScriptedLlm {
        storage: storage.clone(),
    });
    let registry = Arc::new(SessionRegistry::new());
    let model = "test-model";

    let mut machine = StageMachine::Stage0(Stage0::new(
        iskin_prompts::STAGE_0_DIALOGUE_PROMPT.to_string(),
        Arc::clone(&registry),
        None,
        Arc::clone(&llm),
    ));

    // ── Drive the pipeline ──────────────────────────────────────────
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut visited: Vec<u8> = Vec::new();
    let mut driven: HashSet<String> = HashSet::new();

    loop {
        assert!(
            Instant::now() < deadline,
            "pipeline timed out; visited stages so far: {visited:?}"
        );

        if let Some(id) = current_dialogue(&machine) {
            try_drive_dialogue(&registry, id, &mut driven).await;
        }

        match tick(&mut machine).await {
            StageResult::Running => tokio::task::yield_now().await,
            StageResult::Advance(n) => {
                visited.push(n);
                machine = advance_to(n, &llm, model, &registry);
            }
        }

        if matches!(machine, StageMachine::Done) {
            break;
        }
    }

    // ── Assert stage transitions ────────────────────────────────────
    assert_eq!(
        visited,
        vec![1, 2, 3, 4, 5, 6],
        "pipeline must advance 1→2→3→4→5→6"
    );

    // ── Assert the file handoffs landed ─────────────────────────────
    let plan = |stage: &str, file: &str| storage.join("state/plan").join(stage).join(file);

    // Stage 1: three generated strategy variants.
    for dir in ["minimal_fix", "balanced", "deep_fix"] {
        assert!(
            plan("stage_1", &format!("0_base_variants/{dir}/plan_1.md")).exists(),
            "stage_1 strategy {dir} missing"
        );
    }

    // Stage 2: plan index + item files + review sidecar.
    assert!(
        plan("stage_2", "plan.md").exists(),
        "stage_2 plan.md missing"
    );
    assert!(plan("stage_2", "a3k.md").exists(), "stage_2 a3k.md missing");
    assert!(plan("stage_2", "bf7.md").exists(), "stage_2 bf7.md missing");

    // Stage 3: verified plan copied from Stage 2.
    assert!(
        plan("stage_3", "plan.md").exists(),
        "stage_3 plan.md missing"
    );
    assert!(plan("stage_3", "a3k.md").exists(), "stage_3 a3k.md missing");

    // Stage 4: status-tracked plan + copied items.
    assert!(
        plan("stage_4", "plan.md").exists(),
        "stage_4 plan.md missing"
    );
    let stage4_plan =
        std::fs::read_to_string(plan("stage_4", "plan.md")).expect("read stage_4 plan");
    assert!(
        stage4_plan.contains("✅ done"),
        "stage_4 plan should mark items done:\n{stage4_plan}"
    );

    // Stage 5: review reports + master report.
    assert!(
        plan("stage_5", "master_report.json").exists(),
        "stage_5 master_report.json missing"
    );
    let reports_dir = plan("stage_5", "reports");
    let report_count = std::fs::read_dir(&reports_dir)
        .map(|rd| rd.filter_map(|e| e.ok()).count())
        .unwrap_or(0);
    assert!(report_count > 0, "stage_5 review reports missing");

    eprintln!("full_pipeline: PASSED — visited stages {visited:?}, {report_count} review reports");
}
