use std::io;
use std::process::Command;

fn main() {
    // Copy prompt files to bin/prompts/ during build.
    let prompts_src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("prompts");
    let prompts_dst = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("bin")
        .join("prompts");

    if prompts_src.is_dir() {
        // Create bin/prompts/ directory.
        if let Err(e) = std::fs::create_dir_all(&prompts_dst) {
            panic!("build.rs: cannot create {}: {e}", prompts_dst.display());
        }
        match std::fs::read_dir(&prompts_src) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().is_some_and(|ext| ext == "md") {
                        let dest = prompts_dst.join(path.file_name().unwrap());
                        if let Err(e) = std::fs::copy(&path, &dest) {
                            panic!("build.rs: cannot copy {} -> {}: {e}", path.display(), dest.display());
                        }
                        println!("cargo:rerun-if-changed={}", path.display());
                    }
                }
            }
            Err(e) => {
                panic!("build.rs: cannot read prompts directory {}: {e}", prompts_src.display());
            }
        }
    }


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
    println!(
        "cargo:rerun-if-changed={}",
        webui.join("index.html").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        webui.join("style.css").display()
    );

    // ══ HTML integrity check ══
    // Must run BEFORE TypeScript — a broken HTML breaks the entire Web UI.
    {
        let html_path = webui.join("index.html");
        let css_path = webui.join("style.css");

        if !css_path.exists() {
            panic!("webui/style.css is missing — HTML references it via <link>. Run `git checkout webui/style.css` or restore the file.");
        }

        let html = std::fs::read_to_string(&html_path)
            .expect("webui/index.html must exist");

        let required = [
            ("</head>", "closing head tag"),
            ("<body>", "opening body tag"),
            ("</body>", "closing body tag"),
            ("</html>", "closing html tag"),
            ("<header>", "opening header — contains connection dot and API base"),
            ("</header>", "closing header"),
            ("id=\"message-input\"", "message input — user can't send messages without it"),
            ("id=\"send-button\"", "send button"),
            ("id=\"content-area\"", "content area — streams render here"),
            ("id=\"stream-list\"", "stream list — session navigation"),
            ("id=\"tab-live\"", "Live tab"),
            ("id=\"tab-transcript\"", "Transcript tab"),
            ("id=\"status-line\"", "status line — errors shown here"),
        ];

        let mut missing = Vec::new();
        for (tag, desc) in &required {
            if !html.contains(tag) {
                missing.push(format!("  MISSING: '{}' — {desc}", tag));
            }
        }

        if !missing.is_empty() {
            panic!(
                "webui/index.html is structurally broken. Required elements missing:\n{}\n\
                The Web UI will show a blank page. Fix webui/index.html and rebuild.",
                missing.join("\n")
            );
        }
    }

    // Detect npm — try `npm`, then `npm.cmd` (Windows).
    let (npm_cmd, npm_check) = find_command("npm");
    if let Err(e) = npm_check {
        println!(
            "cargo:warning=webui: npm not found ({}) — Web UI won't be available",
            e
        );
        return;
    }

    // Path to the real TypeScript compiler entry point. Used both as the
    // install probe and for invocation, so the checks can't drift apart.
    let tsc_js = webui
        .join("node_modules")
        .join("typescript")
        .join("bin")
        .join("tsc");

    // npm install if the real compiler is missing (a bare `node_modules` or
    // even a broken `typescript` dir is not enough).
    if !tsc_js.exists() {
        let status = Command::new(&npm_cmd)
            .args(["install", "--include=dev", "--silent"])
            .current_dir(&webui)
            .status();
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => {
                panic!(
                    "webui: npm install failed (exit code {})",
                    s.code().unwrap_or(-1)
                );
            }
            Err(e) => {
                panic!("webui: npm install failed ({})", e);
            }
        }
    }

    // Run the locally installed TypeScript compiler directly via node.
    // Never use `npx tsc`: it can resolve to the unrelated `tsc` placeholder
    // package from the registry/cache instead of the real compiler.
    if !tsc_js.exists() {
        panic!(
            "webui: typescript is not installed ({} missing); run `npm install --include=dev` in webui/",
            tsc_js.display()
        );
    }
    let (node_cmd, node_check) = find_command("node");
    if let Err(e) = node_check {
        panic!("webui: node not found ({})", e);
    }
    match Command::new(&node_cmd)
        .arg(&tsc_js)
        .current_dir(&webui)
        .status()
    {
        Ok(s) if s.success() => {} // tsc succeeded
        Ok(s) => {
            panic!("webui: tsc failed (exit code {})", s.code().unwrap_or(-1));
        }
        Err(e) => {
            panic!("webui: tsc failed ({})", e);
        }
    }

    // Content-hash main.js and style.css so browsers never serve stale cached files.
    use sha2::Digest;
    use std::io::Read;

    let hash_file = |path: &std::path::Path| -> String {
        let mut content = Vec::new();
        std::fs::File::open(path)
            .unwrap_or_else(|_| panic!("{} must exist after tsc", path.display()))
            .read_to_end(&mut content)
            .unwrap_or_else(|_| panic!("failed to read {}", path.display()));
        hex::encode(&sha2::Sha256::digest(&content)[..4])
    };

    // Hash and rename JS
    let main_js = webui.join("dist").join("main.js");
    let js_hash = hash_file(&main_js);
    let hashed_js = webui.join("dist").join(format!("main.{}.js", js_hash));
    std::fs::rename(&main_js, &hashed_js).expect("rename main.js to hashed");

    // Hash and copy CSS
    let style_css = webui.join("style.css");
    let css_hash = hash_file(&style_css);
    let hashed_css = webui.join("dist").join(format!("style.{}.css", css_hash));
    std::fs::copy(&style_css, &hashed_css).expect("copy style.css to dist");

    // Clean up old hashed CSS files from previous builds
    for entry in std::fs::read_dir(webui.join("dist")).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("style.") && name.ends_with(".css") && name != format!("style.{}.css", css_hash) {
            std::fs::remove_file(entry.path()).ok();
        }
    }

    // Generate dist/index.html from webui/index.html with hashed filenames.
    let index_html = std::fs::read_to_string(webui.join("index.html")).expect("index.html");
    let hashed_index = index_html
        .replace("style.css", &format!("style.{}.css", css_hash))
        .replace("dist/main.js", &format!("main.{}.js", js_hash));
    std::fs::write(webui.join("dist").join("index.html"), hashed_index)
        .expect("write dist/index.html");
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
                Err(io::Error::other(format!(
                    "{} --version exited with code {}",
                    name,
                    s.code().unwrap_or(-1)
                ))),
            );
        }
        Err(_) => {} // fall through to .cmd
    }

    let cmd_name = format!("{}.cmd", name);
    match Command::new(&cmd_name).arg("--version").status() {
        Ok(s) if s.success() => (cmd_name, Ok(s)),
        Ok(s) => (
            cmd_name.clone(),
            Err(io::Error::other(format!(
                "{} --version exited with code {}",
                cmd_name,
                s.code().unwrap_or(-1)
            ))),
        ),
        Err(e) => (name.to_string(), Err(e)),
    }
}
