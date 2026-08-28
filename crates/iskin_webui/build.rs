use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

/// Copy `src` over `dst` so a reader never sees a partial file.
///
/// The temp name carries the pid: two build-script runs (cargo runs this script
/// more than once per build, and an IDE can run its own build in parallel)
/// never share a temp file, and `rename` replaces the destination atomically.
fn publish_file(src: &Path, dst: &Path) -> io::Result<()> {
    let tmp = temp_path(dst);
    std::fs::copy(src, &tmp)?;
    std::fs::rename(&tmp, dst)
}

/// Same guarantee as [`publish_file`], for content generated in memory.
fn publish_bytes(bytes: &[u8], dst: &Path) -> io::Result<()> {
    let tmp = temp_path(dst);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, dst)
}

fn temp_path(dst: &Path) -> PathBuf {
    let name = dst
        .file_name()
        .map_or_else(|| "asset".to_string(), |n| n.to_string_lossy().into_owned());
    dst.with_file_name(format!(".{name}.{}.tmp", std::process::id()))
}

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

    println!("cargo:rerun-if-changed={}", webui.join("src").display());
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

    // ══ HTML shell check ══
    //
    // The markup now lives in `src/ui.tsx`; index.html is only a shell. What
    // still has to hold is that the shell can host the app at all -- a missing
    // mount point or script tag is a blank page with no error anywhere.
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
            (
                "id=\"root\"",
                "React mount point -- without it nothing renders",
            ),
            (
                "dist/main.js",
                "module script tag -- without it no code loads",
            ),
            ("style.css", "stylesheet link"),
            ("</body>", "closing body tag"),
            ("</html>", "closing html tag"),
        ];

        let mut missing = Vec::new();
        for (needle, desc) in &required {
            if !html.contains(needle) {
                missing.push(format!("  MISSING: '{}' -- {desc}", needle));
            }
        }

        if !missing.is_empty() {
            return Err(format!(
                "webui/index.html is structurally broken. Required parts missing:\n{}\n\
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
    // (removes a stale/broken node_modules first). Check for the actual entry
    // files, not just the directories, so a broken install is caught and
    // reinstalled rather than silently skipped.
    //
    // `--include=dev` is not redundant: with NODE_ENV=production npm defaults to
    // `omit=dev`, which not only skips devDependencies but prunes the ones
    // already installed. Both tools we need are devDependencies, so without
    // this flag such an environment produces an empty node_modules and a build
    // that fails while npm reports success.
    let tsc_js = webui
        .join("node_modules")
        .join("typescript")
        .join("lib")
        .join("tsc.js");
    let esbuild_js = webui
        .join("node_modules")
        .join("esbuild")
        .join("bin")
        .join("esbuild");
    if !tsc_js.exists() || !esbuild_js.exists() {
        let status = Command::new(&npm_cmd)
            .args(["ci", "--include=dev"])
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

    // Compile into OUT_DIR: it is private to this build-script run, so two runs
    // never see each other's half-written output. Nothing outside is touched
    // until the finished files are published below.
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").map_err(|e| format!("OUT_DIR: {e}"))?);
    let staging = out_dir.join("webui");
    std::fs::create_dir_all(&staging)?;

    // Both tools are invoked as `node <entry.js>`, never through a PATH lookup
    // or an npm shim: on Windows a Microsoft Store `tsc.exe` stub sits on PATH
    // and exits 0 without compiling anything.
    //
    // Two tools, two jobs: tsc type-checks (esbuild strips types without
    // checking them, so skipping this would let type errors reach the browser),
    // esbuild bundles (React ships CJS only -- it cannot be loaded by a browser
    // unbundled).
    let tsconfig = webui.join("tsconfig.json");
    let status = Command::new(&node_cmd)
        .arg(&tsc_js)
        .arg("--noEmit")
        .arg("--project")
        .arg(&tsconfig)
        .current_dir(&webui)
        .status()
        .map_err(|error| format!("webui: cannot run `{node_cmd} tsc.js`: {error}"))?;
    if !status.success() {
        return Err(format!(
            "webui: tsc type check failed (exit code {})",
            status.code().unwrap_or(-1)
        )
        .into());
    }

    // `--define:process.env.NODE_ENV` is mandatory, not an optimisation: React's
    // CJS entry branches on it, and an unreplaced `process` reference throws in
    // a browser.
    let bundle = staging.join("main.js");
    let bundle_status = Command::new(&node_cmd)
        .arg(&esbuild_js)
        .arg(webui.join("src").join("main.tsx"))
        .arg("--bundle")
        .arg("--format=esm")
        .arg("--target=es2020")
        .arg("--minify")
        .arg("--define:process.env.NODE_ENV=\"production\"")
        .arg(format!("--outfile={}", bundle.display()))
        .current_dir(&webui)
        .status()
        .map_err(|error| format!("webui: cannot run `{node_cmd} esbuild`: {error}"))?;
    if !bundle_status.success() {
        return Err(format!(
            "webui: esbuild failed (exit code {})",
            bundle_status.code().unwrap_or(-1)
        )
        .into());
    }

    // A silent exit-0 without a bundle means esbuild found no entry point.
    let main_js = bundle;
    if !main_js.exists() {
        return Err(format!(
            "webui: esbuild did not emit {} -- check webui/src/main.tsx",
            main_js.display()
        )
        .into());
    }

    // Publish next to the executable: the binary then carries its Web UI with
    // it instead of reading out of the source tree at runtime (see api.rs).
    // OUT_DIR is `<target>/[<triple>/]<profile>/build/<pkg>-<hash>/out`, so the
    // directory holding the exe is three levels up.
    let exe_dir = out_dir
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .ok_or("cannot derive the executable directory from OUT_DIR")?;
    let publish_dir = exe_dir.join("webui");
    std::fs::create_dir_all(&publish_dir)?;

    // Content-hash main.js and style.css.
    //
    // Everything below must be idempotent: cargo can run this script more than
    // once for the same build, and an IDE (rust-analyzer running `cargo check`)
    // can run it concurrently with a manual `cargo build`. Two runs hash the
    // same sources, so they write identical bytes under identical names -- and
    // every write lands atomically, so a browser mid-load never sees a torn
    // file.
    let hash_file = |path: &Path| -> Result<String, Box<dyn std::error::Error>> {
        let mut content = Vec::new();
        std::fs::File::open(path)?.read_to_end(&mut content)?;
        Ok(hex::encode(&Sha256::digest(&content)[..4]))
    };

    let js_hash = hash_file(&main_js)?;
    let hashed_js = format!("main.{js_hash}.js");
    publish_file(&main_js, &publish_dir.join(&hashed_js))?;

    let style_css = webui.join("style.css");
    let css_hash = hash_file(&style_css)?;
    let hashed_css = format!("style.{css_hash}.css");
    publish_file(&style_css, &publish_dir.join(&hashed_css))?;

    // index.html sits next to the assets now, so its references lose the
    // `dist/` prefix and gain the content hashes.
    let index_html = std::fs::read_to_string(webui.join("index.html"))?;
    let hashed_index = index_html
        .replace("style.css", &hashed_css)
        .replace("dist/main.js", &hashed_js);
    publish_bytes(hashed_index.as_bytes(), &publish_dir.join("index.html"))?;

    // Remove assets left by *previous* builds, plus temp files from a build that
    // was killed mid-publish. Concurrent runs agree on which names are current,
    // so neither deletes what the other just wrote.
    let current = [hashed_js, hashed_css];
    for entry in std::fs::read_dir(&publish_dir)? {
        let dir_entry = entry?;
        let name = dir_entry.file_name().to_string_lossy().into_owned();
        let is_asset = (name.starts_with("main.") && name.ends_with(".js"))
            || (name.starts_with("style.") && name.ends_with(".css"));
        let is_abandoned_temp = name.starts_with('.') && name.ends_with(".tmp");
        if (is_asset && !current.contains(&name)) || is_abandoned_temp {
            // Best-effort: a stale file left behind is harmless, and on Windows
            // it may still be locked by a browser holding it open.
            std::fs::remove_file(dir_entry.path()).ok();
        }
    }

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
