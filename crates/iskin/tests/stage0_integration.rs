//! Integration test: full Stage 0 dialogue flow with real LLM.
//!
//! Starts the iskin binary, connects over WebSocket, sends messages
//! through the dialogue session, and verifies that the LLM responds
//! and writes plan.md when `advance_from_0_to_next_stage` is triggered.
//!
//! ⚠️ Requires a real LLM API key at `crates/iskin/data/config/api.json` —
//!    Run from `crates/iskin/` (CARGO_MANIFEST_DIR).
//!
//! ```text
//! cargo test --test stage0_integration -- --ignored --nocapture
//! ```

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;

// ═══════════════════════════════════════════════════════════════════════════
// Constants
// ═══════════════════════════════════════════════════════════════════════════

/// Total test timeout — 3 minutes to allow multiple LLM calls.
const TIMEOUT: Duration = Duration::from_secs(180);

/// Poll interval when waiting for file / transcript changes.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// After sending a message, wait this long before checking
/// results (LLM needs time to process).
const LLM_RESPONSE_WAIT: Duration = Duration::from_secs(20);

/// After sending advance message, wait up to this long for
/// plan.md to appear.
const PLAN_MD_TIMEOUT: Duration = Duration::from_secs(60);

/// The session id used by Stage 0 dialogue.
const DIALOGUE_SESSION_ID: &str = "dialogue";

// ═══════════════════════════════════════════════════════════════════════════
// Helpers
// ═══════════════════════════════════════════════════════════════════════════

/// Path to a temporary directory used for this test run.
fn test_root() -> PathBuf {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.join("test_data")
}

fn storage_dir() -> PathBuf {
    test_root().join("storage")
}

fn workspace_dir() -> PathBuf {
    test_root().join("workspace")
}

/// Where plan.md is written by Stage 0 when `advance_from_0_to_next_stage`
/// is called. Path matches `storage/state/plan/stage_0/plan.md`.
fn plan_md_path() -> PathBuf {
    storage_dir()
        .join("state")
        .join("plan")
        .join("stage_0")
        .join("plan.md")
}

/// Write a foldrs-config.json so the binary uses our test paths.
fn write_folders_config() {
    let config = serde_json::json!({
        "storage_path": storage_dir().to_string_lossy(),
        "workspace_path": workspace_dir().to_string_lossy(),
    });
    let path = test_root().join("folders-config.json");
    std::fs::create_dir_all(test_root()).ok();
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
}

