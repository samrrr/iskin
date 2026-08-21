// Integration test: unwrap/expect is idiomatic here (a failing test should panic).
#![allow(clippy::unwrap_used, clippy::expect_used, unused_crate_dependencies)]

//! Integration tests for the `request_state` / `state_snapshot` protocol
//! (Web UI state sync).
//!
//! TODO: Rewrite after StageMachine replaces spawn_conversation_stream.
//! The spawn_conversation_stream function and AppState::stream_event_sender
//! were removed in the StageMachine refactor (M4.1).

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "TODO: rewrite after StageMachine refactor"]
    fn snapshot_contains_long_lived_streams_before_any_events() {}

    #[test]
    #[ignore = "TODO: rewrite after StageMachine refactor"]
    fn snapshot_tracks_lifecycle_transitions() {}

    #[test]
    #[ignore = "TODO: rewrite after StageMachine refactor"]
    fn late_connecting_client_recovers_state_from_snapshot() {}

    #[test]
    #[ignore = "TODO: rewrite after StageMachine refactor"]
    fn status_without_creation_registers_placeholder_entry() {}
}
