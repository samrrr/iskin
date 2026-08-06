//! Shared test harness for iskin integration tests.
//!
//! Provides:
//! - `ProcessGuard` — RAII wrapper that kills the iskin process on drop,
//!   even if the test panics. Guarantees no hanging processes.
//! - `ChildGuard` — lightweight RAII wrapper for pre-spawned children.
//! - `find_free_port()` — OS-assigned free port.
//! - `port_is_free()` — explicit availability check.
//! - `wait_for_port()` — block until port accepts TCP connections.
//!
//! This module is shared across multiple test binaries (smoke_test,
//! port_conflict, stage0_integration). Not all symbols are used in every
//! binary — dead_code warnings are suppressed at the module level.

#![allow(dead_code)]

use std::fs;
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Maximum time to wait for the binary to bind its port.
pub const START_TIMEOUT: Duration = Duration::from_secs(30);

/// Poll interval when waiting for port to become available.
pub const POLL_INTERVAL: Duration = Duration::from_millis(100);

// ═══════════════════════════════════════════════════════════════════════════
// Port helpers
// ═══════════════════════════════════════════════════════════════════════════

/// Ask the OS for a free port by binding to port 0.
///
/// The returned port is free *at the moment of call*. There is an inherent
/// TOCTOU race between `find_free_port()` and `spawn` — another process
/// could grab it in between. In practice, the window is microseconds and
/// this is acceptable for integration tests.
pub fn find_free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("find_free_port: failed to bind to 127.0.0.1:0")
        .local_addr()
        .expect("find_free_port: failed to get local_addr")
        .port()
}

/// Check whether a specific port is free on localhost.
///
/// Returns `true` if we can bind to it (port is free), `false` otherwise.
pub fn port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Block until `127.0.0.1:port` accepts a TCP connection, or `timeout` expires.
///
/// Returns `true` if the port became open, `false` on timeout.
pub fn wait_for_port(port: u16, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return true;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    false
}

// ═══════════════════════════════════════════════════════════════════════════
// ProcessGuard
// ═══════════════════════════════════════════════════════════════════════════

/// RAII guard that owns a spawned iskin process.
///
/// # Guarantees
///
/// - On `Drop`: sends SIGKILL to the child, then `wait()`s for it.
///   This runs even if the test panics — no hanging processes.
/// - On `Drop`: removes the temporary `api.json` if it was created by the
///   guard (not a pre-existing real config).
/// - `Drop` never panics.
pub struct ProcessGuard {
    child: Child,
    port: u16,
    /// If we created a temporary api.json, this is its path so we can
    /// clean it up on drop.
    tmp_api_json: Option<std::path::PathBuf>,
}

impl ProcessGuard {
    /// Start the iskin binary on a specific port.
    ///
    /// # Arguments
    ///
    /// * `port` — port for iskin to bind to.
    /// * `manifest_dir` — `CARGO_MANIFEST_DIR` for resolving paths to
    ///   `data/config/api.json`.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - Port is already occupied *before* spawn (checked explicitly).
    /// - Binary cannot be spawned.
    /// - Binary exits before binding port.
    /// - Port does not open within `START_TIMEOUT`.
    pub fn start(port: u16, manifest_dir: &std::path::Path) -> Self {
        // ── Pre-condition: port must be free ──────────────────────
        assert!(
            port_is_free(port),
            "port {port} is already occupied — cannot start iskin"
        );

        // ── Ensure api.json exists (create temp if not) ───────────
        let api_json = manifest_dir.join("data").join("config").join("api.json");
        let mut tmp_api_json: Option<std::path::PathBuf> = None;

        if !api_json.exists() {
            let parent = api_json.parent().expect("api.json has parent");
            fs::create_dir_all(parent)
                .unwrap_or_else(|e| panic!("create config dir {}: {e}", parent.display()));
            fs::write(&api_json, r#"{"api_key":"sk-test"}"#)
                .unwrap_or_else(|e| panic!("write temp api.json: {e}"));
            tmp_api_json = Some(api_json.clone());
        }

        // ── Spawn ─────────────────────────────────────────────────
        let mut child = Command::new(env!("CARGO_BIN_EXE_iskin"))
            .arg("--port")
            .arg(port.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| {
                panic!(
                    "failed to spawn iskin binary: {e}\n\
                     (hint: run `cargo build --bin iskin` first)"
                )
            });

        // ── Wait for port ─────────────────────────────────────────
        let start = Instant::now();
        loop {
            // Did the child exit early (e.g. port conflict, config error)?
            if let Ok(Some(status)) = child.try_wait() {
                // Clean up temp file before panicking.
                if let Some(ref path) = tmp_api_json {
                    fs::remove_file(path).ok();
                }
                panic!("iskin exited with {status} before binding port {port}");
            }

            if TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
                break;
            }

            if start.elapsed() >= START_TIMEOUT {
                // Kill and clean up.
                child.kill().ok();
                child.wait().ok();
                if let Some(ref path) = tmp_api_json {
                    fs::remove_file(path).ok();
                }
                panic!("port {port} not open after {START_TIMEOUT:?}");
            }

            std::thread::sleep(POLL_INTERVAL);
        }

        ProcessGuard {
            child,
            port,
            tmp_api_json,
        }
    }

    /// Port the process is listening on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Check whether the child has exited (non-blocking).
    ///
    /// Returns `Some(status)` if exited, `None` if still running.
    pub fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().unwrap_or(None)
    }

    /// Kill the child and wait for it to finish.
    ///
    /// After this call, the port is freed and the process is reaped.
    /// Safe to call multiple times (idempotent).
    pub fn kill_and_wait(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        // Kill the child. Ignore errors — process may already be dead.
        self.child.kill().ok();
        self.child.wait().ok();

        // Clean up temporary api.json if we created it.
        if let Some(ref path) = self.tmp_api_json {
            fs::remove_file(path).ok();
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// ChildGuard — lightweight RAII for pre-spawned children
// ═══════════════════════════════════════════════════════════════════════════

/// RAII guard for an already-spawned `Child` process.
///
/// Use when the test needs custom spawn logic (extra CLI args, stdout/stderr
/// piping, etc.) but still wants the "kill on drop" guarantee.
///
/// # Guarantees
///
/// - On `Drop`: sends SIGKILL to the child, then `wait()`s for it.
/// - `Drop` never panics.
pub struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    /// Wrap an already-spawned child.
    pub fn new(child: Child) -> Self {
        ChildGuard { child: Some(child) }
    }

    /// Mutable access to the underlying `Child`.
    pub fn child_mut(&mut self) -> &mut Child {
        self.child
            .as_mut()
            .expect("ChildGuard: child already taken")
    }

    /// Take ownership of the child (e.g. to read remaining stderr).
    /// After this, the guard will NOT kill anything on drop.
    pub fn take_child(&mut self) -> Child {
        self.child
            .take()
            .expect("ChildGuard: child already taken")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(ref mut child) = self.child {
            child.kill().ok();
            child.wait().ok();
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Tests for the harness itself
// ═══════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_free_port_returns_valid_port() {
        let port = find_free_port();
        assert!(port > 0, "port must be > 0, got {port}");
        assert!(port_is_free(port), "port {port} must be free");
    }

    #[test]
    fn port_is_free_detects_occupied_port() {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind for occupied test");
        let port = listener.local_addr().unwrap().port();
        // listener is still alive — port is occupied.
        assert!(
            !port_is_free(port),
            "port {port} must be detected as occupied"
        );
    }
}
