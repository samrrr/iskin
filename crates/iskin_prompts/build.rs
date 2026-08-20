//! Build-time validation: every `pub const ... PROMPT: &str` that includes
//! `{TOOLS}`-adjacent patterns must contain the `{TOOLS}` placeholder.
//!
//! This prevents regressions where a system prompt intended for tool-using
//! sessions forgets the placeholder and tools become invisible to the LLM.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let src_path = manifest_dir.join("src").join("lib.rs");

    let source = match fs::read_to_string(&src_path) {
        Ok(s) => s,
        Err(e) => {
            println!("cargo:warning=iskin_prompts/build.rs: cannot read {src_path:?}: {e}");
            return Ok(());
        }
    };

    // Find all `pub const ... = ...` blocks that reference tools.
    // A prompt is a "tool-using prompt" if its content mentions "Tools"
    // or "tool" in a section header or description context.
    let consts = extract_pub_consts(&source);

    for (name, value) in &consts {
        if is_tool_related_prompt(value) && !value.contains("{TOOLS}") {
            // Emit a compile error -- this prompt appears to be tool-related
            // but is missing the {TOOLS} placeholder.
            return Err(format!(
                "BUILD ERROR: prompt constant `{name}` appears to reference \
                 tools but is missing the `{{TOOLS}}` placeholder.\n\
                 \n\
                 Add `{{TOOLS}}` to the prompt template so tools are visible to the LLM.\n\
                 \n\
                 Prompt prefix: {:.200}...",
                &value[..value.len().min(200)]
            )
            .into());
        }
    }

    // Also verify: if a prompt contains {TOOLS}, ensure it has tool-related context.
    for (name, value) in &consts {
        if value.contains("{TOOLS}") && !is_tool_related_prompt(value) {
            println!(
                "cargo:warning=iskin_prompts/build.rs: `{name}` contains \
                 `{{TOOLS}}` but doesn't appear to be tool-related. \
                 Consider removing `{{TOOLS}}` or adding tool instructions."
            );
        }
    }

    Ok(())
}

/// Extract `pub const NAME: &str = r#"..."#;` declarations from source text.
fn extract_pub_consts(source: &str) -> Vec<(String, String)> {
    let mut results = Vec::new();
    let mut pos = 0;

    while let Some(start) = source[pos..].find("pub const ") {
        let abs_start = pos + start;
        let remaining = &source[abs_start..];

        // Find the constant name.
        let after_pub = &remaining["pub const ".len()..];
        let colon = match after_pub.find(':') {
            Some(i) => i,
            None => {
                pos = abs_start + 1;
                continue;
            }
        };
        let name = after_pub[..colon].trim().to_string();

        // Find the string value -- look for `= r#"` or `= "`.
        let after_colon = &after_pub[colon + 1..];
        let equals = match after_colon.find('=') {
            Some(i) => i,
            None => {
                pos = abs_start + 1;
                continue;
            }
        };
        let after_equals = &after_colon[equals + 1..].trim_start();

        // Extract the raw or regular string.
        let (value, consumed) = if after_equals.starts_with("r#\"") {
            extract_raw_string(after_equals)
        } else if after_equals.starts_with('"') {
            extract_regular_string(after_equals)
        } else {
            // Not a string constant -- skip.
            (None, 1)
        };

        if let Some(v) = value {
            results.push((name.clone(), v));
        }

        pos = abs_start + consumed.max(1) + name.len() + 1;
    }

    results
}

/// Extract a raw string literal `r#"..."#` from input starting with `r#"`.
fn extract_raw_string(input: &str) -> (Option<String>, usize) {
    // Count the number of `#` after `r`.
    let hash_count = input[1..].chars().take_while(|c| *c == '#').count();
    let prefix_len = 1 + hash_count + 1; // r + ### + "

    let close_marker = format!("\"{}", "#".repeat(hash_count));
    let rest = &input[prefix_len..];

    let end = match rest.find(&close_marker) {
        Some(i) => i,
        None => return (None, input.len()),
    };

    let content = rest[..end].to_string();
    let consumed = prefix_len + end + close_marker.len();
    (Some(content), consumed)
}

/// Extract a regular string `"..."` from input starting with `"`.
fn extract_regular_string(input: &str) -> (Option<String>, usize) {
    let chars: Vec<char> = input.chars().collect();
    let mut content = String::new();
    let mut i = 1; // skip opening quote
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                // Escaped char -- skip the backslash and the next char.
                i += 2;
            }
            '"' => {
                return (Some(content), i + 1);
            }
            c => {
                content.push(c);
                i += 1;
            }
        }
    }
    (None, input.len())
}

/// Check whether a prompt contains tool-related instructions (heuristic).
fn is_tool_related_prompt(prompt: &str) -> bool {
    let lower = prompt.to_lowercase();
    // Only flag prompts that explicitly have a "## Tools" or "# Tools"
    // section header expecting the {TOOLS} placeholder.
    // This avoids false positives from prompts that mention tool names
    // in examples or action descriptions.
    lower.contains("## tools") || lower.contains("# tools")
}
