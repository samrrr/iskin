//! Transcript types — accumulated chat history for reasoning streams.
//!
//! A transcript is a persistent chat between the model, tools, and the system.
//! Facts are drip-fed into the transcript as system messages between turns,
//! per the Fact Feed design (`docs/design/fact-feed.md`).

use serde::{Deserialize, Serialize};

use crate::FactId;

/// One entry in a stream's transcript — the accumulated chat history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub role: TranscriptRole,
    pub content: String,
    /// Unix timestamp in seconds.
    pub timestamp: i64,
    /// FactIds of facts injected in this entry (only for System entries with facts).
    pub injected_fact_ids: Vec<FactId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TranscriptRole {
    System,
    User,
    Model,
    ModelThinking,
    Tool,
}

/// Full transcript for a reasoning stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transcript {
    pub entries: Vec<TranscriptEntry>,
    /// Pinned context entries — always at the top, never compacted away.
    pub pinned: Vec<TranscriptEntry>,
    pub goal: String,
}

impl Transcript {
    /// Render the transcript as a prompt for the LLM — compacted from the top if needed.
    pub fn render_for_llm(&self, max_tokens: usize) -> String {
        let mut lines: Vec<String> = Vec::new();

        // Pinned context first.
        for entry in &self.pinned {
            let role_prefix = role_prefix(entry.role);
            lines.push(format!("{role_prefix} {}", entry.content));
        }

        // Goal.
        lines.push(format!("GOAL: {}", self.goal));

        // Chronological entries (newest at the bottom).
        for entry in &self.entries {
            let role_prefix = role_prefix(entry.role);
            lines.push(format!("{role_prefix} {}", entry.content));
            // Blank line between turns.
            lines.push(String::new());
        }

        let full = lines.join("\n");

        // Compaction: truncate from the top if the prompt is too long.
        // Crude byte-based approximation; tokens ≈ bytes / 4 → bytes ≈ tokens × 4.
        let max_bytes = max_tokens.saturating_mul(4);
        if full.len() > max_bytes && max_bytes > 0 {
            // Keep the goal line — compact entries after it.
            let goal_marker = "GOAL:";
            let goal_idx = full.find(goal_marker).unwrap_or(0);
            let goal_line_end = full[goal_idx..]
                .find('\n')
                .map(|idx| goal_idx + idx + 1)
                .unwrap_or(full.len());
            let prefix = &full[..goal_line_end];
            let entries = &full[goal_line_end..];
            let entries_max = max_bytes.saturating_sub(prefix.len());
            if entries.len() > entries_max && entries_max > 0 {
                let start = entries.len() - entries_max;
                let safe_start = entries[start..]
                    .find('\n')
                    .map(|offset| start + offset + 1)
                    .unwrap_or(start);
                let compaction_note = format!(
                    "[... {} older messages compacted ...]\n",
                    entries[..safe_start].lines().count()
                );
                format!("{}{}{}", prefix, compaction_note, &entries[safe_start..])
            } else {
                full
            }
        } else {
            full
        }
    }

    /// Last N bytes of the transcript — for the FactFeed query LLM.
    pub fn tail(&self, bytes: usize) -> String {
        let full = self.render_for_llm(usize::MAX);
        if full.len() <= bytes {
            full
        } else {
            let start = full.len() - bytes;
            // Byte-slicing can split multi-byte UTF-8 characters; walk
            // forward to the next valid char boundary if needed.
            let mut idx = start;
            while idx < full.len() && !full.is_char_boundary(idx) {
                idx += 1;
            }
            if idx >= full.len() {
                full[start..].to_string() // fallback: at end of string
            } else {
                full[idx..].to_string()
            }
        }
    }

    /// Push an entry onto the transcript and return its index.
    pub fn push(&mut self, entry: TranscriptEntry) {
        self.entries.push(entry);
    }
}

