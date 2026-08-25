// Integration test: unwrap/expect is idiomatic here (a failing test should panic).
#![allow(clippy::unwrap_used, clippy::expect_used, unused_crate_dependencies)]

//! Integration test for iskin_logger -- verifies file output, multi-level
//! logging, and the uninitialised fallback path.
//!
//! The logger is a process-global singleton (OnceLock), so all test logic
//! touching `init` must run in one `#[test]` function -- parallel tests
//! would race on `init` (same approach as iskin_logger's own unit tests).

use std::io::Read;
use std::panic;

use iskin_logger::{self, log, Level};

/// Full lifecycle: init → log at all levels → read-back → verify.
///
/// Also covers: pre-init stderr fallback, second-init panic, emit direct
/// call, and multi-write persistence within a single init session.
#[test]
fn integration_logger_full_lifecycle() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let logs_dir = tmp.path();

    // ── 1. Logging before init produces stderr, NOT a file ──────────
    log!(Level::Info, "pre-init info message");

    let entries_before: Vec<_> = std::fs::read_dir(logs_dir)
        .expect("read logs dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    assert!(
        entries_before.is_empty(),
        "no log files must exist before init()"
    );

    // ── 2. Init creates the log file and returns its path ───────────
    let path = iskin_logger::init(logs_dir);

    assert!(path.exists(), "log file must exist after init()");
    assert!(
        path.starts_with(logs_dir),
        "log file must live inside the logs dir"
    );
    assert!(
        path.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with(".log"),
        "log file must have a .log extension"
    );

    // ── 3. Log messages at every level ──────────────────────────────
    log!(Level::Debug, "debug message with {}", "arg");
    log!(Level::Info, "info message {}", 1);
    log!(Level::Warning, "warn: {} > {}", 5, 3);
    log!(Level::Error, "error: {} not found", "foo");
    log!(Level::Critical, "critical: system halted");

    // ── 4. Read back and verify ─────────────────────────────────────
    let mut contents = String::new();
    std::fs::File::open(&path)
        .unwrap()
        .read_to_string(&mut contents)
        .unwrap();

    assert!(
        contents.contains("host=") && contents.contains("pid="),
        "should contain the startup header (host + pid)"
    );

    assert!(
        contents.contains("\"debug message with arg\""),
        "should contain DEBUG entry"
    );
    assert!(
        contents.contains("\"info message 1\""),
        "should contain INFO entry"
    );
    assert!(
        contents.contains("\"warn: 5 > 3\""),
        "should contain WARN entry"
    );
    assert!(
        contents.contains("\"error: foo not found\""),
        "should contain ERROR entry"
    );
    assert!(
        contents.contains("\"critical: system halted\""),
        "should contain CRIT entry"
    );

    // Each level tag must appear.
    assert!(contents.contains("DEBUG"), "must contain DEBUG tag");
    assert!(contents.contains("INFO"), "must contain INFO tag");
    assert!(contents.contains("WARN"), "must contain WARN tag");
    assert!(contents.contains("ERROR"), "must contain ERROR tag");
    assert!(contents.contains("CRIT"), "must contain CRIT tag");

    // Pre-init message must NOT leak into the file.
    assert!(
        !contents.contains("pre-init"),
        "pre-init message must not reach the log file"
    );

    // Each entry must contain a file name and thread name.
    assert!(
        contents.contains("logger_integration.rs"),
        "must include source file name"
    );
    assert!(
        contents.contains("integration_logger_full_lifecycle"),
        "must include test thread name"
    );

    // ── 5. Persistence: more messages after initial read-back ───────
    log!(Level::Info, "second batch message");
    log!(Level::Error, "another error {}", 42);

    let mut contents2 = String::new();
    std::fs::File::open(&path)
        .unwrap()
        .read_to_string(&mut contents2)
        .unwrap();

    assert!(contents2.contains("\"second batch message\""));
    assert!(contents2.contains("\"another error 42\""));

    // Lines are newline-separated -- expect the startup header + 7 entries.
    let lines: Vec<&str> = contents2.lines().collect();
    assert_eq!(
        lines.len(),
        8,
        "should have exactly 8 log lines (header + 7 entries) after both batches"
    );

    // ── 6. Direct emit call (not via macro) ─────────────────────────
    iskin_logger::emit(
        Level::Warning,
        "direct emit test",
        "my_file.rs",
        99,
        "my-thread",
    );

    let mut contents3 = String::new();
    std::fs::File::open(&path)
        .unwrap()
        .read_to_string(&mut contents3)
        .unwrap();

    assert!(
        contents3.contains("\"direct emit test\""),
        "direct emit should write to file"
    );
    assert!(
        contents3.contains("my_file.rs"),
        "should use the file name passed to emit"
    );
    assert!(
        contents3.contains("my-thread"),
        "should use the thread name passed to emit"
    );

    // ── 7. Second init must panic ───────────────────────────────────
    let second_init = panic::catch_unwind(|| iskin_logger::init(logs_dir));
    assert!(
        second_init.is_err(),
        "second init() call must panic (singleton violation)"
    );

    // ── 8. Exit simulation: crash message persists on disk ──────────
    //
    // A write-and-flush logger must survive process crashes. Write a
    // final error ("crash reason") and open the file with a fresh
    // handle -- the same view a post-mortem inspector would get after
    // std::process::exit killed the process.
    log!(Level::Critical, "crash: out of memory in allocator");

    // Fresh read -- no cached descriptor, no drop/close of the logger.
    let mut postmortem = String::new();
    std::fs::File::open(&path)
        .unwrap()
        .read_to_string(&mut postmortem)
        .unwrap();

    assert!(
        postmortem.contains("\"crash: out of memory in allocator\""),
        "crash message must be on disk before process exit is simulated"
    );
    assert!(
        !postmortem.is_empty(),
        "log file must be non-empty after crash simulation"
    );
}
