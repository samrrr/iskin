//! Stage 3 — Final Plan Verification.
//!
//! Copies the Stage 2 plan into `stage_3/` (the verified plan), verifies each
//! item against the codebase, then opens a user-review dialogue. On acceptance
//! it advances to Stage 4, which consumes the `stage_3/` plan.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use iskin_config;
use iskin_logger::ExpectLog;
use iskin_session::{
    persist_session_to_disk, Session, SessionId, SessionKind, SessionMode, SessionRegistry,
};
use iskin_types::stream::{SessionState, StreamEvent};
use tokio::sync::broadcast;

use super::plan;
use crate::stage_machine::{Stage, StageResult};
use iskin_types::traits::LlmCaller;

/// The verified plan directory (`plan.md` + item files) — Stage 4's input.
fn verified_dir() -> std::path::PathBuf {
    plan::stage3_dir()
}

/// Directory of per-item verification verdicts.
fn verification_dir() -> std::path::PathBuf {
    verified_dir().join("verification")
}

/// Copy the Stage 2 plan into the verified-plan directory. Makes `stage_3/`
/// a self-contained handoff for Stage 4.
fn copy_verified_plan() -> Result<(), String> {
    let src = plan::stage2_dir();
    let dst = plan::stage3_dir();
    let parsed = plan::parse_plan(&src)?;
    std::fs::create_dir_all(&dst).map_err(|e| format!("cannot create {}: {e}", dst.display()))?;
    std::fs::copy(src.join("plan.md"), dst.join("plan.md"))
        .map_err(|e| format!("cannot copy plan.md: {e}"))?;
    for item in &parsed.items {
        std::fs::copy(src.join(&item.file), dst.join(&item.file))
            .map_err(|e| format!("cannot copy {}: {e}", item.file))?;
    }
    Ok(())
}

/// List item IDs from the plan directory: every `*.md` except `plan.md`.
fn list_items(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if name == "plan.md" {
                return None;
            }
            name.strip_suffix(".md").map(str::to_string)
        })
        .collect();
    items.sort();
    items
}

/// Validate a written verdict file: it must exist and parse to the expected
/// shape (`verdict` ∈ ok|needs_changes|impossible).
fn validate_verdict_file(path: &Path) -> Result<(), String> {
    let content = std::fs::read_to_string(path).map_err(|e| {
        format!(
            "verdict file {} missing — write it first: {e}",
            path.display()
        )
    })?;
    let json: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| format!("verdict file {} is not valid JSON: {e}", path.display()))?;
    let verdict = json
        .get("verdict")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "verdict file must have a string \"verdict\" field".to_string())?;
    if !matches!(verdict, "ok" | "needs_changes" | "impossible") {
        return Err(format!(
            "verdict must be ok|needs_changes|impossible, got \"{verdict}\""
        ));
    }
    Ok(())
}

/// Stage 3: verify the plan against the code.
pub struct Stage3 {
    llm: Arc<dyn LlmCaller + Send + Sync>,
    registry: Arc<SessionRegistry>,
    event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// The verified plan has been copied from Stage 2.
    plan_copied: bool,
    /// Verification sessions have been spawned.
    verify_spawned: bool,
    /// Dialogue session has been spawned.
    dialogue_spawned: bool,
    /// Countdown of outstanding verification sessions.
    verify_remaining: Arc<AtomicUsize>,
    /// The dialogue session's `on_complete` writes `Advance(4)` here.
    advance_signal: Arc<Mutex<Option<StageResult>>>,
}

impl Stage3 {
    pub fn new(
        llm: Arc<dyn LlmCaller + Send + Sync>,
        registry: Arc<SessionRegistry>,
        event_tx: Option<broadcast::Sender<StreamEvent>>,
    ) -> Self {
        Self {
            llm,
            registry,
            event_tx,
            plan_copied: false,
            verify_spawned: false,
            dialogue_spawned: false,
            verify_remaining: Arc::new(AtomicUsize::new(0)),
            advance_signal: Arc::new(Mutex::new(None)),
        }
    }

