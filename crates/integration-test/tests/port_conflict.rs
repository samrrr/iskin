// Integration test: unwrap/expect is idiomatic here (a failing test should panic).
#![allow(clippy::unwrap_used, clippy::expect_used, unused_crate_dependencies)]

//! Integration test: port already occupied → iskin must fail immediately.
//!
//! Occupies a port with a local TcpListener, then tries to start iskin
//! on the same port. Verifies that iskin exits with code 1 (bind error)
//! without hanging.
//!
//! Run: `cargo test -p integration-test --test port_conflict`

mod common;

use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::Duration;

/// How long to wait for iskin to exit when it cannot bind.
const PORT_CONFLICT_TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn iskin_fails_immediately_when_port_is_occupied() {
    // ── 1. Occupy a free port ─────────────────────────────────────
    let occupy = TcpListener::bind("127.0.0.1:0").expect("bind occupying listener");
    let port = occupy.local_addr().expect("local_addr").port();
    eprintln!("Occupied port {port} -- iskin should fail to bind");

    // Double-check: port is indeed occupied from OS perspective.
    assert!(
        !common::port_is_free(port),
        "port {port} must be occupied by our listener"
    );

    // ── 2. Try to start iskin on the occupied port ────────────────
    let binary = common::iskin_binary();

    // Set up temp dir with api.json so iskin gets past config loading
    // and fails specifically on the bind step (exit code 1, not 2).
    let temp = tempfile::TempDir::new().expect("tempdir");
    let data_config = temp.path().join("data").join("config");
    std::fs::create_dir_all(&data_config).expect("create data/config");
    std::fs::write(data_config.join("api.json"), r#"{"api_key":"sk-test"}"#)
        .expect("write api.json");

    let mut child = Command::new(&binary)
        .arg("--port")
        .arg(port.to_string())
        .current_dir(temp.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| {
            panic!(
                "failed to spawn iskin binary at {}: {e}\n\
                 (hint: run `cargo build --bin iskin` first)",
                binary.display()
            )
        });

    // ── 3. Wait for iskin to exit (must not hang) ─────────────────
    let start = std::time::Instant::now();
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= PORT_CONFLICT_TIMEOUT {
                    // iskin is hanging on occupied port -- kill and fail.
                    child.kill().ok();
                    child.wait().ok();
                    panic!(
                        "iskin did NOT exit within {PORT_CONFLICT_TIMEOUT:?} \
                         when port {port} was occupied -- it hung!"
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                child.kill().ok();
                panic!("try_wait error: {e}");
            }
        }
    };

    // ── 4. Verify exit code ───────────────────────────────────────
    let code = exit_status.code();
    assert_eq!(
        code,
        Some(1),
        "iskin should exit with code 1 on bind failure, got {code:?}"
    );

    // ── 5. Kill is idempotent, but let's be explicit ──────────────
    child.kill().ok();
    child.wait().ok();

    // ── 6. Release the occupying listener ─────────────────────────
    drop(occupy);

    // Port must be free again after both processes release it.
    assert!(
        common::port_is_free(port),
        "port {port} must be free after both iskin and occupying listener dropped"
    );

    eprintln!("[OK] iskin correctly fails (exit 1) on occupied port {port}");
}
