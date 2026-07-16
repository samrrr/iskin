//! iskin_recorder — memory write path (L7).
//!
//! After every action+result pair decides: is anything worth remembering?
//! Classifies (world fact / experience / procedural rule / belief) and
//! writes to iskin_memory. Routine actions are discarded.

// TODO: recorder pipeline using iskin_llm for classification.
