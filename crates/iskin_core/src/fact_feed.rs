//! Fact Feed — incremental fact injection into reasoning streams.
//!
//! NOTE: M4.1 — FactStore trait removed. FactFeed is now a no-op stub.
//! The fact injection pipeline will be rebuilt on top of the ENV model.
//!
//! Kept as a module to preserve API surface and avoid massive signature
//! changes in the orchestrator. `next_batch` always returns empty.

use std::collections::HashSet;

use iskin_types::{Fact, FactId};

/// A system that drip-feeds relevant facts into a reasoning stream's transcript.
/// Each fact appears at most once in the current context window.
pub struct FactFeed {
    /// Facts currently visible in the transcript window.
    injected: HashSet<FactId>,
    #[allow(dead_code)]
    batch_size: usize,
}

impl FactFeed {
    /// Create a new FactFeed. M4.1: query_llm parameter removed.
    pub fn new(batch_size: usize) -> Self {
        Self {
            injected: HashSet::new(),
            batch_size,
        }
    }

    /// Generate the next batch of facts to inject.
    ///
    /// M4.1: always returns empty — FactStore removed, ENV model not yet
    /// implemented. The transcript tail and goal parameters are kept for
    /// API compatibility.
    pub fn next_batch(
        &mut self,
        _transcript_tail: &str,
        _goal: &str,
    ) -> Vec<Fact> {
        Vec::new()
    }

    /// Mark facts as injected (called after they're placed in the transcript).
    pub fn mark_injected(&mut self, fact_ids: &[FactId]) {
        for id in fact_ids {
            self.injected.insert(*id);
        }
    }

    /// Evict facts from `injected` when compaction drops old messages from
    /// the transcript window. The invariant is: `injected` ≡ facts currently
    /// present in the visible window.
    pub fn evict(&mut self, dropped_fact_ids: &[FactId]) {
        for id in dropped_fact_ids {
            self.injected.remove(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fact_feed_next_batch_always_returns_empty() {
        let mut feed = FactFeed::new(10);
        let batch = feed.next_batch("some context", "some goal");
        assert!(batch.is_empty());
    }

    #[test]
    fn fact_feed_batch_size_zero_returns_empty() {
        let mut feed = FactFeed::new(0);
        let batch = feed.next_batch("some context", "some goal");
        assert!(batch.is_empty());
    }

    #[test]
    fn fact_feed_mark_injected_and_evict_are_no_ops() {
        let mut feed = FactFeed::new(5);
        feed.mark_injected(&[FactId(1), FactId(2)]);
        feed.evict(&[FactId(1)]);
        let batch = feed.next_batch("some context", "some goal");
        assert!(batch.is_empty());
    }
}
