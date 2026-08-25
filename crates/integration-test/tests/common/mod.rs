//! Shared test harness for iskin integration tests.
//!
//! Provides:
//! - `ProcessGuard` -- RAII wrapper that kills the iskin process on drop,
//!   even if the test panics. Guarantees no hanging processes.
//! - `ChildGuard` -- lightweight RAII wrapper for pre-spawned children.
//! - `find_free_port()` -- OS-assigned free port.
//! - `port_is_free()` -- explicit availability check.
//! - `iskin_binary()` -- locate the compiled iskin binary.
//!
//! This module is shared across multiple test files. Not all symbols are
//! used in every file -- dead_code warnings are suppressed at module level.

#![allow(dead_code)]

use std::fs;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Maximum time to wait for the binary to bind its port.
pub const START_TIMEOUT: Duration = Duration::from_secs(30);

/// Poll interval when waiting for port to become available.
pub const POLL_INTERVAL: Duration = Duration::from_millis(100);

// ═══════════════════════════════════════════════════════════════════════════
// Binary location
// ═══════════════════════════════════════════════════════════════════════════

/// Locate the compiled `iskin` binary.
///
/// Tries `CARGO_BIN_EXE_iskin` first (set when the test crate is run
/// via `cargo test` in a crate that depends on the `iskin` binary).
/// Falls back to `<workspace>/target/<profile>/iskin`.
///
/// # Panics
///
/// Panics if the binary cannot be found.
pub fn iskin_binary() -> PathBuf {
    // First try the env var (works from within the iskin crate).
    if let Ok(path) = std::env::var("CARGO_BIN_EXE_iskin") {
        let p = PathBuf::from(&path);
        if p.exists() {
            return p;
        }
    }

    // Fall back: compute from workspace target directory.
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // Crate is at crates/integration-test, workspace root is 2 levels up.
    let workspace = manifest
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");

    let exe_name = format!("iskin{}", std::env::consts::EXE_SUFFIX);

    let candidates = [
        workspace.join("target").join(profile).join(&exe_name),
        PathBuf::from("./target").join(profile).join(&exe_name),
    ];

    for candidate in &candidates {
        if candidate.exists() {
            return candidate.clone();
        }
    }

    panic!(
        "iskin binary not found. Tried:\n  {}\n  {}\n\
         (hint: run `cargo build --bin iskin` first)",
        candidates[0].display(),
        candidates[1].display()
    )
}

// ═══════════════════════════════════════════════════════════════════════════
// Port helpers
// ═══════════════════════════════════════════════════════════════════════════

/// Ask the OS for a free port by binding to port 0.
pub fn find_free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("find_free_port: failed to bind to 127.0.0.1:0")
        .local_addr()
        .expect("find_free_port: failed to get local_addr")
        .port()
}

/// Check whether a specific port is free on localhost.
pub fn port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Block until `127.0.0.1:port` accepts a TCP connection, or `timeout` expires.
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

/// RAII guard that owns a spawned iskin process. Kills on drop.
pub struct ProcessGuard {
    child: Child,
    port: u16,
    /// Temp directory containing data/config/api.json -- cleaned up on drop.
    _temp: tempfile::TempDir,
}

impl ProcessGuard {
    /// Start iskin on a specific port with default test config.
    pub fn start(port: u16) -> Self {
        Self::start_with_llm_base(port, r#"{"api_key":"sk-test"}"#, None)
    }

    /// Start iskin on a specific port, writing the given JSON string
    /// as `data/config/api.json`. Use `"provider":"mock"` to use the
    /// mock LLM provider (no real API calls).
    pub fn start_with_config(port: u16, api_json: &str) -> Self {
        Self::start_with_llm_base(port, api_json, None)
    }

    /// Start iskin with custom api.json and optional --llm-base-url override.
    pub fn start_with_llm_base(port: u16, api_json: &str, llm_base_url: Option<&str>) -> Self {
        assert!(
            port_is_free(port),
            "port {port} is already occupied -- cannot start iskin"
        );

        // Create temp dir with data/config/api.json.
        let temp = tempfile::TempDir::new().expect("create temp dir for iskin");
        let data_config = temp.path().join("data").join("config");
        fs::create_dir_all(&data_config)
            .unwrap_or_else(|e| panic!("create {}/data/config: {e}", temp.path().display()));
        fs::write(data_config.join("api.json"), api_json).expect("write temp api.json");

        let binary = iskin_binary();
        let mut cmd = Command::new(&binary);
        cmd.arg("--port")
            .arg(port.to_string())
            .current_dir(temp.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(url) = llm_base_url {
            cmd.arg("--llm-base-url").arg(url);
        }
        let mut child = cmd.spawn().unwrap_or_else(|e| {
            panic!(
                "failed to spawn iskin binary at {}: {e}\n\
                     (hint: run `cargo build --bin iskin` first)",
                binary.display()
            )
        });

        // Wait for port.
        let start = Instant::now();
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                panic!("iskin exited with {status} before binding port {port}");
            }

            if TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
                break;
            }

            if start.elapsed() >= START_TIMEOUT {
                child.kill().ok();
                child.wait().ok();
                panic!("port {port} not open after {START_TIMEOUT:?}");
            }

            std::thread::sleep(POLL_INTERVAL);
        }

        ProcessGuard {
            child,
            port,
            _temp: temp,
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn kill_and_wait(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
        // _temp (TempDir) auto-cleans on drop.
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// ChildGuard
// ═══════════════════════════════════════════════════════════════════════════

/// RAII guard for an already-spawned `Child`. Kills on drop.
pub struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    pub fn new(child: Child) -> Self {
        ChildGuard { child: Some(child) }
    }

    pub fn child_mut(&mut self) -> &mut Child {
        self.child
            .as_mut()
            .expect("ChildGuard: child already taken")
    }

    pub fn take_child(&mut self) -> Child {
        self.child.take().expect("ChildGuard: child already taken")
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
// Harness self-tests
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
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind for occupied test");
        let port = listener.local_addr().unwrap().port();
        assert!(
            !port_is_free(port),
            "port {port} must be detected as occupied"
        );
    }
}
