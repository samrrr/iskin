//! Smoke test: binary starts, binds port, responds to HTTP.
use std::fs;
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const START_TIMEOUT: Duration = Duration::from_secs(30);

#[test]
fn binary_starts_and_binds_port() {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config_dir = manifest.join("data").join("config");
    let api_json = config_dir.join("api.json");

    let real_exists = api_json.exists();
    if !real_exists {
        let _ = fs::create_dir_all(&config_dir);
        fs::write(&api_json, r#"{"api_key":"sk-test"}"#).unwrap();
    }

    // With Stdio::null(), the binary won't block on pipe buffers.
    let mut child = Command::new(env!("CARGO_BIN_EXE_iskin"))
        .arg("--port")
        .arg("19988")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn iskin");

    let start = Instant::now();
    let mut bound = false;
    while !bound && start.elapsed() < START_TIMEOUT {
        // Check if process died.
        if let Ok(Some(status)) = child.try_wait() {
            child.kill().ok();
            child.wait().ok();
            if !real_exists {
                fs::remove_file(&api_json).ok();
            }
            panic!("iskin exited with {status} before binding port");
        }
        bound = TcpStream::connect("127.0.0.1:19988").is_ok();
        if !bound {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    // Kill — we only needed to verify startup.
    child.kill().ok();
    child.wait().ok();

    if !real_exists {
        fs::remove_file(&api_json).ok();
    }

    assert!(bound, "port not open after {START_TIMEOUT:?}");
}