fn role_prefix(role: TranscriptRole) -> &'static str {
    match role {
        TranscriptRole::System => "System:",
        TranscriptRole::User => "User:",
        TranscriptRole::Model => "Model:",
        TranscriptRole::ModelThinking => "Thinking:",
        TranscriptRole::Tool => "Tool:",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FactId;

    fn current_timestamp() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    #[test]
    fn transcript_render_includes_goal_and_entries_in_order() {
        let ts = current_timestamp();
        let transcript = Transcript {
            pinned: vec![],
            goal: "Fix the build error".to_string(),
            entries: vec![
                TranscriptEntry {
                    role: TranscriptRole::Model,
                    content: "I will read Cargo.toml".to_string(),
                    timestamp: ts,
                    injected_fact_ids: vec![],
                },
                TranscriptEntry {
                    role: TranscriptRole::Tool,
                    content: "Cargo.toml: [package]\nname = \"iskin\"\nversion = \"0.1.0\""
                        .to_string(),
                    timestamp: ts + 1,
                    injected_fact_ids: vec![],
                },
            ],
        };

        let rendered = transcript.render_for_llm(usize::MAX);

        assert!(rendered.contains("GOAL: Fix the build error"));
        assert!(rendered.contains("Model: I will read Cargo.toml"));
        assert!(rendered.contains("Tool: Cargo.toml: [package]"));
        // Goal comes before model entry.
        let goal_pos = rendered.find("GOAL:").unwrap();
        let model_pos = rendered.find("Model:").unwrap();
        assert!(
            goal_pos < model_pos,
            "goal must appear before model entries"
        );

        // Model entry comes before tool entry.
        let model_pos2 = rendered.find("Model:").unwrap();
        let tool_pos = rendered.find("Tool:").unwrap();
        assert!(model_pos2 < tool_pos);
    }

    #[test]
    fn transcript_pinned_entries_appear_before_goal() {
        let ts = current_timestamp();
        let transcript = Transcript {
            pinned: vec![TranscriptEntry {
                role: TranscriptRole::System,
                content: "Always use clippy before committing".to_string(),
                timestamp: ts,
                injected_fact_ids: vec![],
            }],
            goal: "Write a test".to_string(),
            entries: vec![TranscriptEntry {
                role: TranscriptRole::Model,
                content: "I will write a test".to_string(),
                timestamp: ts + 1,
                injected_fact_ids: vec![],
            }],
        };

        let rendered = transcript.render_for_llm(usize::MAX);

        let pinned_pos = rendered.find("Always use clippy").unwrap();
        let goal_pos = rendered.find("GOAL:").unwrap();
        assert!(pinned_pos < goal_pos, "pinned entries must be before goal");
        assert!(rendered.contains("Model: I will write a test"));
    }

    #[test]
    fn transcript_tail_returns_last_n_bytes() {
        let ts = current_timestamp();
        let transcript = Transcript {
            pinned: vec![],
            goal: "Test goal".to_string(),
            entries: vec![TranscriptEntry {
                role: TranscriptRole::Model,
                content: "I think I should read the file".to_string(),
                timestamp: ts,
                injected_fact_ids: vec![],
            }],
        };

        let full = transcript.tail(10_000);
        let tail = transcript.tail(50);
        assert!(tail.len() <= 50);
        assert!(!tail.is_empty());
        // tail should contain the end of the full text
        assert!(full.ends_with(&tail[..tail.len().min(full.len())]));
    }

    #[test]
    fn transcript_compaction_truncates_from_top() {
        let ts = current_timestamp();
        let mut entries = Vec::new();
        for i in 0..100 {
            entries.push(TranscriptEntry {
                role: TranscriptRole::Model,
                content: format!("This is a long thinking block number {i} with lots of padding text to fill up space in the prompt"),
                timestamp: ts + i,
                injected_fact_ids: vec![],
            });
        }

        let transcript = Transcript {
            pinned: vec![],
            goal: "Test goal".to_string(),
            entries,
        };

        // Use a tiny token limit to force compaction.
        let compacted = transcript.render_for_llm(100);
        // Should be compacted — the older messages are dropped.
        assert!(compacted.contains("older messages compacted"));
        // Should still contain the goal.
        assert!(compacted.contains("GOAL: Test goal"));
    }

    #[test]
    fn transcript_with_injected_fact_ids_preserves_them() {
        let ts = current_timestamp();
        let fact_ids = vec![FactId(1), FactId(2), FactId(3)];
        let entry = TranscriptEntry {
            role: TranscriptRole::System,
            content: "RELEVANT FACTS:\n- fact one\n- fact two".to_string(),
            timestamp: ts,
            injected_fact_ids: fact_ids.clone(),
        };

        let transcript = Transcript {
            pinned: vec![],
            goal: "Test".to_string(),
            entries: vec![entry],
        };

        let rendered = transcript.render_for_llm(usize::MAX);
        assert!(rendered.contains("RELEVANT FACTS"));
        assert_eq!(transcript.entries[0].injected_fact_ids, fact_ids);
    }

    #[test]
    fn transcript_model_then_tool_then_system_order() {
        let ts = current_timestamp();
        let transcript = Transcript {
            pinned: vec![],
            goal: "Order test".to_string(),
            entries: vec![
                TranscriptEntry {
                    role: TranscriptRole::Model,
                    content: "model entry".to_string(),
                    timestamp: ts,
                    injected_fact_ids: vec![],
                },
                TranscriptEntry {
                    role: TranscriptRole::Tool,
                    content: "tool entry".to_string(),
                    timestamp: ts + 1,
                    injected_fact_ids: vec![],
                },
                TranscriptEntry {
                    role: TranscriptRole::System,
                    content: "system entry".to_string(),
                    timestamp: ts + 2,
                    injected_fact_ids: vec![FactId(10)],
                },
            ],
        };

        let rendered = transcript.render_for_llm(usize::MAX);
        let model_pos = rendered.find("Model: model entry").unwrap();
        let tool_pos = rendered.find("Tool: tool entry").unwrap();
        let system_pos = rendered.find("System: system entry").unwrap();
        assert!(model_pos < tool_pos);
        assert!(tool_pos < system_pos);
    }
}