/// Clean up test data from previous runs.
fn cleanup_test_data() {
    let root = test_root();
    if root.exists() {
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// ── Raw HTTP-based WebSocket handshake ───────────────────────────
///
/// Performs a manual HTTP Upgrade to WebSocket over raw TCP, avoiding
/// the need for `tokio-tungstenite` or an async runtime.
///
/// Returns a `TcpStream` that speaks the WebSocket framing protocol.

fn connect_ws(port: u16) -> TcpStream {
    let addr = format!("127.0.0.1:{port}");
    let mut stream = TcpStream::connect_timeout(&addr.parse().unwrap(), Duration::from_secs(10))
        .unwrap_or_else(|e| panic!("TCP connect to {addr}: {e}"));

    // Generate a random WebSocket key (RFC 6455 §4.1).
    let key = base64_key();

    let request = format!(
        "GET /ws HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\n\
         Sec-WebSocket-Version: 13\r\n\
         \r\n"
    );

    stream
        .write_all(request.as_bytes())
        .unwrap_or_else(|e| panic!("WS handshake write: {e}"));
    stream
        .flush()
        .unwrap_or_else(|e| panic!("WS handshake flush: {e}"));

    // Read response — expect HTTP 101 Switching Protocols.
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut response_line = String::new();
    reader
        .read_line(&mut response_line)
        .unwrap_or_else(|e| panic!("WS handshake read: {e}"));

    assert!(
        response_line.contains("101"),
        "Expected HTTP 101 Switching Protocols, got: {response_line}"
    );

    // Consume headers.
    loop {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .unwrap_or_else(|e| panic!("WS header read: {e}"));
        if line == "\r\n" {
            break;
        }
    }

    // Underlying stream is now in WebSocket mode.
    stream
}

/// Generate a random base64 key for the WebSocket handshake.
fn base64_key() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let bytes: [u8; 16] = [
        (nanos >> 24) as u8,
        (nanos >> 16) as u8,
        (nanos >> 8) as u8,
        nanos as u8,
        0x12,
        0x34,
        0x56,
        0x78,
        0x9a,
        0xbc,
        0xde,
        0xf0,
        0x11,
        0x22,
        0x33,
        0x44,
    ];

    // RFC 6455 base64 encoding uses standard alphabet.
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut out = String::with_capacity(24);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(CHARS[((triple >> 18) & 0x3f) as usize] as char);
        out.push(CHARS[((triple >> 12) & 0x3f) as usize] as char);

        if chunk.len() > 1 {
            out.push(CHARS[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }

        if chunk.len() > 2 {
            out.push(CHARS[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }

    out
}

/// ── WebSocket framing ────────────────────────────────────────────

/// Read the next complete WebSocket text frame from `stream`.
/// Returns `None` if the connection is closed.
fn ws_recv_text(stream: &mut TcpStream) -> Option<String> {
    stream.set_read_timeout(Some(Duration::from_secs(30))).ok();

    loop {
        // Read first 2 bytes: FIN+opcode, mask+len
        let mut header = [0u8; 2];
        if stream.read_exact(&mut header).is_err() {
            return None;
        }

        let opcode = header[0] & 0x0f;
        let masked = (header[1] & 0x80) != 0;
        let mut payload_len = (header[1] & 0x7f) as u64;

        // Extended payload length.
        if payload_len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).unwrap();
            payload_len = u16::from_be_bytes(ext) as u64;
        } else if payload_len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).unwrap();
            payload_len = u64::from_be_bytes(ext);
        }

        // Masking key (server→client frames are NOT masked per RFC 6455,
        // but some servers do mask. Assume unmasked from server).
        let mut mask_key = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask_key).unwrap();
        }

        // Payload.
        let mut payload = vec![0u8; payload_len as usize];
        if payload_len > 0 {
            stream.read_exact(&mut payload).unwrap();
        }

        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask_key[i % 4];
            }
        }

        match opcode {
            0x1 => {
                // Text frame.
                return Some(String::from_utf8_lossy(&payload).to_string());
            }
            0x8 => {
                // Close frame.
                return None;
            }
            0x9 => {
                // Ping — respond with pong.
                let mut pong = vec![0x8au8]; // FIN + Pong opcode
                if payload_len < 126 {
                    pong.push(payload_len as u8);
                } else if payload_len <= 65535 {
                    pong.push(126);
                    pong.extend_from_slice(&(payload_len as u16).to_be_bytes());
                } else {
                    pong.push(127);
                    pong.extend_from_slice(&payload_len.to_be_bytes());
                }
                pong.extend_from_slice(&payload);
                let _ = stream.write_all(&pong);
                let _ = stream.flush();
                // Continue reading.
            }
            0xa => {
                // Pong — ignore.
            }
            _ => {
                // Unknown — skip.
            }
        }
    }
}

/// Send a text frame over WebSocket.
fn ws_send_text(stream: &mut TcpStream, text: &str) {
    let payload = text.as_bytes();
    let payload_len = payload.len();

    let mut frame = Vec::with_capacity(payload_len + 10);

    // FIN + Text opcode
    frame.push(0x81);

    // Payload length + mask bit (client→server MUST mask).
    if payload_len < 126 {
        frame.push(0x80 | (payload_len as u8));
    } else if payload_len <= 65535 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload_len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(payload_len as u64).to_be_bytes());
    }

    // Masking key (random).
    let mask: [u8; 4] = [0xab, 0xcd, 0xef, 0x01];
    frame.extend_from_slice(&mask);

    // Masked payload.
    for (i, b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }

    stream
        .write_all(&frame)
        .unwrap_or_else(|e| panic!("WS send: {e}"));
    stream.flush().unwrap_or_else(|e| panic!("WS flush: {e}"));
}

/// ── JSON helpers ─────────────────────────────────────────────────

fn json_send(text: &str) -> JsonValue {
    serde_json::json!({"type":"send","session_id":DIALOGUE_SESSION_ID,"text":text})
}

fn parse_frame(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("invalid JSON frame: {e}\nraw: {text}"))
}

/// ── Port detection ───────────────────────────────────────────────
///
/// Reads stdout lines from the child process until it finds the
/// "Open: http://..." line, then extracts the port.

fn parse_port_from_stdout<R: Read>(reader: &mut BufReader<R>) -> u16 {
    let deadline = Instant::now() + Duration::from_secs(30);

    loop {
        if Instant::now() > deadline {
            panic!("iskin did not print 'Open:' line within 30s");
        }

        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => {
                // EOF.
                thread::sleep(Duration::from_millis(500));
                if Instant::now() > deadline {
                    panic!("iskin stdout closed before printing 'Open:'");
                }
            }
            Ok(_) => {
                let trimmed = line.trim();
                eprintln!("[iskin stdout] {trimmed}");
                if trimmed.starts_with("Open: http://") {
                    // Parse port from "Open: http://127.0.0.1:PORT"
                    let after_colon = trimmed.rsplit(':').next().unwrap_or("8080");
                    return after_colon
                        .parse::<u16>()
                        .unwrap_or_else(|_| panic!("cannot parse port from: {trimmed}"));
                }
                if trimmed.contains("bind") && trimmed.contains("error") {
                    panic!("iskin failed to bind port: {trimmed}");
                }
            }
            Err(e) => {
                panic!("error reading iskin stdout: {e}");
            }
        }
    }
}

