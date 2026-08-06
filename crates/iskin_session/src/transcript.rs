//! Transcript types -- accumulated chat history for reasoning streams.
//!
//! A transcript is a persistent chat between the model, tools, and the system.
//! Facts are drip-fed into the transcript as system messages between turns,
//! per the Fact Feed design (`docs/design/fact-feed.md`).

use crate::session::{Message, MessageVariant};

/// Full transcript for a reasoning stream.
///
/// DEPRECATED: will be replaced by Session (session.rs). Scheduled for removal in M3.4.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Transcript {
    pub entries: Vec<Message>,
    /// Pinned context entries -- always at the top, never compacted away.
    pub pinned: Vec<Message>,
}

impl Transcript {
    /// Render the transcript as structured LLM messages (OpenAI-compatible).
    ///
    /// Pinned context → System. ModelThinking → skipped, propagated as
    /// reasoning_content to the next Assistant message.
    pub fn to_llm_messages(&self) -> Vec<iskin_types::LlmMessage> {
        use iskin_types::traits::{LlmMessage, LlmRole};
        let mut messages: Vec<LlmMessage> = Vec::new();

        // Pinned context → System.
        for msg in &self.pinned {
            messages.push(LlmMessage {
                role: LlmRole::System,
                content: msg.render(),
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: None,
                name: None,
            });
        }

        let mut pending_thinking: Option<String> = None;

        for msg in &self.entries {
            let (role, content, reasoning) = match &msg.variant {
                MessageVariant::System { text } | MessageVariant::Compaction { text } => {
                    (LlmRole::System, text.clone(), None)
                }
                MessageVariant::ModelThinking { text } => {
                    // Don't emit -- hold for the next Assistant message.
                    pending_thinking = Some(text.clone());
                    continue;
                }
                MessageVariant::Facts { items } => {
                    let lines: Vec<String> = items
                        .iter()
                        .map(|item| format!("- {}", item.content))
                        .collect();
                    (
                        LlmRole::System,
                        format!("RELEVANT FACTS:\n{}", lines.join("\n")),
                        None,
                    )
                }
                MessageVariant::User { text } => (LlmRole::User, text.clone(), None),
                MessageVariant::ModelToolCalls { text, tool_calls } => {
                    let reasoning = pending_thinking.take();
                    messages.push(LlmMessage {
                        role: LlmRole::Assistant,
                        content: text.clone(),
                        reasoning_content: reasoning,
                        tool_calls: Some(tool_calls.clone()),
                        tool_call_id: None,
                        name: None,
                    });
                    continue;
                }
                MessageVariant::ModelMessage { text } => {
                    let reasoning = pending_thinking.take();
                    messages.push(LlmMessage {
                        role: LlmRole::Assistant,
                        content: text.clone(),
                        reasoning_content: reasoning,
                        tool_calls: None,
                        tool_call_id: None,
                        name: None,
                    });
                    continue;
                }
                MessageVariant::Tool { text } => (LlmRole::User, text.clone(), None),
                MessageVariant::ToolResult {
                    tool,
                    ok,
                    output,
                    error,
                    ..
                } => {
                    let body = if *ok {
                        format!("Action {}: {}", tool, output)
                    } else {
                        format!(
                            "Action {} error: {}",
                            tool,
                            error.as_deref().unwrap_or("unknown")
                        )
                    };
                    (LlmRole::User, body, None)
                }
            };
            messages.push(LlmMessage {
                role,
                content,
                reasoning_content: reasoning,
                tool_calls: None,
                tool_call_id: None,
                name: None,
            });
        }

        messages
    }

