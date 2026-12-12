//! Canonical Intermediate Representation (IR) for coding-agent sessions.
//!
//! All four v1 harnesses (`ClaudeCode`, `Codex`, `OpenCode`, `CommandCode`)
//! normalize into [`Meta`] + `Vec<Message>`. Tool results live on
//! [`Role::User`] turns, following the Anthropic Messages convention.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::harness::HarnessId;

/// Session-level metadata shared across all harnesses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    /// Session identifier assigned by the source harness.
    pub id: String,
    /// Which harness produced this session, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_harness: Option<HarnessId>,
    /// When the session started.
    pub timestamp: DateTime<Utc>,
    /// Working directory of the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Active git branch, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    /// Human-readable session title or summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Primary model observed in the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// CLI version that created the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_version: Option<String>,
}

impl Meta {
    /// Returns `self.title` if present, otherwise derives a short title from
    /// the first user prompt in `messages`.
    #[must_use]
    pub fn effective_title(&self, messages: &[Message]) -> Option<String> {
        if let Some(t) = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(t.to_string());
        }
        messages
            .iter()
            .filter(|m| m.role == Role::User)
            .flat_map(|m| &m.content)
            .find_map(|b| match b {
                Block::Text { text } => {
                    let first_line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
                    let mut out = String::new();
                    for (idx, ch) in first_line.chars().enumerate() {
                        if idx >= 72 {
                            out.push('…');
                            break;
                        }
                        out.push(ch);
                    }
                    Some(out)
                }
                _ => None,
            })
    }
}

/// Speaker role of a conversational turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

/// One conversational turn in chronological order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Block>,
    pub timestamp: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
}

/// Why an assistant turn ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Aborted,
    Error,
    Other(String),
}

/// A single content unit inside a [`Message`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    /// Plain user prompt or assistant prose.
    Text { text: String },
    /// Model reasoning/thinking (stripped by default in Clean Handoff).
    Thinking { text: String },
    /// A tool invocation emitted on an assistant turn.
    ToolUse { id: String, tool: Tool },
    /// Result of a prior [`Block::ToolUse`], carried on a user turn.
    ToolResult {
        tool_use_id: String,
        content: ToolOutput,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
    /// Inline base64 image attachment.
    Image { media_type: String, data: String },
}

/// Tool execution output payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolOutput {
    Text(String),
    Json(Value),
}

impl ToolOutput {
    /// Returns a compact text view of the output.
    #[must_use]
    pub fn as_text(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Json(v) => v.to_string(),
        }
    }
}

/// Single find-and-replace operation inside [`Tool::MultiEdit`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditOp {
    pub old_string: String,
    pub new_string: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace_all: bool,
}

/// Single checklist/plan item inside [`Tool::Todo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// Normalized tool invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Tool {
    Write {
        file_path: String,
        content: String,
    },
    Edit {
        file_path: String,
        old_string: String,
        new_string: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replace_all: bool,
    },
    MultiEdit {
        file_path: String,
        edits: Vec<EditOp>,
    },
    /// Multi-file or multi-hunk patch (e.g. Codex `apply_patch`).
    Patch {
        patch: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<String>,
    },
    Bash {
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workdir: Option<String>,
    },
    Read {
        file_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u64>,
    },
    WebSearch {
        query: String,
    },
    WebFetch {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    Todo {
        items: Vec<TodoItem>,
    },
    /// Agent-specific, MCP, subagent, or custom tool.
    Other {
        name: String,
        input: Value,
    },
}

impl Tool {
    /// Returns `true` for direct file-editing or shell-execution actions.
    #[must_use]
    pub const fn is_core_edit_or_exec(&self) -> bool {
        matches!(
            self,
            Self::Write { .. }
                | Self::Edit { .. }
                | Self::MultiEdit { .. }
                | Self::Patch { .. }
                | Self::Bash { .. }
        )
    }

    /// Returns `true` for all core coding tools (including `Read`, `WebSearch`, `WebFetch`, and `Todo`).
    #[must_use]
    pub const fn is_core(&self) -> bool {
        self.is_core_edit_or_exec()
            || matches!(
                self,
                Self::Read { .. }
                    | Self::WebSearch { .. }
                    | Self::WebFetch { .. }
                    | Self::Todo { .. }
            )
    }

    /// Canonical display name of the tool.
    #[must_use]
    pub fn canonical_name(&self) -> &str {
        match self {
            Self::Write { .. } => "Write",
            Self::Edit { .. } => "Edit",
            Self::MultiEdit { .. } => "MultiEdit",
            Self::Patch { .. } => "Patch",
            Self::Bash { .. } => "Bash",
            Self::Read { .. } => "Read",
            Self::WebSearch { .. } => "WebSearch",
            Self::WebFetch { .. } => "WebFetch",
            Self::Todo { .. } => "Todo",
            Self::Other { name, .. } => name.as_str(),
        }
    }