    /// Spawn one verification session per plan item. Returns `false` (and does
    /// nothing) when the plan directory has no items yet — the caller retries.
    async fn spawn_verification(&mut self) -> bool {
        let dir = verified_dir();
        let items = list_items(&dir);
        if items.is_empty() {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage3] no plan items found in {} — waiting for verified plan",
                dir.display()
            );
            return false;
        }

        let vdir = verification_dir();
        if let Err(e) = std::fs::create_dir_all(&vdir) {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage3] cannot create verification dir {}: {e}",
                vdir.display()
            );
        }

        self.verify_remaining.store(items.len(), Ordering::SeqCst);

        for item_id in items {
            let llm = Arc::clone(&self.llm);
            let registry = Arc::clone(&self.registry);
            let event_tx = self.event_tx.clone();
            let remaining = Arc::clone(&self.verify_remaining);

            let item_path = dir.join(format!("{item_id}.md"));
            let verdict_path = vdir.join(format!("{item_id}.json"));

            let system_prompt = iskin_prompts::STAGE_3_VERIFY
                .replace("{item_file}", &item_path.display().to_string())
                .replace("{verdict_file}", &verdict_path.display().to_string());

            let validate = Box::new(move || validate_verdict_file(&verdict_path));
            let tools = Arc::new(crate::tools::verification_toolset(validate));

            let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                remaining.fetch_sub(1, Ordering::SeqCst);
            });

            let sid = SessionId(format!("stage3_verify_{item_id}"));
            let mut session = Session::new(
                sid.clone(),
                SessionKind::new(SessionKind::IMPLEMENTATION),
                SessionState::Running,
                SessionMode::Internal,
            )
            .with_runtime(llm, Arc::clone(&tools), on_complete, None);
            session.system_prompt = system_prompt;
            session.resolved_tools = tools.format_for_llm();

            let session_ptr = registry.insert(session);

            // Persist immediately so list_sessions() can find it on disk.
            let storage = iskin_config::storage_path();
            {
                let guard = session_ptr.read().await;
                if let Err(e) = persist_session_to_disk(&guard, storage) {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[stage3] failed to persist verification session: {e}"
                    );
                }
            }

            if let Some(ref tx) = event_tx {
                let _ = tx.send(StreamEvent::StreamCreated {
                    stream_id: sid.0.clone(),
                    label: format!("Verify: {item_id}"),
                    stream_type: "verification".to_string(),
                    state: SessionState::Running,
                });
            }

            iskin_logger::log!(
                iskin_logger::Level::Info,
                "[stage3] verification session '{item_id}' started"
            );
        }

        true
    }

    /// Spawn the user-review dialogue session. Its `on_complete` advances to
    /// Stage 4 when `advance_from_3_to_next_stage` fires.
    async fn spawn_dialogue(&mut self) {
        let llm = Arc::clone(&self.llm);
        let registry = Arc::clone(&self.registry);
        let event_tx = self.event_tx.clone();
        let advance = Arc::clone(&self.advance_signal);

        let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            *advance.lock().expect_log("advance_signal poisoned") = Some(StageResult::Advance(4));
        });

        let tools = Arc::new(crate::tools::stage3_dialogue_toolset());

        let id = SessionId("stage3_dialogue".to_string());
        let mut session = Session::new(
            id.clone(),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Idle,
            SessionMode::Dialogue,
        )
        .with_runtime(llm, Arc::clone(&tools), on_complete, None);
        session.system_prompt = iskin_prompts::STAGE_3_DIALOGUE
            .replace("{PLAN_DIR}", &verified_dir().display().to_string());
        session.resolved_tools = tools.format_for_llm();

        let session_ptr = registry.insert(session);

        let storage = iskin_config::storage_path();
        {
            let guard = session_ptr.read().await;
            if let Err(e) = persist_session_to_disk(&guard, storage) {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage3] failed to persist dialogue session: {e}"
                );
            }
        }

        if let Some(ref tx) = event_tx {
            let _ = tx.send(StreamEvent::StreamCreated {
                stream_id: id.0.clone(),
                label: "Verification review".to_string(),
                stream_type: "dialogue".to_string(),
                state: SessionState::Idle,
            });
        }

        iskin_logger::log!(
            iskin_logger::Level::Info,
            "[stage3] dialogue session started"
        );
    }
}

impl Stage for Stage3 {
    async fn tick(&mut self) -> StageResult {
        // The dialogue session signalled completion (user approved).
        if let Some(result) = self
            .advance_signal
            .lock()
            .expect_log("advance_signal poisoned")
            .take()
        {
            return result;
        }

        // Copy the Stage 2 plan into the verified-plan dir once.
        if !self.plan_copied {
            match copy_verified_plan() {
                Ok(()) => self.plan_copied = true,
                Err(e) => {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[stage3] plan not ready: {e}"
                    );
                    return StageResult::Running;
                }
            }
        }

        // Phase 1: spawn the verification sessions (once the plan exists).
        if !self.verify_spawned {
            self.verify_spawned = self.spawn_verification().await;
            return StageResult::Running;
        }

        // Phase 2: when all verification sessions complete, open the dialogue.
        if !self.dialogue_spawned && self.verify_remaining.load(Ordering::SeqCst) == 0 {
            self.spawn_dialogue().await;
            self.dialogue_spawned = true;
        }

        StageResult::Running
    }
}

// ── Tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_items_skips_plan_md_and_non_md() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let dir = tmp.path();
        std::fs::write(dir.join("plan.md"), "# Index").expect("write plan.md");
        std::fs::write(dir.join("a3k.md"), "item a3k").expect("write a3k.md");
        std::fs::write(dir.join("bf7.md"), "item bf7").expect("write bf7.md");
        std::fs::write(dir.join("notes.txt"), "not an item").expect("write notes.txt");

        let items = list_items(dir);
        assert_eq!(items, vec!["a3k".to_string(), "bf7".to_string()]);
    }

    #[test]
    fn validate_verdict_file_accepts_good_and_rejects_bad() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let path = tmp.path().join("a3k.json");

        // Missing file.
        assert!(validate_verdict_file(&path).is_err());

        // Valid verdict.
        std::fs::write(&path, r#"{"item_id":"a3k","verdict":"ok"}"#).expect("write verdict");
        assert!(validate_verdict_file(&path).is_ok());

        // Bad verdict value.
        std::fs::write(&path, r#"{"item_id":"a3k","verdict":"maybe"}"#).expect("write verdict");
        assert!(validate_verdict_file(&path).is_err());

        // Missing verdict field.
        std::fs::write(&path, r#"{"item_id":"a3k"}"#).expect("write verdict");
        assert!(validate_verdict_file(&path).is_err());
    }
}
