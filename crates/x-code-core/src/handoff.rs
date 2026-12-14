//! Clean Handoff Sanitizer.
//!
//! Applies `X-Code`'s human-like handoff philosophy to a canonical
//! [`Transcript<Common>`]:
//! - Keeps user prompts, assistant prose, images, and core coding actions
//!   (`Write`, `Edit`, `MultiEdit`, `Patch`, `Bash`, and optionally `Read`).
//! - Drops internal `Thinking` blocks.
//! - Drops non-core / agent-specific / MCP tools (`Tool::Other`) along with
//!   their paired `ToolResult` blocks.
//! - Repairs orphaned `ToolUse` calls (e.g. from Ctrl+C interruption) so the
//!   target provider never rejects the resumed session with HTTP 400.
//! - Removes empty turns and merges consecutive turns of the same [`Role`].

use std::collections::HashSet;

use crate::ir::{Block, Message, Role, Tool, ToolOutput};
use crate::traits::{Common, Transcript};

/// Controls what survives cross-agent handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct HandoffPolicy {
    /// Keep `Block::Thinking` blocks (default: `false`).
    pub keep_thinking: bool,
    /// Keep `Tool::Other` (MCP, subagent, agent-specific tools) (default: `false`).
    pub keep_non_core_tools: bool,
    /// Keep `Tool::Read` calls alongside edits and shell execution (default: `true`).
    pub keep_read_tools: bool,
    /// Keep `Tool::WebSearch` and `Tool::WebFetch` calls (default: `true`).
    pub keep_web_tools: bool,
    /// Keep `Tool::Todo` calls (default: `true`).
    pub keep_todo_tools: bool,
    /// Keep `Tool::Question` interactive Q&A calls (default: `true`).
    pub keep_question_tools: bool,
    /// Insert synthetic `[interrupted]` results for unanswered `ToolUse` calls (default: `true`).
    pub repair_orphan_tool_uses: bool,
    /// Merge consecutive turns that end up with the same [`Role`] after filtering (default: `true`).
    pub merge_adjacent_roles: bool,
}

impl Default for HandoffPolicy {
    fn default() -> Self {
        Self::clean_handoff()
    }
}

impl HandoffPolicy {
    /// Default Clean Handoff policy: prompts + replies + core edits/exec/read;
    /// strips thinking and agent-specific/MCP tools.
    #[must_use]
    pub const fn clean_handoff() -> Self {
        Self {
            keep_thinking: false,
            keep_non_core_tools: false,
            keep_read_tools: true,
            keep_web_tools: true,
            keep_todo_tools: true,
            keep_question_tools: true,
            repair_orphan_tool_uses: true,
            merge_adjacent_roles: true,
        }
    }

    /// Returns `true` if the given [`Tool`] should be kept under this policy.
    #[must_use]
    pub const fn allows_tool(&self, tool: &Tool) -> bool {
        match tool {
            Tool::Write { .. }
            | Tool::Edit { .. }
            | Tool::MultiEdit { .. }
            | Tool::Patch { .. }
            | Tool::Bash { .. } => true,
            Tool::Read { .. } => self.keep_read_tools,
            Tool::WebSearch { .. } | Tool::WebFetch { .. } => self.keep_web_tools,
            Tool::Todo { .. } => self.keep_todo_tools,
            Tool::Question { .. } => self.keep_question_tools,
            Tool::Other { .. } => self.keep_non_core_tools,
        }
    }
}