    /// Converts the tool into `(name, json_object_input)` in Anthropic/Claude
    /// `snake_case` convention. Always guarantees `input` is a JSON object.
    #[must_use]
    pub fn to_claude_shape(&self) -> (String, Value) {
        match self {
            Self::Write { file_path, content } => (
                "Write".into(),
                json!({
                    "file_path": file_path,
                    "content": content,
                }),
            ),
            Self::Edit {
                file_path,
                old_string,
                new_string,
                replace_all,
            } => {
                let mut obj = serde_json::Map::new();
                obj.insert("file_path".into(), Value::String(file_path.clone()));
                obj.insert("old_string".into(), Value::String(old_string.clone()));
                obj.insert("new_string".into(), Value::String(new_string.clone()));
                if *replace_all {
                    obj.insert("replace_all".into(), Value::Bool(true));
                }
                ("Edit".into(), Value::Object(obj))
            }
            Self::MultiEdit { file_path, edits } => (
                "MultiEdit".into(),
                json!({
                    "file_path": file_path,
                    "edits": edits,
                }),
            ),
            Self::Patch { patch, files } => (
                "ApplyPatch".into(),
                json!({
                    "patch": patch,
                    "files": files,
                }),
            ),
            Self::Bash { command, workdir } => {
                let mut obj = serde_json::Map::new();
                obj.insert("command".into(), Value::String(command.clone()));
                if let Some(w) = workdir {
                    obj.insert("workdir".into(), Value::String(w.clone()));
                }
                ("Bash".into(), Value::Object(obj))
            }
            Self::Read {
                file_path,
                offset,
                limit,
            } => {
                let mut obj = serde_json::Map::new();
                obj.insert("file_path".into(), Value::String(file_path.clone()));
                if let Some(o) = offset {
                    obj.insert("offset".into(), json!(o));
                }
                if let Some(l) = limit {
                    obj.insert("limit".into(), json!(l));
                }
                ("Read".into(), Value::Object(obj))
            }
            Self::WebSearch { query } => ("WebSearch".into(), json!({ "query": query })),
            Self::WebFetch { url, prompt } => {
                let mut obj = serde_json::Map::new();
                obj.insert("url".into(), Value::String(url.clone()));
                if let Some(p) = prompt {
                    obj.insert("prompt".into(), Value::String(p.clone()));
                }
                ("WebFetch".into(), Value::Object(obj))
            }
            Self::Todo { items } => ("TodoWrite".into(), json!({ "todos": items })),
            Self::Other { name, input } => {
                let obj_input = if input.is_object() {
                    input.clone()
                } else {
                    json!({ "input": input })
                };
                (name.clone(), obj_input)
            }
        }
    }
}

fn normalize_web_or_todo(lower: &str, input: &Value) -> Option<Tool> {
    match lower {
        "websearch" | "web_search" | "search_web" => {
            str_field(input, &["query", "q"]).map(|query| Tool::WebSearch { query })
        }
        "webfetch" | "web_fetch" | "read_url_content" | "fetch_url" => {
            str_field(input, &["url", "uri", "Url"]).map(|url| Tool::WebFetch {
                url,
                prompt: str_field(input, &["prompt"]),
            })
        }
        "todowrite" | "todo_write" | "update_steps" | "update_plan" => {
            extract_todo_items(input).map(|items| Tool::Todo { items })
        }
        _ => None,
    }
}

/// Normalize a tool name and JSON input (supporting `snake_case` and `camelCase`
/// key variants across Claude Code, `OpenCode`, and Command Code) into [`Tool`].
#[must_use]
pub fn normalize_tool(name: &str, input: Value) -> Tool {
    let lower = name.trim().to_ascii_lowercase();
    if let Some(tool) = normalize_web_or_todo(&lower, &input) {
        return tool;
    }
    match lower.as_str() {
        "write" | "write_file" | "writefile" | "create_file" => {
            if let (Some(file_path), Some(content)) = (
                str_field(&input, &["file_path", "filePath", "path"]),
                str_field(&input, &["content", "contents", "text"]),
            ) {
                return Tool::Write { file_path, content };
            }
        }
        "edit" | "edit_file" | "editfile" | "str_replace" | "replace" => {
            if let (Some(file_path), Some(old_string), Some(new_string)) = (
                str_field(&input, &["file_path", "filePath", "path"]),
                str_field(
                    &input,
                    &["old_string", "oldString", "old_text", "oldText", "old_str"],
                ),
                str_field(
                    &input,
                    &["new_string", "newString", "new_text", "newText", "new_str"],
                ),
            ) {
                let replace_all = bool_field(&input, &["replace_all", "replaceAll"]);
                return Tool::Edit {
                    file_path,
                    old_string,
                    new_string,
                    replace_all,
                };
            }
        }
        "multiedit" | "multi_edit" => {
            if let (Some(file_path), Some(edits_val)) = (
                str_field(&input, &["file_path", "filePath", "path"]),
                input.get("edits").and_then(Value::as_array),
            ) {
                let mut edits = Vec::with_capacity(edits_val.len());
                let mut valid = !edits_val.is_empty();
                for item in edits_val {
                    if let (Some(old_string), Some(new_string)) = (
                        str_field(item, &["old_string", "oldString", "old_text", "oldText"]),
                        str_field(item, &["new_string", "newString", "new_text", "newText"]),
                    ) {
                        edits.push(EditOp {
                            old_string,
                            new_string,
                            replace_all: bool_field(item, &["replace_all", "replaceAll"]),
                        });
                    } else {
                        valid = false;
                        break;
                    }
                }
                if valid {
                    return Tool::MultiEdit { file_path, edits };
                }
            }
        }
        "applypatch" | "apply_patch" => {
            if let Some(patch) = str_field(&input, &["patch", "input"]) {
                let files = input
                    .get("files")
                    .and_then(Value::as_array)
                    .map_or_default(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    });
                return Tool::Patch { patch, files };
            }
        }
        "bash" | "shell" | "shell_command" | "exec_command" | "run_command" => {
            if let Some(command) = extract_shell_command(&input) {
                let workdir = str_field(&input, &["workdir", "cwd", "working_directory"]);
                return Tool::Bash { command, workdir };
            }
        }
        "read" | "read_file" | "readfile" | "view_file" => {
            if let Some(file_path) = str_field(&input, &["file_path", "filePath", "path"]) {
                let offset = u64_field(&input, &["offset", "start_line", "startLine"]);
                let limit = u64_field(&input, &["limit", "line_count", "lineCount"]);
                return Tool::Read {
                    file_path,
                    offset,
                    limit,
                };
            }
        }
        _ => {}
    }

    Tool::Other {
        name: name.to_string(),
        input,
    }
}

