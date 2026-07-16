//! iskin_ingress — input to facts (L1).
//!
//! Parses raw input (user messages, tool results, LLM output) into
//! structured facts: entities, epistemic kind, temporal binding, source,
//! confidence. The chat transcript is ephemeral — facts persist.

// TODO: LLM-based extraction (Engram 5-dimension schema as reference).
