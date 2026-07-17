//! Ranked selection results — produced by the push selector (`iskin_selector`),
//! consumed by `iskin_core` when assembling the LLM prompt.
//!
//! Selection design (2026-07-17): the selector ranks live (non-expired)
//! facts into four lists — Fresh (recency), Trusted (confidence), Hot
//! (access frequency), and Best (weighted combination of the three).

use crate::fact::Fact;

/// Per-category scores computed for one fact during ranked selection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FactScores {
    /// Recency score: `1.0 / (1.0 + age_hours)` — near 1.0 under an hour old.
    pub fresh: f64,
    /// Trust score: the fact's `confidence` value.
    pub trusted: f64,
    /// Access-frequency score: `min(access_count / 10, 1.0)`.
    pub hot: f64,
    /// Weighted combination of fresh, trusted, and hot.
    pub combined: f64,
}

/// A fact paired with the scores that ranked it into the `best` list.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredFact {
    pub fact: Fact,
    pub scores: FactScores,
}

/// The four ranked fact lists produced by one selection pass.
/// Expired facts (`valid_until` in the past) never appear in any list.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RankedFacts {
    /// Recently recorded facts, newest first by recency score.
    pub fresh: Vec<Fact>,
    /// High-confidence facts, most trusted first.
    pub trusted: Vec<Fact>,
    /// Frequently accessed facts, hottest first.
    pub hot: Vec<Fact>,
    /// Top facts by combined score, with their component scores.
    pub best: Vec<ScoredFact>,
}

impl RankedFacts {
    /// True when every list is empty — nothing was selected.
    pub fn is_empty(&self) -> bool {
        self.fresh.is_empty()
            && self.trusted.is_empty()
            && self.hot.is_empty()
            && self.best.is_empty()
    }
}
