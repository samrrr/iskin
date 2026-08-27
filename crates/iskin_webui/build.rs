use std::io::{self, Read};
use std::path::Path;
use std::process::Command;

use sha2::{Digest, Sha256};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // `CARGO_MANIFEST_DIR` points at `crates/iskin_webui`; the webui assets
    // live two levels up, in `<repo-root>/webui`.
    let webui = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or(
            "cannot resolve the workspace root (webui lives two levels above CARGO_MANIFEST_DIR)",
        )?
        .join("webui");

    if !webui.join("package.json").exists() {
        return Ok(());
    }

    println!(
        "cargo:rerun-if-changed={}",
        webui.join("src/main.ts").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        webui.join("tsconfig.json").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        webui.join("index.html").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        webui.join("style.css").display()
    );

    // ══ HTML integrity check ══
    {
        let html_path = webui.join("index.html");
        let css_path = webui.join("style.css");

        if !css_path.exists() {
            return Err(
                "webui/style.css is missing -- HTML references it via <link>. \
                 Run `git checkout webui/style.css` or restore the file."
                    .into(),
            );
        }

        let html = std::fs::read_to_string(&html_path)
            .map_err(|error| format!("cannot read webui/index.html: {error}"))?;

        let required = [
            ("</head>", "closing head tag"),
            ("<body>", "opening body tag"),
            ("</body>", "closing body tag"),
            ("</html>", "closing html tag"),
            (
                "<header>",
                "opening header -- contains connection dot and API base",
            ),
            ("</header>", "closing header"),
            (
                "id=\"message-input\"",
                "message input -- user can't send messages without it",
            ),
            ("id=\"send-button\"", "send button"),
            ("id=\"content-area\"", "content area -- streams render here"),
            ("id=\"stream-list\"", "stream list -- session navigation"),
            ("id=\"tab-live\"", "Live tab"),
            ("id=\"tab-transcript\"", "Transcript tab"),
            ("id=\"status-line\"", "status line -- errors shown here"),
        ];

        let mut missing = Vec::new();
        for (tag, desc) in &required {
            if !html.contains(tag) {
                missing.push(format!("  MISSING: '{}' -- {desc}", tag));
            }
        }

        if !missing.is_empty() {
            return Err(format!(
                "webui/index.html is structurally broken. Required elements missing:\n{}\n\
                 The Web UI will show a blank page. Fix webui/index.html and rebuild.",
                missing.join("\n")
            )
            .into());
        }
    }

    // Detect npm -- try `npm`, then `npm.cmd` (Windows).
    let (npm_cmd, npm_check) = find_command("npm");
    if let Err(error) = npm_check {
        return Err(format!("webui: npm not found ({error}) -- the Web UI is required").into());
    }

    // `npm ci` gives a clean, deterministic install from package-lock.json
    // (removes a stale/broken node_modules first). Check for the actual
    // compiler entry file, not just the directory, so a broken install is
    // caught and reinstalled rather than silently skipped.
    if !webui
        .join("node_modules")
        .join("typescript")
        .join("lib")
        .join("tsc.js")
        .exists()
    {
        let status = Command::new(&npm_cmd)
            .args(["ci"])
            .current_dir(&webui)
            .status()
            .map_err(|error| format!("webui: cannot run `{npm_cmd} ci`: {error}"))?;
        if !status.success() {
            return Err(format!(
                "webui: `{npm_cmd} ci` failed (exit code {}) -- check network/proxy",
                status.code().unwrap_or(-1)
            )
            .into());
        }
    }

    // Detect node -- try `node`, then `node.cmd` (Windows).
    let (node_cmd, node_check) = find_command("node");
    if let Err(error) = node_check {
        return Err(format!("webui: node not found ({error}) -- the Web UI is required").into());
    }

    // Run the TypeScript compiler directly via `node lib/tsc.js`, bypassing
    // the npm/npx shim and PATH resolution (which can hit a Windows Store
    // `tsc.exe` stub that exits 0 without compiling anything).
    let tsc_js = webui
        .join("node_modules")
        .join("typescript")
        .join("lib")
        .join("tsc.js");
    let tsconfig = webui.join("tsconfig.json");
    let status = Command::new(&node_cmd)
        .arg(&tsc_js)
        .arg("--project")
        .arg(&tsconfig)
        .current_dir(&webui)
        .status()
        .map_err(|error| format!("webui: cannot run `{node_cmd} tsc.js`: {error}"))?;
    if !status.success() {
        return Err(format!(
            "webui: tsc failed (exit code {})",
            status.code().unwrap_or(-1)
        )
        .into());
    }

    // tsc must have emitted the bundle; a silent exit-0 without dist/main.js
    // means the compiler found no input files (tsconfig include/outDir).
    // NOTE: this check is only trustworthy because the hashing step below
    // *copies* main.js instead of moving it -- see the comment there.
    let main_js = webui.join("dist").join("main.js");
    if !main_js.exists() {
        return Err(format!(
            "webui: tsc did not emit {} -- check webui/tsconfig.json (include/outDir) and webui/src/",
            main_js.display()
        )
        .into());
    }

    // Content-hash main.js and style.css.
    //
    // Everything below must be idempotent: cargo can run this script more than
    // once for the same build, and an IDE (rust-analyzer running `cargo check`)
    // can run it concurrently with a manual `cargo build`. Two runs must be
    // able to step through here in any order without breaking each other, so
    // nothing here may *remove* a file another run still needs.
    let hash_file = |path: &Path| -> Result<String, Box<dyn std::error::Error>> {
        let mut content = Vec::new();
        std::fs::File::open(path)?.read_to_end(&mut content)?;
        Ok(hex::encode(&Sha256::digest(&content)[..4]))
    };

    // Copy, never rename: `dist/main.js` is tsc's own output and the file the
    // existence check above looks for. Renaming it away made every later run
    // accuse tsc of not emitting anything.
    let js_hash = hash_file(&main_js)?;
    let hashed_js = webui.join("dist").join(format!("main.{js_hash}.js"));
    std::fs::copy(&main_js, &hashed_js)?;

    let style_css = webui.join("style.css");
    let css_hash = hash_file(&style_css)?;
    let hashed_css = webui.join("dist").join(format!("style.{css_hash}.css"));
    std::fs::copy(&style_css, &hashed_css)?;

    // Remove hashed assets left by *previous* builds. Concurrent runs of this
    // script hash the same sources, so they agree on which names are current
    // and neither deletes what the other just wrote.
    let current = [
        format!("main.{js_hash}.js"),
        format!("style.{css_hash}.css"),
    ];
    for entry in std::fs::read_dir(webui.join("dist"))? {
        let dir_entry = entry?;
        let name = dir_entry.file_name().to_string_lossy().into_owned();
        // `main.js` is not a hashed asset -- it is the compiler's output.
        let is_hashed_asset =
            (name.starts_with("main.") && name.ends_with(".js") && name != "main.js")
                || (name.starts_with("style.") && name.ends_with(".css"));
        if is_hashed_asset && !current.contains(&name) {
            // Best-effort cleanup: a stale file left behind is harmless, and on
            // Windows it may be locked by a browser still holding it open.
            std::fs::remove_file(dir_entry.path()).ok();
        }
    }

    let index_html = std::fs::read_to_string(webui.join("index.html"))?;
    let hashed_index = index_html
        .replace("style.css", &format!("style.{css_hash}.css"))
        .replace("dist/main.js", &format!("main.{js_hash}.js"));
    std::fs::write(webui.join("dist").join("index.html"), hashed_index)?;

    Ok(())
}

/// Locate `name` on PATH, falling back to `name.cmd` (Windows). Returns the
/// working command and a probe result (an error if neither variant runs).
fn find_command(name: &str) -> (String, io::Result<std::process::ExitStatus>) {
    match Command::new(name).arg("--version").status() {
        Ok(s) if s.success() => return (name.to_string(), Ok(s)),
        Ok(s) => {
            return (
                name.to_string(),
                Err(io::Error::other(format!(
                    "{name} --version exited with code {}",
                    s.code().unwrap_or(-1)
                ))),
            )
        }
        Err(_) => {}
    }
    let cmd_name = format!("{name}.cmd");
    match Command::new(&cmd_name).arg("--version").status() {
        Ok(s) if s.success() => (cmd_name, Ok(s)),
        Ok(s) => (
            cmd_name.clone(),
            Err(io::Error::other(format!(
                "{cmd_name} --version exited with code {}",
                s.code().unwrap_or(-1)
            ))),
        ),
        Err(error) => (name.to_string(), Err(error)),
    }
}
