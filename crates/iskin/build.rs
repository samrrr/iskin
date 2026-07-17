use std::process::Command;

fn main() {
    // Compile TypeScript web UI — same as cmake's add_custom_command.
    let webui = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("webui");

    if !webui.join("package.json").exists() {
        return; // no web UI sources
    }

    let has_npm = Command::new("npm").arg("--version").output().is_ok();
    if !has_npm {
        println!("cargo:warning=webui: npm not found — Web UI won't be available");
        return;
    }

    // npm install (only if node_modules missing)
    if !webui.join("node_modules").exists() {
        let status = Command::new("npm")
            .args(["install", "--include=dev", "--silent"])
            .current_dir(&webui)
            .status();
        match status {
            Ok(s) if s.success() => {}
            _ => {
                println!("cargo:warning=webui: npm install failed — Web UI won't be available");
                return;
            }
        }
    }

    // npx tsc
    match Command::new("npx")
        .args(["tsc"])
        .current_dir(&webui)
        .status()
    {
        Ok(s) if s.success() => {
            println!(
                "cargo:rerun-if-changed={}",
                webui.join("src/main.ts").display()
            );
            println!(
                "cargo:rerun-if-changed={}",
                webui.join("tsconfig.json").display()
            );
        }
        _ => {
            println!("cargo:warning=webui: tsc failed — Web UI won't be available");
        }
    }
}
