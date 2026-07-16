//! iskin_selector — memory read path (L3).
//!
//! Push-based context assembly: given a goal, selects relevant facts
//! (semantic + graph + BM25) and packs them into a context block per stream.
//! The LLM never searches memory — memory is pushed to it.

// TODO: implement iskin_types::traits::Selector.
