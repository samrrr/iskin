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
        println!("cargo:warning=webui: npm not found ({error}) -- Web UI won't be available");
        return Ok(());
    }

    // Install dependencies if TypeScript is missing. No `--silent` so npm's
    // own error (network/proxy) stays visible instead of being swallowed.
    if !webui.join("node_modules").join("typescript").exists() {
        let install = Command::new(&npm_cmd)
            .args(["install", "--include=dev"])
            .current_dir(&webui)
            .status();
        match install {
            Ok(s) if s.success() => {}
            Ok(s) => {
                println!(
                    "cargo:warning=webui: `{npm_cmd} install` failed (exit code {}) -- Web UI will not be available",
                    s.code().unwrap_or(-1)
                );
                return Ok(());
            }
            Err(error) => {
                println!(
                    "cargo:warning=webui: cannot run `{npm_cmd} install`: {error} -- Web UI will not be available"
                );
                return Ok(());
            }
        }
    }

    // Compile TypeScript via npm (cross-platform: npm resolves `tsc` on Unix,
    // `tsc.cmd` on Windows). On failure we WARN and skip the Web UI instead
    // of failing the whole build -- the core binary does not depend on it.
    let build = Command::new(&npm_cmd)
        .args(["run", "build"])
        .current_dir(&webui)
        .status();
    match build {
        Ok(s) if s.success() => {}
        Ok(s) => {
            println!(
                "cargo:warning=webui: `{npm_cmd} run build` (tsc) failed (exit code {}) -- Web UI will not be available",
                s.code().unwrap_or(-1)
            );
            return Ok(());
        }
        Err(error) => {
            println!(
                "cargo:warning=webui: cannot run `{npm_cmd} run build`: {error} -- Web UI will not be available"
            );
            return Ok(());
        }
    }

    // tsc must have emitted the bundle; if not, skip the Web UI rather than
    // fail the whole build (seen on Windows where tsc exits 0 without output).
    let main_js = webui.join("dist").join("main.js");
    if !main_js.exists() {
        println!(
            "cargo:warning=webui: tsc ran but did not emit {} -- Web UI will not be available",
            main_js.display()
        );
        return Ok(());
    }

    // Content-hash main.js and style.css.
    let hash_file = |path: &Path| -> Result<String, Box<dyn std::error::Error>> {
        let mut content = Vec::new();
        std::fs::File::open(path)?.read_to_end(&mut content)?;
        Ok(hex::encode(&Sha256::digest(&content)[..4]))
    };

    let js_hash = hash_file(&main_js)?;
    let hashed_js = webui.join("dist").join(format!("main.{js_hash}.js"));
    std::fs::rename(&main_js, &hashed_js)?;

    let style_css = webui.join("style.css");
    let css_hash = hash_file(&style_css)?;
    let hashed_css = webui.join("dist").join(format!("style.{css_hash}.css"));
    std::fs::copy(&style_css, &hashed_css)?;

    // Remove stale hashed style.css files from previous builds.
    for entry in std::fs::read_dir(webui.join("dist"))? {
        let dir_entry = entry?;
        let name = dir_entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("style.")
            && name.ends_with(".css")
            && name != format!("style.{css_hash}.css")
        {
            // Best-effort cleanup: a stale file left behind is harmless.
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
