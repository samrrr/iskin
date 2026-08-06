//! `AutoSaveTranscript` -- a `Transcript` wrapper that persists to disk
//! on every `push`. Eliminates manual `persist_transcript(...)` calls.

use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::Arc;

use iskin_session::{MessageVariant, Transcript};
use iskin_types::config::Limits;
use iskin_types::traits::LlmCaller;

use crate::orchestrator::persist_transcript;

/// Wraps [`Transcript`] and calls [`persist_transcript`] automatically
/// after every [`Self::push`]. Derefs to the inner `Transcript` so all
/// read-only access (`entries`, `pinned`, `render_for_llm`, …) works
/// transparently.
pub struct AutoSaveTranscript {
    pub transcript: Transcript,
    stream_id: String,
    session_registry: Option<Arc<tokio::sync::RwLock<iskin_session::SessionRegistry>>>,
    data_dir: PathBuf,
    limits: Arc<Limits>,
    llm_caller: Option<Arc<dyn LlmCaller + Send + Sync>>,
}

impl AutoSaveTranscript {
    pub fn new(
        transcript: Transcript,
        stream_id: String,
        session_registry: Option<Arc<tokio::sync::RwLock<iskin_session::SessionRegistry>>>,
        data_dir: PathBuf,
        limits: Arc<Limits>,
        llm_caller: Option<Arc<dyn LlmCaller + Send + Sync>>,
    ) -> Self {
        Self {
            transcript,
            stream_id,
            session_registry,
            data_dir,
            limits,
            llm_caller,
        }
    }

    /// Push a message AND persist the transcript to disk (unless
    /// `stream_id` is empty -- e.g. for jobs with no stream).
    pub fn push(&mut self, variant: MessageVariant) -> u64 {
        let idx = self.transcript.push(variant);
        if !self.stream_id.is_empty() {
            persist_transcript(
                &self.stream_id,
                &self.transcript,
                &self.session_registry,
                &self.data_dir,
                &self.limits,
                self.llm_caller.as_ref(),
            );
        }
        idx
    }

    /// Access the inner `Transcript` immutably.
    pub fn inner(&self) -> &Transcript {
        &self.transcript
    }

    /// Access the inner `Transcript` mutably (without persisting).
    pub fn inner_mut(&mut self) -> &mut Transcript {
        &mut self.transcript
    }

    /// Force-persist the current state (e.g. on shutdown). No-op when
    /// `stream_id` is empty.
    pub fn persist_now(&self) {
        if !self.stream_id.is_empty() {
            persist_transcript(
                &self.stream_id,
                &self.transcript,
                &self.session_registry,
                &self.data_dir,
                &self.limits,
                self.llm_caller.as_ref(),
            );
        }
    }
}

impl Deref for AutoSaveTranscript {
    type Target = Transcript;

    fn deref(&self) -> &Transcript {
        &self.transcript
    }
}

impl DerefMut for AutoSaveTranscript {
    fn deref_mut(&mut self) -> &mut Transcript {
        &mut self.transcript
    }
}