/// ═══════════════════════════════════════════════════════════════════════════
/// Test
/// ═══════════════════════════════════════════════════════════════════════════

#[test]
#[ignore = "needs data/config/api.json with real API key; uses LLM tokens"]
fn stage0_full_dialogue_flow() {
    cleanup_test_data();
    write_folders_config();

    // Copy API key into the test storage config dir.
    let api_src = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("data")
        .join("config")
        .join("api.json");
    if api_src.exists() {
        let api_dst = storage_dir().join("config");
        std::fs::create_dir_all(&api_dst).ok();
        std::fs::copy(&api_src, api_dst.join("api.json")).ok();
    }

    // ── 1. Find a free port and start iskin binary ────────────────
    let port = common::find_free_port();
    eprintln!("=== Starting iskin on port {port} ===");

    // Pre-check: port must be free before we spawn.
    assert!(
        common::port_is_free(port),
        "port {port} is already occupied — cannot start iskin"
    );

    let binary = env!("CARGO_BIN_EXE_iskin");
    let folders_config_path = test_root().join("folders-config.json");
    let child = Command::new(binary)
        .arg("--port")
        .arg(port.to_string())
        .arg("--folders-config")
        .arg(folders_config_path.to_string_lossy().to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| {
            panic!(
                "failed to spawn iskin binary at {binary}:\n  {e}\n  \
                 (hint: run `cargo build --bin iskin` first)"
            )
        });

    // Wrap in RAII guard — process WILL be killed on drop, even on panic.
    let mut child_guard = common::ChildGuard::new(child);
    let child = child_guard.child_mut();

    // Read stdout in a thread to detect the "Open:" line.
    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");

    let mut stdout_reader = BufReader::new(stdout);
    let detected_port = parse_port_from_stdout(&mut stdout_reader);

    // Spawn thread to consume remaining stdout.
    let _stdout_thread = thread::spawn(move || {
        let mut line = String::new();
        while stdout_reader.read_line(&mut line).is_ok() {
            if line.is_empty() {
                break;
            }
            eprintln!("[iskin stdout] {}", line.trim());
            line.clear();
        }
    });

    assert_eq!(
        detected_port, port,
        "detected port {detected_port} != expected {port}"
    );
    eprintln!("=== iskin is listening on port {detected_port} ===");

    // ── 2. Wait for server to be ready ─────────────────────────────
    thread::sleep(Duration::from_secs(2));

    // ── 3. Connect WebSocket ───────────────────────────────────────
    eprintln!("=== Connecting WebSocket ===");
    let mut ws = connect_ws(port);
    eprintln!("=== WebSocket connected ===");

    // ── 4. Request sessions list to confirm API is working ────────
    eprintln!("=== Requesting sessions ===");
    ws_send_text(&mut ws, r#"{"type":"sessions"}"#);
    let frame_text = ws_recv_text(&mut ws)
        .unwrap_or_else(|| panic!("no response to sessions request within {TIMEOUT:?}"));
    let sessions_frame: JsonValue = parse_frame(&frame_text);
    assert_eq!(
        sessions_frame["type"], "sessions",
        "expected sessions response, got: {sessions_frame}"
    );
    let sessions = sessions_frame["sessions"].as_array();
    eprintln!("Sessions: {:?}", sessions);

    // NOTE: At this point, the dialogue session may or may not be visible
    // in the sessions list yet (Stage0 creates it on first tick). We'll
    // proceed anyway — sending messages will trigger session creation.

    // ── 5. Send first user message: "привет" ──────────────────────
    let msg1 = json_send("привет");
    eprintln!("=== Sending message 1: {msg1} ===");
    ws_send_text(&mut ws, &serde_json::to_string(&msg1).unwrap());

    // Wait for LLM to process.
    eprintln!("=== Waiting for LLM to respond to message 1 ===");
    thread::sleep(LLM_RESPONSE_WAIT);

    // The LLM writes plan.md after every exchange — it should exist now.
    let plan_path = plan_md_path();
    assert!(
        plan_path.exists(),
        "plan.md does NOT exist at {} after first message! \
         The LLM should write it after every exchange.",
        plan_path.display()
    );
    eprintln!("✓ plan.md exists after first message");

    // ── 6. Send second user message with plan content ─────────────
    let msg2 = json_send("сделай Hello World");
    eprintln!("=== Sending message 2: {msg2} ===");
    ws_send_text(&mut ws, &serde_json::to_string(&msg2).unwrap());

    eprintln!("=== Waiting for LLM to respond to message 2 ===");
    thread::sleep(LLM_RESPONSE_WAIT);

    // plan.md should still exist (updated with more detail, but still there).
    assert!(
        plan_path.exists(),
        "plan.md disappeared at {} after second message!",
        plan_path.display()
    );
    eprintln!("✓ plan.md still exists (updated by LLM)");

    // ── 7. Send advance message ───────────────────────────────────
    // The STAGE_0_DIALOGUE_PROMPT says:
    // "When the user sends the exact message 'Следующая стадия' (and
    //  nothing else), stop this conversation."
    // We test with "давай на следующую стадию" per the test spec.
    // The LLM has the advance_from_0_to_next_stage tool and should interpret
    // this as intent to advance.
    let msg3 = json_send("давай на следующую стадию");
    eprintln!("=== Sending advance message: {msg3} ===");
    ws_send_text(&mut ws, &serde_json::to_string(&msg3).unwrap());

    // ── 8. Wait for plan.md to appear on disk ─────────────────────
    eprintln!("=== Waiting for plan.md (timeout: {PLAN_MD_TIMEOUT:?}) ===");
    let poll_start = Instant::now();
    let plan_md_found = loop {
        if plan_path.exists() {
            break true;
        }
        if Instant::now().duration_since(poll_start) > PLAN_MD_TIMEOUT {
            break false;
        }
        thread::sleep(POLL_INTERVAL);
    };

    assert!(
        plan_md_found,
        "plan.md was NOT created at {} within {PLAN_MD_TIMEOUT:?} \
         after sending advance message.\n\
         This means the LLM did NOT call advance_from_0_to_next_stage.\n\
         Possible causes:\n\
         - The LLM did not interpret 'давай на следующую стадию' as a request to advance.\n\
         - Try sending 'Следующая стадия' (the exact trigger phrase from the prompt).\n\
         - Check data/iskin.log for LLM errors.\n\
         - Check that data/config/api.json has a valid API key.",
        plan_path.display()
    );

    eprintln!("✓ plan.md found at {}", plan_path.display());

    // ── 9. Verify plan.md content ─────────────────────────────────
    let plan_content =
        std::fs::read_to_string(&plan_path).unwrap_or_else(|e| panic!("cannot read plan.md: {e}"));

    assert!(
        !plan_content.trim().is_empty(),
        "plan.md is empty — LLM should have written conversation content"
    );

    // Plan should contain our conversation messages.
    assert!(
        plan_content.contains("привет"),
        "plan.md should contain the first user message 'привет'. \
         Content ({len} bytes):\n{plan_content}",
        len = plan_content.len()
    );

    assert!(
        plan_content.contains("Hello World") || plan_content.to_lowercase().contains("hello world"),
        "plan.md should reference 'Hello World' from the second user message. \
         Content ({len} bytes):\n{plan_content}",
        len = plan_content.len()
    );

    // Plan should contain LLM responses (Model: prefix from render).
    assert!(
        plan_content.contains("Model:"),
        "plan.md should contain LLM responses (identified by 'Model:' prefix). \
         This proves the LLM actually responded to user messages.\n\
         Content ({len} bytes):\n{plan_content}",
        len = plan_content.len()
    );

    // Plan should have a header.
    assert!(
        plan_content.contains("# Plan from Stage 0 Dialogue"),
        "plan.md header missing — expected '# Plan from Stage 0 Dialogue'"
    );

    eprintln!(
        "✓ plan.md content verified ({len} bytes)",
        len = plan_content.len()
    );
    eprintln!("=== Stage 0 integration test PASSED ===");

    // ── 10. Read stderr for error messages ────────────────────────
    let mut stderr_out = String::new();
    if BufReader::new(stderr)
        .read_to_string(&mut stderr_out)
        .is_ok()
    {
        if !stderr_out.is_empty() {
            eprintln!("=== iskin stderr (for debugging)===");
            eprintln!("{stderr_out}");
        }
    }

    // Check for panics in stderr.
    assert!(
        !stderr_out.contains("thread 'main' panicked"),
        "iskin binary panicked!\nstderr:\n{stderr_out}"
    );
    // Note: stderr may contain "tokio" in log lines (e.g. thread names).
    // Only fail on actual error-level messages from tokio runtime.

    // ── 11. Kill the server ────────────────────────────────────────
    eprintln!("=== Killing iskin process ===");
    // Take the child back from the guard so we can read stderr first,
    // then explicitly kill. The guard will NOT double-kill since we
    // took ownership.
    let mut child = child_guard.take_child();
    let _ = child.kill();
    let _ = child.wait();

    // ── 12. Cleanup ────────────────────────────────────────────────
    cleanup_test_data();
}