/// Applies `policy` to a canonical transcript, returning a clean handoff copy.
#[must_use]
pub fn apply(transcript: &Transcript<Common>, policy: &HandoffPolicy) -> Transcript<Common> {
    // 1. Identify which ToolUse IDs are kept vs dropped.
    let mut kept_tool_ids: HashSet<&str> = HashSet::new();
    for msg in &transcript.body {
        for block in &msg.content {
            if let Block::ToolUse { id, tool } = block
                && policy.allows_tool(tool)
            {
                kept_tool_ids.insert(id.as_str());
            }
        }
    }

    // 2. Filter blocks inside each message and drop now-empty turns.
    let mut filtered: Vec<Message> = Vec::with_capacity(transcript.body.len());
    for msg in &transcript.body {
        let mut blocks = Vec::with_capacity(msg.content.len());
        for block in &msg.content {
            match block {
                Block::Text { text } => {
                    if !text.trim().is_empty() {
                        blocks.push(Block::Text { text: text.clone() });
                    }
                }
                Block::Thinking { text } => {
                    if policy.keep_thinking && !text.trim().is_empty() {
                        blocks.push(Block::Thinking { text: text.clone() });
                    }
                }
                Block::ToolUse { id, tool } => {
                    if policy.allows_tool(tool) {
                        blocks.push(Block::ToolUse {
                            id: id.clone(),
                            tool: tool.clone(),
                        });
                    }
                }
                Block::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    if kept_tool_ids.contains(tool_use_id.as_str()) {
                        blocks.push(Block::ToolResult {
                            tool_use_id: tool_use_id.clone(),
                            content: content.clone(),
                            is_error: *is_error,
                        });
                    }
                }
                Block::Image { media_type, data } => {
                    blocks.push(Block::Image {
                        media_type: media_type.clone(),
                        data: data.clone(),
                    });
                }
            }
        }

        if !blocks.is_empty() {
            filtered.push(Message {
                role: msg.role,
                content: blocks,
                timestamp: msg.timestamp,
                model: msg.model.clone(),
                stop_reason: msg.stop_reason.clone(),
            });
        }
    }

    // 3. Merge adjacent messages sharing the same role before checking tool pairing
    //    so split assistant/user turns collapse cleanly.
    let merged = if policy.merge_adjacent_roles {
        merge_adjacent(filtered)
    } else {
        filtered
    };

    // 4. Repair any kept ToolUse whose ToolResult is missing (e.g. interrupted turn).
    let repaired = if policy.repair_orphan_tool_uses {
        repair_orphans(&merged)
    } else {
        merged
    };

    let final_body = if policy.merge_adjacent_roles {
        merge_adjacent(repaired)
    } else {
        repaired
    };

    Transcript::new(transcript.meta.clone(), final_body)
}

fn merge_adjacent(messages: Vec<Message>) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    for msg in messages {
        if let Some(last) = out.last_mut()
            && last.role == msg.role
        {
            last.content.extend(msg.content);
            last.timestamp = msg.timestamp;
            if msg.model.is_some() {
                last.model = msg.model;
            }
            if msg.stop_reason.is_some() {
                last.stop_reason = msg.stop_reason;
            }
            continue;
        }
        out.push(msg);
    }
    out
}

