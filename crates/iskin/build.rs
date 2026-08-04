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
                            panic!(
                                "build.rs: cannot copy {} -> {}: {e}",
                                path.display(),
                                dest.display()
                            );
                        }
                        println!("cargo:rerun-if-changed={}", path.display());
                    }
                }
            }
            Err(e) => {
                panic!(
                    "build.rs: cannot read prompts directory {}: {e}",
                    prompts_src.display()
                );
            }
        }
    }
}
