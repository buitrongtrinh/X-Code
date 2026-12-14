//! Canonical Intermediate Representation (IR) for coding-agent sessions.
//!
//! All four v1 harnesses (`ClaudeCode`, `Codex`, `OpenCode`, `CommandCode`)
//! normalize into [`Meta`] + `Vec<Message>`. Tool results live on
//! [`Role::User`] turns, following the Anthropic Messages convention.

use std::collections::HashMap;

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

/// Single selectable choice inside [`QuestionItem`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Single interactive prompt item inside [`Tool::Question`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub question: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<QuestionOption>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multi_select: bool,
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
    /// Interactive user-choice / clarification prompt.
    Question {
        questions: Vec<QuestionItem>,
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

    /// Returns `true` for all core coding tools (including `Read`, `WebSearch`, `WebFetch`, `Todo`, and `Question`).
    #[must_use]
    pub const fn is_core(&self) -> bool {
        self.is_core_edit_or_exec()
            || matches!(
                self,
                Self::Read { .. }
                    | Self::WebSearch { .. }
                    | Self::WebFetch { .. }
                    | Self::Todo { .. }
                    | Self::Question { .. }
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
            Self::Question { .. } => "Question",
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
            Self::Question { questions } => (
                "AskUserQuestion".into(),
                json!({ "questions": claude_questions_value(questions) }),
            ),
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

fn normalize_web_todo_or_question(lower: &str, input: &Value) -> Option<Tool> {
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
        "askuserquestion"
        | "ask_user_question"
        | "ask_question"
        | "request_user_input"
        | "request_user_input_async"
        | "question" => extract_question_items(input).map(|questions| Tool::Question { questions }),
        _ => None,
    }
}

/// Normalize a tool name and JSON input (supporting `snake_case` and `camelCase`
/// key variants across Claude Code, `OpenCode`, and Command Code) into [`Tool`].
#[must_use]
pub fn normalize_tool(name: &str, input: Value) -> Tool {
    let lower = name.trim().to_ascii_lowercase();
    if let Some(tool) = normalize_web_todo_or_question(&lower, &input) {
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

#[must_use]
pub(crate) fn effective_question_id(q: &QuestionItem, idx: usize) -> String {
    q.id.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("q{}", idx + 1), ToOwned::to_owned)
}

#[must_use]
pub(crate) fn effective_question_header(q: &QuestionItem, idx: usize) -> String {
    q.header
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("Q{}", idx + 1), ToOwned::to_owned)
}

#[must_use]
pub(crate) fn claude_questions_value(questions: &[QuestionItem]) -> Value {
    let arr: Vec<Value> = questions
        .iter()
        .enumerate()
        .map(|(idx, q)| {
            let opts: Vec<Value> = q
                .options
                .iter()
                .map(|opt| {
                    json!({
                        "label": opt.label,
                        "description": opt.description.as_deref().unwrap_or_default(),
                    })
                })
                .collect();
            json!({
                "question": q.question,
                "header": effective_question_header(q, idx),
                "options": opts,
                "multiSelect": q.multi_select,
            })
        })
        .collect();
    Value::Array(arr)
}

pub(crate) fn extract_question_items_from_array(arr: &[Value]) -> Option<Vec<QuestionItem>> {
    let mut items = Vec::with_capacity(arr.len());
    for elem in arr {
        let Some(question) = str_field(elem, &["question", "text", "prompt", "title"])
            .or_else(|| str_field(elem, &["header"]))
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let id = str_field(elem, &["id"]).filter(|s| !s.trim().is_empty());
        let header = str_field(elem, &["header"]).filter(|s| !s.trim().is_empty());
        let multi_select = bool_field(
            elem,
            &["multiSelect", "multi_select", "is_multi_select", "multiple"],
        );
        let options = elem
            .get("options")
            .and_then(Value::as_array)
            .map_or_default(|opt_arr| {
                opt_arr
                    .iter()
                    .filter_map(|opt| match opt {
                        Value::String(s) => {
                            let trimmed = s.trim();
                            (!trimmed.is_empty()).then(|| QuestionOption {
                                label: s.clone(),
                                description: None,
                            })
                        }
                        Value::Object(_) => {
                            let label = str_field(opt, &["label", "title", "text", "value"])
                                .filter(|l| !l.trim().is_empty())?;
                            let description = str_field(opt, &["description", "desc"])
                                .filter(|d| !d.trim().is_empty());
                            Some(QuestionOption { label, description })
                        }
                        _ => None,
                    })
                    .collect()
            });
        items.push(QuestionItem {
            id,
            header,
            question,
            options,
            multi_select,
        });
    }
    (!items.is_empty()).then_some(items)
}

fn extract_question_items(input: &Value) -> Option<Vec<QuestionItem>> {
    let val = input.get("questions")?;
    match val {
        Value::Array(arr) => extract_question_items_from_array(arr),
        Value::String(s) => {
            let parsed: Vec<Value> = serde_json::from_str(s).ok()?;
            extract_question_items_from_array(&parsed)
        }
        _ => None,
    }
}

pub(crate) fn collect_question_tools(messages: &[Message]) -> HashMap<&str, &[QuestionItem]> {
    let mut map = HashMap::new();
    for msg in messages {
        for block in &msg.content {
            if let Block::ToolUse {
                id,
                tool: Tool::Question { questions },
            } = block
                && !id.is_empty()
            {
                map.insert(id.as_str(), questions.as_slice());
            }
        }
    }
    map
}

fn split_multi_answer(raw: &str, q: &QuestionItem) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if !q.multi_select {
        return vec![trimmed.to_string()];
    }
    if q.options.is_empty() {
        return trimmed
            .split(", ")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }

    let mut labels: Vec<&str> = Vec::new();
    for opt in &q.options {
        let lbl = opt.label.as_str();
        if !lbl.is_empty() {
            labels.push(lbl);
            if let Some((base, _)) = lbl.split_once(" — ")
                && !base.is_empty()
            {
                labels.push(base);
            }
        }
    }
    // Prefer longest labels first so prefix-sharing options match deterministically.
    labels.sort_by_key(|l| std::cmp::Reverse(l.len()));
    labels.dedup();

    let mut out = Vec::new();
    let mut rest = trimmed;
    while !rest.is_empty() {
        if let Some(matched) = labels.iter().copied().find(|lbl| {
            rest == *lbl
                || rest
                    .strip_prefix(*lbl)
                    .is_some_and(|after| after.starts_with(", "))
        }) {
            out.push(matched.to_string());
            rest = rest[matched.len()..].trim_start();
            if let Some(after_comma) = rest.strip_prefix(',') {
                rest = after_comma.trim_start();
            } else {
                break;
            }
            continue;
        }

        // Advance to the next ", " that precedes a known option label so commas
        // inside a custom text answer stay intact.
        let mut split_at = None;
        let mut search_from = 0;
        while let Some(rel) = rest[search_from..].find(", ") {
            let pos = search_from + rel;
            let candidate = rest[pos + 2..].trim_start();
            if labels.iter().any(|lbl| {
                candidate == *lbl
                    || candidate
                        .strip_prefix(*lbl)
                        .is_some_and(|after| after.starts_with(", "))
            }) {
                split_at = Some(pos);
                break;
            }
            search_from = pos + 2;
        }

        if let Some(pos) = split_at {
            let head = rest[..pos].trim();
            if !head.is_empty() {
                out.push(head.to_string());
            }
            rest = rest[pos + 2..].trim_start();
        } else {
            out.push(rest.to_string());
            break;
        }
    }
    out
}

fn extract_json_answer_vec(val: &Value, q: &QuestionItem) -> Vec<String> {
    if let Some(inner) = val.get("answers").and_then(Value::as_array) {
        return inner
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    if let Some(arr) = val.as_array() {
        return arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    if let Some(s) = val.as_str() {
        return split_multi_answer(s, q);
    }
    Vec::new()
}

fn parse_answers_from_json(questions: &[QuestionItem], val: &Value) -> Option<Vec<Vec<String>>> {
    let answers_val = val.get("answers")?;
    let mut out = vec![Vec::new(); questions.len()];
    match answers_val {
        Value::Array(arr) => {
            for (idx, q) in questions.iter().enumerate() {
                if let Some(entry) = arr.get(idx) {
                    out[idx] = extract_json_answer_vec(entry, q);
                }
            }
        }
        Value::Object(map) => {
            for (idx, q) in questions.iter().enumerate() {
                let fallback_id = format!("q{}", idx + 1);
                let found =
                    q.id.as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .and_then(|k| map.get(k))
                        .or_else(|| map.get(&fallback_id))
                        .or_else(|| map.get(q.question.as_str()))
                        .or_else(|| {
                            q.header
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .and_then(|h| map.get(h))
                        });
                if let Some(v) = found {
                    out[idx] = extract_json_answer_vec(v, q);
                }
            }
        }
        _ => return None,
    }
    out.iter().any(|v| !v.is_empty()).then_some(out)
}

fn strip_claude_question_wrapper(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let rest = trimmed
        .strip_prefix("User has answered your questions:")
        .or_else(|| trimmed.strip_prefix("User answered Claude's questions:"))?
        .trim();
    let body = rest
        .strip_suffix(". You can now continue with the user's answers in mind.")
        .or_else(|| rest.strip_suffix("You can now continue with the user's answers in mind."))
        .unwrap_or(rest)
        .trim();
    let body = body.strip_suffix('.').unwrap_or(body).trim();
    (!body.is_empty()).then_some(body)
}

fn parse_claude_formatted_answers(
    questions: &[QuestionItem],
    text: &str,
) -> Option<Vec<Vec<String>>> {
    let body = strip_claude_question_wrapper(text)?;
    let mut anchored: Vec<(usize, usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    for (idx, q) in questions.iter().enumerate() {
        let anchor = format!("\"{}\"=\"", q.question);
        if let Some(rel) = body[cursor..].find(&anchor) {
            let start = cursor + rel;
            let val_start = start + anchor.len();
            anchored.push((idx, start, val_start));
            cursor = val_start;
        }
    }

    if !anchored.is_empty() {
        let mut out = vec![Vec::new(); questions.len()];
        for pos in 0..anchored.len() {
            let (q_idx, _, val_start) = anchored[pos];
            let slice = if let Some((_, next_start, _)) = anchored.get(pos + 1) {
                body[val_start..*next_start]
                    .trim_end()
                    .strip_suffix(',')
                    .unwrap_or(&body[val_start..*next_start])
                    .trim_end()
            } else {
                body[val_start..].trim_end()
            };
            let raw_ans = slice.strip_suffix('"').unwrap_or(slice);
            out[q_idx] = split_multi_answer(raw_ans, &questions[q_idx]);
        }
        if out.iter().any(|v| !v.is_empty()) {
            return Some(out);
        }
    }

    // Fallback: sequential `"..."="..."` extraction aligned by question index.
    let mut pairs = Vec::new();
    let mut rest = body;
    while !rest.is_empty() && pairs.len() < questions.len() {
        let Some(after_open_q) = rest.strip_prefix('"') else {
            break;
        };
        let Some(sep) = after_open_q.find("\"=\"") else {
            break;
        };
        let after_eq = &after_open_q[sep + 3..];
        let (raw_ans, next_rest) = if let Some(next_pair) = after_eq.find("\", \"") {
            (
                &after_eq[..next_pair],
                after_eq[next_pair + 3..].trim_start(),
            )
        } else {
            (
                after_eq.trim_end().strip_suffix('"').unwrap_or(after_eq),
                "",
            )
        };
        pairs.push(raw_ans);
        rest = next_rest;
    }

    if pairs.is_empty() {
        return None;
    }
    let mut out = vec![Vec::new(); questions.len()];
    for (idx, raw_ans) in pairs.into_iter().enumerate() {
        out[idx] = split_multi_answer(raw_ans, &questions[idx]);
    }
    out.iter().any(|v| !v.is_empty()).then_some(out)
}

fn parse_antigravity_answers(questions: &[QuestionItem], text: &str) -> Option<Vec<Vec<String>>> {
    let mut collected = vec![String::new(); questions.len()];
    let mut current_idx: Option<usize> = None;

    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("Created At:")
            || trimmed.starts_with("Completed At:")
            || trimmed.starts_with("Duration:")
        {
            continue;
        }
        if let Some(after_a) = trimmed.strip_prefix('A')
            && let Some(colon) = after_a.find(':')
            && !after_a[..colon].is_empty()
            && after_a[..colon].bytes().all(|b| b.is_ascii_digit())
            && let Ok(one_based) = after_a[..colon].parse::<usize>()
            && (1..=questions.len()).contains(&one_based)
        {
            let idx = one_based - 1;
            collected[idx] = after_a[colon + 1..].trim_start().to_string();
            current_idx = Some(idx);
            continue;
        }
        if let Some(idx) = current_idx {
            collected[idx].push('\n');
            collected[idx].push_str(line);
        }
    }

    let out: Vec<Vec<String>> = questions
        .iter()
        .enumerate()
        .map(|(idx, q)| split_multi_answer(&collected[idx], q))
        .collect();
    out.iter().any(|v| !v.is_empty()).then_some(out)
}

/// Parses user selections/answers from a [`Tool::Question`] result across all
/// supported harness output formats (Codex JSON, Claude/OpenCode formatted text,
/// `OpenCode` metadata JSON, Antigravity `A<n>:` lines, or single-question plain text).
#[must_use]
pub fn parse_question_answers(
    questions: &[QuestionItem],
    output: &ToolOutput,
) -> Option<Vec<Vec<String>>> {
    if questions.is_empty() {
        return None;
    }

    match output {
        ToolOutput::Json(val) => return parse_answers_from_json(questions, val),
        ToolOutput::Text(text) => {
            let trimmed = text.trim();
            if trimmed.starts_with('{')
                && let Ok(val) = serde_json::from_str::<Value>(trimmed)
                && let Some(parsed) = parse_answers_from_json(questions, &val)
            {
                return Some(parsed);
            }
            if let Some(parsed) = parse_claude_formatted_answers(questions, text) {
                return Some(parsed);
            }
            if let Some(parsed) = parse_antigravity_answers(questions, text) {
                return Some(parsed);
            }
            if questions.len() == 1
                && !trimmed.is_empty()
                && trimmed != "[interrupted]"
                && !trimmed.starts_with('{')
            {
                let parsed = split_multi_answer(trimmed, &questions[0]);
                if !parsed.is_empty() {
                    return Some(vec![parsed]);
                }
            }
        }
    }
    None
}

/// Formats question answers into the standard Claude Code / `OpenCode` `tool_result` text.
#[must_use]
pub fn format_claude_question_text(questions: &[QuestionItem], answers: &[Vec<String>]) -> String {
    let pairs: Vec<String> = questions
        .iter()
        .enumerate()
        .filter_map(|(idx, q)| {
            let ans = answers.get(idx).filter(|a| !a.is_empty())?;
            Some(format!("\"{}\"=\"{}\"", q.question, ans.join(", ")))
        })
        .collect();
    format!(
        "User has answered your questions: {}. You can now continue with the user's answers in mind.",
        pairs.join(", ")
    )
}

/// Builds the Claude Code top-level `toolUseResult` object for `AskUserQuestion`.
#[must_use]
pub fn format_claude_tool_use_result(questions: &[QuestionItem], answers: &[Vec<String>]) -> Value {
    let mut answers_map = serde_json::Map::new();
    for (idx, q) in questions.iter().enumerate() {
        if let Some(ans) = answers.get(idx)
            && !ans.is_empty()
        {
            answers_map.insert(q.question.clone(), Value::String(ans.join(", ")));
        }
    }
    json!({
        "questions": claude_questions_value(questions),
        "answers": Value::Object(answers_map),
    })
}

/// Formats question answers into Codex CLI `request_user_input` `function_call_output` JSON.
#[must_use]
pub fn format_codex_question_result(questions: &[QuestionItem], answers: &[Vec<String>]) -> String {
    let mut map = serde_json::Map::new();
    for (idx, q) in questions.iter().enumerate() {
        let q_id = effective_question_id(q, idx);
        let ans = answers.get(idx).cloned().unwrap_or_default();
        map.insert(q_id, json!({ "answers": ans }));
    }
    json!({ "answers": Value::Object(map) }).to_string()
}

/// Formats question answers into Antigravity `ask_question` `GENERIC` step lines (`A1: ...`).
#[must_use]
pub fn format_antigravity_question_result(answers: &[Vec<String>]) -> String {
    answers
        .iter()
        .enumerate()
        .map(|(idx, ans)| format!("A{}: {}", idx + 1, ans.join(", ")))
        .collect::<Vec<_>>()
        .join("\n")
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

    #[test]
    #[allow(clippy::too_many_lines)]
    fn normalizes_question_tools_across_all_agents() {
        let claude = normalize_tool(
            "AskUserQuestion",
            json!({
                "questions": [{
                    "question": "Which DB?",
                    "header": "Database",
                    "multiSelect": false,
                    "options": [
                        {"label": "PostgreSQL", "description": "Relational"},
                        {"label": "SQLite", "description": "Embedded"}
                    ]
                }]
            }),
        );
        assert!(claude.is_core());
        assert_eq!(
            claude,
            Tool::Question {
                questions: vec![QuestionItem {
                    id: None,
                    header: Some("Database".into()),
                    question: "Which DB?".into(),
                    options: vec![
                        QuestionOption {
                            label: "PostgreSQL".into(),
                            description: Some("Relational".into())
                        },
                        QuestionOption {
                            label: "SQLite".into(),
                            description: Some("Embedded".into())
                        },
                    ],
                    multi_select: false,
                }]
            }
        );

        let codex = normalize_tool(
            "request_user_input",
            json!({
                "questions": [{
                    "id": "db_choice",
                    "header": "Database",
                    "question": "Which DB?",
                    "isOther": true,
                    "isSecret": false,
                    "options": [{"label": "PostgreSQL", "description": "Relational"}]
                }]
            }),
        );
        assert!(matches!(
            codex,
            Tool::Question { ref questions } if questions[0].id.as_deref() == Some("db_choice")
        ));

        let opencode = normalize_tool(
            "question",
            json!({
                "questions": [{
                    "header": "Features",
                    "question": "Which features?",
                    "multiple": true,
                    "options": [
                        {"label": "Whisper", "description": "ASR"},
                        {"label": "Demucs", "description": "Separation"}
                    ]
                }]
            }),
        );
        assert!(matches!(
            opencode,
            Tool::Question { ref questions } if questions[0].multi_select && questions[0].options.len() == 2
        ));

        let agy = normalize_tool(
            "ask_question",
            json!({
                "questions": [{
                    "question": "Platform?",
                    "is_multi_select": true,
                    "options": ["Web", "Desktop"]
                }]
            }),
        );
        assert_eq!(
            agy,
            Tool::Question {
                questions: vec![QuestionItem {
                    id: None,
                    header: None,
                    question: "Platform?".into(),
                    options: vec![
                        QuestionOption {
                            label: "Web".into(),
                            description: None,
                        },
                        QuestionOption {
                            label: "Desktop".into(),
                            description: None,
                        },
                    ],
                    multi_select: true,
                }]
            }
        );
    }

    #[test]
    fn parses_and_formats_question_answers_across_all_formats() {
        let questions = vec![
            QuestionItem {
                id: Some("q1".into()),
                header: Some("DB".into()),
                question: "Which DB?".into(),
                options: vec![
                    QuestionOption {
                        label: "PostgreSQL".into(),
                        description: None,
                    },
                    QuestionOption {
                        label: "SQLite".into(),
                        description: None,
                    },
                ],
                multi_select: false,
            },
            QuestionItem {
                id: Some("q2".into()),
                header: Some("Features".into()),
                question: "Which features?".into(),
                options: vec![
                    QuestionOption {
                        label: "Timeline editor (drag, align audio)".into(),
                        description: Some("Visual editor".into()),
                    },
                    QuestionOption {
                        label: "Whisper".into(),
                        description: Some("Speech to text".into()),
                    },
                ],
                multi_select: true,
            },
        ];
        let expected = vec![
            vec!["PostgreSQL".to_string()],
            vec![
                "Timeline editor (drag, align audio)".to_string(),
                "Whisper".to_string(),
            ],
        ];

        let codex_out = ToolOutput::Text(
            json!({
                "answers": {
                    "q1": { "answers": ["PostgreSQL"] },
                    "q2": { "answers": ["Timeline editor (drag, align audio)", "Whisper"] }
                }
            })
            .to_string(),
        );
        assert_eq!(
            parse_question_answers(&questions, &codex_out),
            Some(expected.clone())
        );

        let claude_text = ToolOutput::Text(format_claude_question_text(&questions, &expected));
        assert_eq!(
            parse_question_answers(&questions, &claude_text),
            Some(expected.clone())
        );

        let opencode_meta = ToolOutput::Json(json!({
            "answers": [["PostgreSQL"], ["Timeline editor (drag, align audio)", "Whisper"]]
        }));
        assert_eq!(
            parse_question_answers(&questions, &opencode_meta),
            Some(expected.clone())
        );

        let agy_text = ToolOutput::Text(
            "Created At: 2026-12-14T14:01:03+07:00\nCompleted At: 2026-12-14T14:03:50+07:00\nDuration: 2m47s\nA1: PostgreSQL\nA2: Timeline editor (drag, align audio), Whisper".into()
        );
        assert_eq!(
            parse_question_answers(&questions, &agy_text),
            Some(expected)
        );
    }
}
