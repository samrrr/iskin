//! Orchestrator components — shared state passed to stages.
//! The old three-session orchestrator (Conversation/Main/Impl)
//! has been replaced by StageMachine (see `stage_machine.rs`).

use std::sync::{Arc, Mutex};

use iskin_logger::Level as LogLevel;
use iskin_session::{
    compact_session_with_text, compute_compaction_layout, default_compaction_text,
    persist_session_to_disk, session_needs_compaction, Session, SessionId, SessionRegistry,
    Transcript,
};
use iskin_types::config::Limits;
use iskin_types::traits::{LlmCaller, ToolExecutor};

/// Shared components available to all planning stages.
pub struct OrchestratorComponents {
    pub llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    pub conv_llm_caller: Option<Arc<dyn LlmCaller + Send + Sync>>,
    pub tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>>,
    pub limits: Arc<Limits>,
    pub data_dir: std::path::PathBuf,
}

/// Persist a transcript to disk, with compaction if needed.
pub(crate) fn persist_transcript(
    stream_id: &str,
    transcript: &Transcript,
    session_registry: &Option<Arc<tokio::sync::RwLock<SessionRegistry>>>,
    data_dir: &std::path::Path,
    limits: &Limits,
    _llm_caller: Option<&Arc<dyn LlmCaller + Send + Sync>>,
) {
    let mut session = Session::from_transcript(stream_id, transcript);

    let mut force_compact = false;
    if let Some(ref registry) = session_registry {
        if let Ok(registry) = registry.try_read() {
            if let Some(ptr) = registry.get(&session.id) {
                if let Ok(existing) = ptr.try_read() {
                    if !existing.system_prompt.is_empty()
                        && existing.system_prompt != session.system_prompt
                    {
                        force_compact = true;
                    }
                    session.system_prompt = existing.system_prompt.clone();
                }
            }
        }
    }

    let mut compacted_in_registry = false;
    if force_compact || session_needs_compaction(&session, limits.max_context_tokens) {
        let mut compacted_via_registry = false;
        if let Some(ref registry) = session_registry {
            if let Ok(registry) = registry.try_read() {
                if registry.get(&session.id).is_some() {
                    drop(registry);
                    if let Ok(registry) = session_registry.as_ref().unwrap().try_write() {
                        if registry.compact_sync(&session.id, limits.keep_recent_tokens) {
                            compacted_via_registry = true;
                            compacted_in_registry = true;
                            if let Ok(registry) = session_registry.as_ref().unwrap().try_read() {
                                if let Some(ptr) = registry.get(&session.id) {
                                    if let Ok(compacted) = ptr.try_read() {
                                        session = compacted.clone();
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if !compacted_via_registry {
            let layout = compute_compaction_layout(&session, limits.keep_recent_tokens);
            let compaction_text = default_compaction_text(&layout);
            session =
                compact_session_with_text(&session, limits.keep_recent_tokens, compaction_text);
        }
    }

    if let Err(e) = persist_session_to_disk(&session, data_dir) {
        iskin_logger::log!(
            LogLevel::Warning,
            "cannot persist session '{stream_id}': {e}"
        );
        return;
    }

    if let Some(registry) = session_registry {
        if !compacted_in_registry {
            let session_id = SessionId(stream_id.to_string());
            if let Ok(mut guard) = registry.try_write() {
                if guard.get(&session_id).is_some() {
                    guard.insert(session);
                }
            }
        }
    }
}