fn repair_orphans(messages: &[Message]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    let mut idx = 0;

    while idx < messages.len() {
        let msg = &messages[idx];
        out.push(msg.clone());

        if msg.role == Role::Assistant {
            let pending_ids: Vec<&str> = msg
                .content
                .iter()
                .filter_map(|b| match b {
                    Block::ToolUse { id, .. } => Some(id.as_str()),
                    _ => None,
                })
                .collect();

            if !pending_ids.is_empty() {
                let resolved_in_next: HashSet<&str> = messages
                    .get(idx + 1)
                    .filter(|next| next.role == Role::User)
                    .map_or_default(|next| {
                        next.content
                            .iter()
                            .filter_map(|b| match b {
                                Block::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                                _ => None,
                            })
                            .collect()
                    });

                let missing: Vec<Block> = pending_ids
                    .into_iter()
                    .filter(|id| !resolved_in_next.contains(id))
                    .map(|id| Block::ToolResult {
                        tool_use_id: id.to_string(),
                        content: ToolOutput::Text("[interrupted]".to_string()),
                        is_error: true,
                    })
                    .collect();

                if !missing.is_empty() {
                    out.push(Message {
                        role: Role::User,
                        content: missing,
                        timestamp: msg.timestamp,
                        model: None,
                        stop_reason: None,
                    });
                }
            }
        }
        idx += 1;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::Meta;
    use chrono::DateTime;
    use serde_json::json;

    fn sample_meta() -> Meta {
        Meta {
            id: "s1".into(),
            source_harness: None,
            timestamp: DateTime::UNIX_EPOCH,
            cwd: Some("/repo".into()),
            git_branch: None,
            title: None,
            model: None,
            cli_version: None,
        }
    }

    #[test]
    fn clean_handoff_strips_thinking_and_mcp_keeps_core_edits_and_merges_turns() {
        let raw = Transcript::new(
            sample_meta(),
            vec![
                Message {
                    role: Role::User,
                    content: vec![Block::Text {
                        text: "Fix auth bug".into(),
                    }],
                    timestamp: DateTime::UNIX_EPOCH,
                    model: None,
                    stop_reason: None,
                },
                Message {
                    role: Role::Assistant,
                    content: vec![
                        Block::Thinking {
                            text: "secret reasoning".into(),
                        },
                        Block::ToolUse {
                            id: "mcp_1".into(),
                            tool: Tool::Other {
                                name: "mcp__linear__get_issue".into(),
                                input: json!({"id": "ENG-1"}),
                            },
                        },
                    ],
                    timestamp: DateTime::UNIX_EPOCH,
                    model: None,
                    stop_reason: None,
                },
                Message {
                    role: Role::User,
                    content: vec![Block::ToolResult {
                        tool_use_id: "mcp_1".into(),
                        content: ToolOutput::Text("issue details".into()),
                        is_error: false,
                    }],
                    timestamp: DateTime::UNIX_EPOCH,
                    model: None,
                    stop_reason: None,
                },
                Message {
                    role: Role::Assistant,
                    content: vec![
                        Block::Text {
                            text: "Found the issue, editing auth.rs.".into(),
                        },
                        Block::ToolUse {
                            id: "edit_1".into(),
                            tool: Tool::Edit {
                                file_path: "src/auth.rs".into(),
                                old_string: "false".into(),
                                new_string: "true".into(),
                                replace_all: false,
                            },
                        },
                    ],
                    timestamp: DateTime::UNIX_EPOCH,
                    model: None,
                    stop_reason: None,
                },
                Message {
                    role: Role::User,
                    content: vec![Block::ToolResult {
                        tool_use_id: "edit_1".into(),
                        content: ToolOutput::Text("ok".into()),
                        is_error: false,
                    }],
                    timestamp: DateTime::UNIX_EPOCH,
                    model: None,
                    stop_reason: None,
                },
            ],
        );

        let clean = apply(&raw, &HandoffPolicy::clean_handoff());
        assert_eq!(clean.body.len(), 3);
        assert_eq!(clean.body[0].role, Role::User);
        assert_eq!(clean.body[1].role, Role::Assistant);
        assert_eq!(clean.body[2].role, Role::User);
        assert_eq!(clean.body[1].content.len(), 2);
        assert!(
            matches!(clean.body[1].content[1], Block::ToolUse { ref id, .. } if id == "edit_1")
        );
    }

    #[test]
    fn repairs_orphaned_core_tool_use() {
        let raw = Transcript::new(
            sample_meta(),
            vec![
                Message {
                    role: Role::User,
                    content: vec![Block::Text {
                        text: "Run tests".into(),
                    }],
                    timestamp: DateTime::UNIX_EPOCH,
                    model: None,
                    stop_reason: None,
                },
                Message {
                    role: Role::Assistant,
                    content: vec![Block::ToolUse {
                        id: "bash_1".into(),
                        tool: Tool::Bash {
                            command: "cargo test".into(),
                            workdir: None,
                        },
                    }],
                    timestamp: DateTime::UNIX_EPOCH,
                    model: None,
                    stop_reason: None,
                },
            ],
        );

        let clean = apply(&raw, &HandoffPolicy::clean_handoff());
        assert_eq!(clean.body.len(), 3);
        assert_eq!(clean.body[2].role, Role::User);
        assert!(matches!(
            &clean.body[2].content[0],
            Block::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == "bash_1"
        ));
    }

    #[test]
    fn clean_handoff_keeps_question_tools_by_default_and_drops_when_disabled() {
        use crate::ir::{QuestionItem, QuestionOption};

        let raw = Transcript::new(
            sample_meta(),
            vec![
                Message {
                    role: Role::User,
                    content: vec![Block::Text {
                        text: "Build app".into(),
                    }],
                    timestamp: DateTime::UNIX_EPOCH,
                    model: None,
                    stop_reason: None,
                },
                Message {
                    role: Role::Assistant,
                    content: vec![Block::ToolUse {
                        id: "q_1".into(),
                        tool: Tool::Question {
                            questions: vec![QuestionItem {
                                id: Some("q1".into()),
                                header: Some("Stack".into()),
                                question: "Which stack?".into(),
                                options: vec![QuestionOption {
                                    label: "Rust".into(),
                                    description: None,
                                }],
                                multi_select: false,
                            }],
                        },
                    }],
                    timestamp: DateTime::UNIX_EPOCH,
                    model: None,
                    stop_reason: None,
                },
                Message {
                    role: Role::User,
                    content: vec![Block::ToolResult {
                        tool_use_id: "q_1".into(),
                        content: ToolOutput::Text("Rust".into()),
                        is_error: false,
                    }],
                    timestamp: DateTime::UNIX_EPOCH,
                    model: None,
                    stop_reason: None,
                },
            ],
        );

        let kept = apply(&raw, &HandoffPolicy::clean_handoff());
        assert_eq!(kept.body.len(), 3);
        assert!(matches!(
            &kept.body[1].content[0],
            Block::ToolUse {
                tool: Tool::Question { .. },
                ..
            }
        ));

        let mut drop_q = HandoffPolicy::clean_handoff();
        drop_q.keep_question_tools = false;
        let stripped = apply(&raw, &drop_q);
        assert_eq!(stripped.body.len(), 1);
    }
}