fn extract_todo_items(input: &Value) -> Option<Vec<TodoItem>> {
    let arr = ["todos", "steps", "plan"]
        .iter()
        .find_map(|k| input.get(*k).and_then(Value::as_array))?;
    let mut items = Vec::with_capacity(arr.len());
    for elem in arr {
        if let Some(content) = str_field(elem, &["content", "title", "step", "text"]) {
            let status = str_field(elem, &["status"]);
            items.push(TodoItem { content, status });
        }
    }
    (!items.is_empty()).then_some(items)
}

fn str_field(obj: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
        .map(ToOwned::to_owned)
}

fn bool_field(obj: &Value, keys: &[&str]) -> bool {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_bool))
        .unwrap_or(false)
}

fn u64_field(obj: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_u64))
}

/// Extracts a shell command string from either a string field (`command`/`cmd`)
/// or an argv array (`["bash", "-lc", "cargo test"]` → `"cargo test"`).
fn extract_shell_command(input: &Value) -> Option<String> {
    if let Some(s) = str_field(input, &["command", "cmd"]) {
        return Some(s);
    }
    let arr = input
        .get("command")
        .or_else(|| input.get("cmd"))
        .and_then(Value::as_array)?;
    let parts: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
    if parts.is_empty() {
        return None;
    }
    if parts.len() == 3
        && matches!(
            parts[0],
            "bash" | "sh" | "zsh" | "/bin/bash" | "/bin/sh" | "/bin/zsh"
        )
        && matches!(parts[1], "-c" | "-lc")
    {
        return Some(parts[2].to_string());
    }
    Some(parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_core_tools_across_naming_conventions() {
        let edit = normalize_tool(
            "edit",
            json!({"filePath": "/a/b.rs", "oldString": "x", "newString": "y", "replaceAll": true}),
        );
        assert_eq!(
            edit,
            Tool::Edit {
                file_path: "/a/b.rs".into(),
                old_string: "x".into(),
                new_string: "y".into(),
                replace_all: true,
            }
        );

        let bash = normalize_tool(
            "exec_command",
            json!({"cmd": ["bash", "-lc", "cargo test"], "workdir": "/repo"}),
        );
        assert_eq!(
            bash,
            Tool::Bash {
                command: "cargo test".into(),
                workdir: Some("/repo".into()),
            }
        );

        let mcp = normalize_tool("mcp__linear__get_issue", json!({"id": "ENG-42"}));
        assert!(!mcp.is_core());
        assert!(matches!(mcp, Tool::Other { .. }));
    }

    #[test]
    fn normalizes_web_and_todo_tools_across_agents() {
        assert_eq!(
            normalize_tool("search_web", json!({"query": "rust trait"})),
            Tool::WebSearch {
                query: "rust trait".into()
            }
        );
        assert_eq!(
            normalize_tool(
                "read_url_content",
                json!({"Url": "https://example.com", "prompt": "summarize"})
            ),
            Tool::WebFetch {
                url: "https://example.com".into(),
                prompt: Some("summarize".into()),
            }
        );
        assert_eq!(
            normalize_tool(
                "update_steps",
                json!({"steps": [{"title": "Step 1", "status": "in_progress"}]})
            ),
            Tool::Todo {
                items: vec![TodoItem {
                    content: "Step 1".into(),
                    status: Some("in_progress".into()),
                }],
            }
        );
        assert_eq!(
            normalize_tool(
                "update_plan",
                json!({"plan": [{"step": "Run tests", "status": "completed"}]})
            ),
            Tool::Todo {
                items: vec![TodoItem {
                    content: "Run tests".into(),
                    status: Some("completed".into()),
                }],
            }
        );
    }
}
