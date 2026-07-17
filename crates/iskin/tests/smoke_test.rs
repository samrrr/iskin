use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[test]
#[ignore = "LLM tokens — run: cargo test --test smoke_test -- --ignored"]
fn demo_runs_and_reaches_llm() {
    // 1. Find the binary
    let binary = env!("CARGO_BIN_EXE_iskin");

    // 2. Run it (requires config.user in project root with api_key)
    let child = Command::new(binary)
        .current_dir(env!("CARGO_MANIFEST_DIR")) // project root for config.user
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to spawn iskin");

    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let output = child
            .wait_with_output()
            .expect("failed to read child output");
        tx.send(output).expect("failed to send child output");
    });

    let timeout = Duration::from_secs(120);
    let output = rx
        .recv_timeout(timeout)
        .unwrap_or_else(|_| panic!("iskin timed out after {timeout:?}"));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // 3. Verify it didn't crash
    // The demo might fail to create hello-world (LLM might pick wrong actions)
    // but it should at least:
    // a) parse config.user
    // b) call ingress (fact extraction)
    // c) not panic

    // The binary prints these markers:
    assert!(
        stdout.contains("iskin demo:"),
        "binary didn't start: {}",
        stderr
    );
    assert!(
        stdout.contains("[ingress]") || stdout.contains("extracting facts"),
        "ingress didn't run. stdout: {}",
        stdout
    );
    assert!(
        stdout.contains("step 1") || stdout.contains("step failed"),
        "no pipeline steps ran. stdout: {}",
        stdout
    );

    // It should NOT contain a panic
    assert!(
        !stderr.contains("thread 'main' panicked"),
        "binary panicked: {}",
        stderr
    );

    // Output should record process exit status
    assert!(
        output.status.success(),
        "binary exited with non-zero code: {status}\nstdout: {stdout}\nstderr: {stderr}",
        status = output.status
    );
}
