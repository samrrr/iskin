//! iskin_core — the assembler.
//!
//! Main loop, state machine, goal decomposition, parallel reasoning
//! streams (tokio tasks), monitors (merge/continue/kill), expected-vs-
//! actual state verification. Wires everything through iskin_types traits.
//! All knowledge of the whole system lives here and only here.

// TODO milestone 1 (vertical slice, single stream, no parallelism):
//   input -> facts (ingress) -> store (memory) -> push context (selector)
//   -> typed transition (llm) -> action (tools) -> record (recorder).