    /// Render the transcript as a prompt for the LLM -- compacted from the top if needed.
    pub fn render_for_llm(&self, max_tokens: usize) -> String {
        let mut lines: Vec<String> = Vec::new();

        // Pinned context first.
        for msg in &self.pinned {
            lines.push(msg.render());
        }

        // Chronological entries (newest at the bottom).
        for msg in &self.entries {
            lines.push(msg.render());
            // Blank line between turns.
            lines.push(String::new());
        }

        let full = lines.join("\n");

        // Compaction: truncate from the top if the prompt is too long.
        // Crude byte-based approximation; tokens ≈ bytes / 4 → bytes ≈ tokens x 4.
        let max_bytes = max_tokens.saturating_mul(4);
        if full.len() > max_bytes && max_bytes > 0 {
            // Keep the goal line -- compact entries after it.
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

    /// Last N bytes of the transcript -- for the FactFeed query LLM.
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

    /// Push a message onto the transcript and return its index.
    ///
    /// The index is auto-assigned from the current entry count so it is
    /// monotonic within this transcript.
    pub fn push(&mut self, variant: MessageVariant) -> u64 {
        let index = self.entries.len() as u64;
        let msg = Message::new(index, variant);
        self.entries.push(msg);
        index
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::FactItem;
    use iskin_types::FactId;

    #[test]
    fn transcript_render_includes_goal_and_entries_in_order() {
        let transcript = Transcript {
            pinned: vec![],
            entries: vec![
                Message::new(
                    0,
                    MessageVariant::System {
                        text: "GOAL: Fix the build error".to_string(),
                    },
                ),
                Message::new(
                    1,
                    MessageVariant::model_message("I will read Cargo.toml".to_string()),
                ),
                Message::new(
                    2,
                    MessageVariant::Tool {
                        text: "Cargo.toml: [package]\nname = \"iskin\"\nversion = \"0.1.0\""
                            .to_string(),
                    },
                ),
            ],
        };

        let rendered = transcript.render_for_llm(usize::MAX);

        assert!(rendered.contains("System: GOAL: Fix the build error"));
        assert!(rendered.contains("Model: I will read Cargo.toml"));
        assert!(rendered.contains("Tool: Cargo.toml: [package]"));
        // System entry (with goal) comes before model entry.
        let system_pos = rendered.find("System:").unwrap();
        let model_pos = rendered.find("Model:").unwrap();
        assert!(
            system_pos < model_pos,
            "system entry must appear before model entries"
        );

        // Model entry comes before tool entry.
        let model_pos2 = rendered.find("Model:").unwrap();
        let tool_pos = rendered.find("Tool:").unwrap();
        assert!(model_pos2 < tool_pos);
    }

    #[test]
    fn transcript_pinned_entries_appear_before_entries() {
        let transcript = Transcript {
            pinned: vec![Message::new(
                0,
                MessageVariant::System {
                    text: "Always use clippy before committing".to_string(),
                },
            )],
            entries: vec![Message::new(
                1,
                MessageVariant::model_message("I will write a test".to_string()),
            )],
        };

        let rendered = transcript.render_for_llm(usize::MAX);

        let pinned_pos = rendered.find("Always use clippy").unwrap();
        let model_pos = rendered.find("Model:").unwrap();
        assert!(
            pinned_pos < model_pos,
            "pinned entries must be before entries"
        );
        assert!(rendered.contains("Model: I will write a test"));
    }

    #[test]
    fn transcript_tail_returns_last_n_bytes() {
        let transcript = Transcript {
            pinned: vec![],
            entries: vec![Message::new(
                0,
                MessageVariant::model_message("I think I should read the file".to_string()),
            )],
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
        let mut entries: Vec<Message> = Vec::new();
        for i in 0..100 {
            entries.push(Message::new(
                i as u64,
                MessageVariant::model_message(format!("This is a long thinking block number {i} with lots of padding text to fill up space in the prompt")),
            ));
        }

        let transcript = Transcript {
            pinned: vec![],
            entries,
        };

        // Use a tiny token limit to force compaction.
        let compacted = transcript.render_for_llm(100);
        // Should be compacted -- the older messages are dropped.
        assert!(compacted.contains("older messages compacted"));
    }

    #[test]
    fn transcript_with_injected_facts_preserves_them() {
        let fact_ids = [FactId(1), FactId(2), FactId(3)];
        let items: Vec<FactItem> = fact_ids
            .iter()
            .map(|fid| FactItem {
                fact_id: fid.0.to_string(),
                content: format!("fact {}", fid.0),
            })
            .collect();

        let entry = Message::new(
            0,
            MessageVariant::Facts {
                items: items.clone(),
            },
        );

        let transcript = Transcript {
            pinned: vec![],
            entries: vec![entry],
        };

        let rendered = transcript.render_for_llm(usize::MAX);
        assert!(rendered.contains("RELEVANT FACTS"));
        // The Facts variant stores items rather than injected_fact_ids directly.
        match &transcript.entries[0].variant {
            MessageVariant::Facts { items: stored } => {
                assert_eq!(stored.len(), 3);
                assert_eq!(stored[0].fact_id, "1");
                // Verify the full fact_id mapping: all three fact IDs
                // must be preserved in order.
                assert!(stored
                    .iter()
                    .enumerate()
                    .all(|(i, f)| f.fact_id == (i + 1).to_string()));
            }
            _ => panic!("expected Facts variant"),
        }
    }

    #[test]
    fn transcript_model_then_tool_then_system_order() {
        let transcript = Transcript {
            pinned: vec![],
            entries: vec![
                Message::new(0, MessageVariant::model_message("model entry".to_string())),
                Message::new(
                    1,
                    MessageVariant::Tool {
                        text: "tool entry".to_string(),
                    },
                ),
                Message::new(
                    2,
                    MessageVariant::System {
                        text: "system entry".to_string(),
                    },
                ),
            ],
        };

        let rendered = transcript.render_for_llm(usize::MAX);
        let model_pos = rendered.find("Model: model entry").unwrap();
        let tool_pos = rendered.find("Tool: tool entry").unwrap();
        let system_pos = rendered.find("System: system entry").unwrap();
        assert!(model_pos < tool_pos);
        assert!(tool_pos < system_pos);
    }

    #[test]
    fn transcript_push_assigns_monotonic_indices() {
        let mut transcript = Transcript {
            entries: vec![],
            pinned: vec![],
        };

        let idx0 = transcript.push(MessageVariant::System {
            text: "first".into(),
        });
        let idx1 = transcript.push(MessageVariant::model_message("second"));
        let idx2 = transcript.push(MessageVariant::Tool {
            text: "third".into(),
        });

        assert_eq!(idx0, 0);
        assert_eq!(idx1, 1);
        assert_eq!(idx2, 2);
        assert_eq!(transcript.entries[0].index, 0);
        assert_eq!(transcript.entries[1].index, 1);
        assert_eq!(transcript.entries[2].index, 2);
    }
}
