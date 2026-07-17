use std::io;
use std::process::Command;

fn main() {
    let webui = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("webui");

    // Re-run if webui sources change. Print early regardless of npm availability,
    // so that if npm becomes available later, build.rs re-runs.
    if !webui.join("package.json").exists() {
        return; // no web UI sources
    }
    println!(
        "cargo:rerun-if-changed={}",
        webui.join("src/main.ts").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        webui.join("tsconfig.json").display()
    );

    // Detect npm — try `npm`, then `npm.cmd` (Windows).
    let (npm_cmd, npm_check) = find_command("npm");
    if let Err(e) = npm_check {
        println!(
            "cargo:warning=webui: npm not found ({}) — Web UI won't be available",
            e
        );
        return;
    }

    // npm install (only if node_modules missing)
    if !webui.join("node_modules").exists() {
        let status = Command::new(&npm_cmd)
            .args(["install", "--include=dev", "--silent"])
            .current_dir(&webui)
            .status();
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => {
                println!(
                    "cargo:warning=webui: npm install failed (exit code {}) — Web UI won't be available",
                    s.code().unwrap_or(-1)
                );
                return;
            }
            Err(e) => {
                println!(
                    "cargo:warning=webui: npm install failed ({}) — Web UI won't be available",
                    e
                );
                return;
            }
        }
    }

    // Detect npx — try `npx`, then `npx.cmd` (Windows).
    let (npx_cmd, _npx_check) = find_command("npx");

    // npx tsc
    match Command::new(&npx_cmd)
        .args(["tsc"])
        .current_dir(&webui)
        .status()
    {
        Ok(s) if s.success() => {} // tsc succeeded
        Ok(s) => {
            println!(
                "cargo:warning=webui: tsc failed (exit code {}) — Web UI won't be available",
                s.code().unwrap_or(-1)
            );
        }
        Err(e) => {
            println!(
                "cargo:warning=webui: tsc failed ({}) — Web UI won't be available",
                e
            );
        }
    }
}

/// Try `{name}`, then `{name}.cmd` (Windows). Returns the working command name
/// and the result of `{name} --version`.
fn find_command(name: &str) -> (String, io::Result<std::process::ExitStatus>) {
    // Try bare name first.
    match Command::new(name).arg("--version").status() {
        Ok(s) if s.success() => return (name.to_string(), Ok(s)),
        Ok(s) => {
            return (
                name.to_string(),
                Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!(
                        "{} --version exited with code {}",
                        name,
                        s.code().unwrap_or(-1)
                    ),
                )),
            );
        }
        Err(_) => {} // fall through to .cmd
    }

    let cmd_name = format!("{}.cmd", name);
    match Command::new(&cmd_name).arg("--version").status() {
        Ok(s) if s.success() => (cmd_name, Ok(s)),
        Ok(s) => (
            cmd_name.clone(),
            Err(io::Error::new(
                io::ErrorKind::Other,
                format!(
                    "{} --version exited with code {}",
                    cmd_name,
                    s.code().unwrap_or(-1)
                ),
            )),
        ),
        Err(e) => (name.to_string(), Err(e)),
    }
}
