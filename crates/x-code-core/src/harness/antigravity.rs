//! Native codec and local store for **Antigravity CLI (`agy`)**
//! (`~/.gemini/antigravity-cli/`, overridable via `ANTIGRAVITY_CLI_DIR`).
//!
//! Antigravity indexes sessions in `<root>/conversation_summaries.db`, persists
//! native step state as protobuf records inside
//! `<root>/conversations/<cascade-id>.db`, and stores transcript logs at
//! `<root>/brain/<cascade-id>/.system_generated/logs/transcript.jsonl`.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Datelike, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::harness::{HarnessId, atomic_write, file_mtime, home_dir};
use crate::ir::{
    Block, EditOp, Message, Meta, QuestionItem, Role, StopReason, Tool, ToolOutput,
    collect_question_tools, extract_question_items_from_array, format_antigravity_question_result,
    parse_question_answers,
};
use crate::traits::{
    Common, Discovered, FromCommon, Harness, Saved, SessionReader, SessionWriter, TextParser,
    TextSerializer, ToCommon, Transcript,
};

/// Marker type for Google Antigravity CLI (`agy`) sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Antigravity;

impl Harness for Antigravity {
    const NAME: &'static str = "antigravity";
    type Body = Vec<AntigravityStep>;
}

/// One tool invocation attached to a `PLANNER_RESPONSE` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntigravityToolCall {
    pub name: String,
    #[serde(default)]
    pub args: Map<String, Value>,
}

/// One media attachment attached to a `USER_INPUT` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntigravityMedia {
    pub mime_type: String,
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

/// One JSONL record from Antigravity's `transcript.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntigravityStep {
    #[serde(default)]
    pub step_index: usize,
    #[serde(default)]
    pub source: String,
    #[serde(default, rename = "type")]
    pub step_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<AntigravityToolCall>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<AntigravityMedia>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl TextParser for Antigravity {
    fn from_text(text: &str) -> Result<Transcript<Self>> {
        let mut steps = Vec::new();
        for (line_idx, raw_line) in text.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let step: AntigravityStep =
                serde_json::from_str(trimmed).map_err(|e| Error::Parse {
                    harness: Antigravity::NAME,
                    message: format!("JSONL parse error at line {}: {e}", line_idx + 1),
                })?;
            steps.push(step);
        }

        let first = steps.first();
        let meta = Meta {
            id: steps
                .iter()
                .find_map(|s| s.session_id.clone())
                .unwrap_or_default(),
            source_harness: Some(HarnessId::Antigravity),
            timestamp: first.and_then(|s| s.created_at).unwrap_or_else(Utc::now),
            cwd: steps.iter().find_map(|s| s.cwd.clone()),
            git_branch: None,
            title: steps.iter().find_map(|s| s.title.clone()),
            model: steps.iter().find_map(|s| s.model.clone()),
            cli_version: None,
        };

        Ok(Transcript::new(meta, steps))
    }
}

impl TextSerializer for Antigravity {
    fn to_text(transcript: &Transcript<Self>) -> Result<String> {
        let mut out = String::new();
        for step in &transcript.body {
            let line = serde_json::to_string(step).map_err(|e| Error::Serialize {
                harness: Self::NAME,
                message: e.to_string(),
            })?;
            out.push_str(&line);
            out.push('\n');
        }
        Ok(out)
    }
}

impl ToCommon for Antigravity {
    fn to_common(transcript: &Transcript<Self>) -> Result<Transcript<Common>> {
        let mut messages = Vec::new();
        let mut pending_calls: VecDeque<String> = VecDeque::new();
        let mut fallback_call_seq = 0usize;

        for step in &transcript.body {
            let ts = step.created_at.unwrap_or(transcript.meta.timestamp);

            if step.source == "USER_EXPLICIT" && step.step_type == "USER_INPUT" {
                let blocks = decode_user_step_blocks(step);
                if !blocks.is_empty() {
                    messages.push(Message {
                        role: Role::User,
                        content: blocks,
                        timestamp: ts,
                        model: None,
                        stop_reason: None,
                    });
                }
                continue;
            }

            if step.source == "MODEL" && step.step_type == "PLANNER_RESPONSE" {
                let mut blocks = Vec::new();
                if let Some(thinking) = step
                    .thinking
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    blocks.push(Block::Thinking {
                        text: thinking.to_string(),
                    });
                }
                if let Some(content) = step
                    .content
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    blocks.push(Block::Text {
                        text: content.to_string(),
                    });
                }
                for (call_idx, tc) in step.tool_calls.iter().enumerate() {
                    let call_id = format!("agy-call-{}-{call_idx}", step.step_index);
                    pending_calls.push_back(call_id.clone());
                    blocks.push(Block::ToolUse {
                        id: call_id,
                        tool: map_agy_tool(&tc.name, &tc.args),
                    });
                }
                if !blocks.is_empty() {
                    let stop_reason = if step.tool_calls.is_empty() {
                        Some(StopReason::EndTurn)
                    } else {
                        Some(StopReason::ToolUse)
                    };
                    messages.push(Message {
                        role: Role::Assistant,
                        content: blocks,
                        timestamp: ts,
                        model: step.model.clone(),
                        stop_reason,
                    });
                }
                continue;
            }

            if step.source == "MODEL" && step.step_type == "GENERIC" {
                let raw = step.content.as_deref().unwrap_or_default();
                let Some(tool_use_id) = pending_calls.pop_front().or_else(|| {
                    fallback_call_seq += 1;
                    Some(format!("agy-orphan-{fallback_call_seq}"))
                }) else {
                    continue;
                };
                messages.push(Message {
                    role: Role::User,
                    content: vec![Block::ToolResult {
                        tool_use_id,
                        content: ToolOutput::Text(raw.to_string()),
                        is_error: detect_generic_error(raw),
                    }],
                    timestamp: ts,
                    model: None,
                    stop_reason: None,
                });
            }
        }

        let mut meta = transcript.meta.clone();
        meta.source_harness = Some(HarnessId::Antigravity);
        Ok(Transcript::new(meta, messages))
    }
}

fn push_user_steps(
    msg: &Message,
    question_tools: &HashMap<&str, &[QuestionItem]>,
    steps: &mut Vec<AntigravityStep>,
    step_index: &mut usize,
) {
    let mut text_parts = Vec::new();
    let mut media = Vec::new();
    for block in &msg.content {
        match block {
            Block::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let step_content = if !*is_error
                    && let Some(questions) = question_tools.get(tool_use_id.as_str())
                    && let Some(answers) = parse_question_answers(questions, content)
                {
                    format_antigravity_question_result(&answers)
                } else {
                    content.as_text()
                };
                steps.push(AntigravityStep {
                    step_index: *step_index,
                    source: "MODEL".to_string(),
                    step_type: "GENERIC".to_string(),
                    status: Some("DONE".to_string()),
                    created_at: Some(msg.timestamp),
                    model: None,
                    content: Some(step_content),
                    thinking: None,
                    tool_calls: Vec::new(),
                    media: Vec::new(),
                    cwd: None,
                    session_id: None,
                    title: None,
                });
                *step_index += 1;
            }
            Block::Text { text } if !text.trim().is_empty() => {
                text_parts.push(text.clone());
            }
            Block::Image { media_type, data } => {
                media.push(AntigravityMedia {
                    mime_type: media_type.clone(),
                    uri: String::new(),
                    data: Some(data.clone()),
                });
            }
            _ => {}
        }
    }
    if !text_parts.is_empty() || !media.is_empty() {
        let joined = text_parts.join("\n\n");
        let content =
            (!joined.is_empty()).then(|| format!("<USER_REQUEST>\n{joined}\n</USER_REQUEST>"));
        steps.push(AntigravityStep {
            step_index: *step_index,
            source: "USER_EXPLICIT".to_string(),
            step_type: "USER_INPUT".to_string(),
            status: Some("DONE".to_string()),
            created_at: Some(msg.timestamp),
            model: None,
            content,
            thinking: None,
            tool_calls: Vec::new(),
            media,
            cwd: None,
            session_id: None,
            title: None,
        });
        *step_index += 1;
    }
}

fn push_assistant_steps(
    msg: &Message,
    default_model: Option<&str>,
    steps: &mut Vec<AntigravityStep>,
    step_index: &mut usize,
) {
    let mut thinking_parts = Vec::new();
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();

    for block in &msg.content {
        match block {
            Block::Thinking { text } if !text.trim().is_empty() => {
                thinking_parts.push(text.clone());
            }
            Block::Text { text } if !text.trim().is_empty() => {
                text_parts.push(text.clone());
            }
            Block::ToolUse { tool, .. } => tool_calls.push(encode_agy_tool(tool)),
            _ => {}
        }
    }

    if !thinking_parts.is_empty() || !text_parts.is_empty() || !tool_calls.is_empty() {
        steps.push(AntigravityStep {
            step_index: *step_index,
            source: "MODEL".to_string(),
            step_type: "PLANNER_RESPONSE".to_string(),
            status: Some("DONE".to_string()),
            created_at: Some(msg.timestamp),
            model: msg
                .model
                .clone()
                .or_else(|| default_model.map(ToOwned::to_owned)),
            content: (!text_parts.is_empty()).then(|| text_parts.join("\n\n")),
            thinking: (!thinking_parts.is_empty()).then(|| thinking_parts.join("\n\n")),
            tool_calls,
            media: Vec::new(),
            cwd: None,
            session_id: None,
            title: None,
        });
        *step_index += 1;
    }
}

impl FromCommon for Antigravity {
    fn from_common(transcript: &Transcript<Common>) -> Result<Transcript<Self>> {
        let question_tools = collect_question_tools(&transcript.body);
        let mut steps = Vec::new();
        let mut step_index = 0usize;

        for msg in &transcript.body {
            match msg.role {
                Role::User => push_user_steps(msg, &question_tools, &mut steps, &mut step_index),
                Role::Assistant => push_assistant_steps(
                    msg,
                    transcript.meta.model.as_deref(),
                    &mut steps,
                    &mut step_index,
                ),
            }
        }

        if let Some(first) = steps.first_mut() {
            if !transcript.meta.id.trim().is_empty() {
                first.session_id = Some(transcript.meta.id.clone());
            }
            first.cwd.clone_from(&transcript.meta.cwd);
            first.title.clone_from(&transcript.meta.title);
        }

        let mut meta = transcript.meta.clone();
        meta.source_harness = Some(HarnessId::Antigravity);
        Ok(Transcript::new(meta, steps))
    }
}

fn decode_user_step_blocks(step: &AntigravityStep) -> Vec<Block> {
    let raw = step.content.as_deref().unwrap_or_default();
    let prompt = extract_user_request(raw);
    let mut blocks = Vec::new();
    if !prompt.is_empty() {
        blocks.push(Block::Text { text: prompt });
    }
    for m in &step.media {
        let data = m.data.clone().or_else(|| {
            let uri = m.uri.trim();
            if uri.is_empty() {
                return None;
            }
            let bytes = std::fs::read(Path::new(uri)).ok()?;
            Some(base64_encode(&bytes))
        });
        if let Some(data) = data {
            blocks.push(Block::Image {
                media_type: m.mime_type.clone(),
                data,
            });
        }
    }
    blocks
}

fn extract_user_request(raw: &str) -> String {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    if let Some(start) = raw.find(OPEN) {
        let after = &raw[start + OPEN.len()..];
        if let Some(end) = after.find(CLOSE) {
            return after[..end].trim().to_string();
        }
    }
    raw.trim().to_string()
}

fn decode_agy_arg_str(val: &Value) -> Option<String> {
    let raw = val.as_str()?;
    if let Ok(unquoted) = serde_json::from_str::<String>(raw) {
        return Some(unquoted);
    }
    Some(raw.to_string())
}

fn decode_agy_edits(val: &Value) -> Option<Vec<EditOp>> {
    let items: Vec<Value> = match val {
        Value::Array(arr) => arr.clone(),
        Value::String(s) => {
            let text = serde_json::from_str::<String>(s).unwrap_or_else(|_| s.clone());
            serde_json::from_str(&text).ok()?
        }
        _ => return None,
    };

    let mut ops = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object()?;
        let old_string = obj.get("Target").and_then(Value::as_str)?.to_string();
        let new_string = obj
            .get("Replacement")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        ops.push(EditOp {
            old_string,
            new_string,
            replace_all: false,
        });
    }
    (!ops.is_empty()).then_some(ops)
}

fn decode_agy_todo_items(args: &Map<String, Value>) -> Vec<crate::ir::TodoItem> {
    args.get("steps")
        .or_else(|| args.get("todos"))
        .and_then(|v| match v {
            Value::Array(arr) => Some(arr.clone()),
            Value::String(s) => {
                let text = serde_json::from_str::<String>(s).unwrap_or_else(|_| s.clone());
                serde_json::from_str::<Vec<Value>>(&text).ok()
            }
            _ => None,
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| {
            let content = item
                .get("title")
                .or_else(|| item.get("content"))
                .or_else(|| item.get("step"))
                .and_then(Value::as_str)?
                .to_string();
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            Some(crate::ir::TodoItem { content, status })
        })
        .collect()
}

fn map_agy_tool(name: &str, args: &Map<String, Value>) -> Tool {
    match name {
        "run_command" => Tool::Bash {
            command: args
                .get("CommandLine")
                .and_then(decode_agy_arg_str)
                .unwrap_or_default(),
            workdir: None,
        },
        "read_file" => Tool::Read {
            file_path: args
                .get("Path")
                .and_then(decode_agy_arg_str)
                .unwrap_or_default(),
            offset: None,
            limit: None,
        },
        "write_file" => Tool::Write {
            file_path: args
                .get("Path")
                .and_then(decode_agy_arg_str)
                .unwrap_or_default(),
            content: args
                .get("Content")
                .and_then(decode_agy_arg_str)
                .unwrap_or_default(),
        },
        "edit_file" => {
            let file_path = args
                .get("Path")
                .and_then(decode_agy_arg_str)
                .unwrap_or_default();
            if let Some(mut edits) = args.get("Edits").and_then(decode_agy_edits) {
                if edits.len() == 1 {
                    let single = edits.remove(0);
                    return Tool::Edit {
                        file_path,
                        old_string: single.old_string,
                        new_string: single.new_string,
                        replace_all: single.replace_all,
                    };
                }
                return Tool::MultiEdit { file_path, edits };
            }
            Tool::Edit {
                file_path,
                old_string: args
                    .get("Target")
                    .and_then(decode_agy_arg_str)
                    .unwrap_or_default(),
                new_string: args
                    .get("Replacement")
                    .and_then(decode_agy_arg_str)
                    .unwrap_or_default(),
                replace_all: false,
            }
        }
        "search_web" | "web_search" => Tool::WebSearch {
            query: args
                .get("query")
                .or_else(|| args.get("q"))
                .and_then(decode_agy_arg_str)
                .unwrap_or_default(),
        },
        "read_url_content" | "web_fetch" => Tool::WebFetch {
            url: args
                .get("Url")
                .or_else(|| args.get("url"))
                .and_then(decode_agy_arg_str)
                .unwrap_or_default(),
            prompt: args.get("prompt").and_then(decode_agy_arg_str),
        },
        "update_steps" | "update_plan" => Tool::Todo {
            items: decode_agy_todo_items(args),
        },
        "ask_question" | "ask_user_question" | "askuserquestion" | "question"
        | "request_user_input" => decode_agy_questions(args).map_or_else(
            || Tool::Other {
                name: name.to_string(),
                input: Value::Object(args.clone()),
            },
            |questions| Tool::Question { questions },
        ),
        _ => Tool::Other {
            name: name.to_string(),
            input: Value::Object(args.clone()),
        },
    }
}

fn decode_agy_questions(args: &Map<String, Value>) -> Option<Vec<QuestionItem>> {
    let val = args.get("questions")?;
    match val {
        Value::Array(arr) => extract_question_items_from_array(arr),
        Value::String(s) => {
            let text = serde_json::from_str::<String>(s).unwrap_or_else(|_| s.clone());
            let parsed: Vec<Value> = serde_json::from_str(&text).ok()?;
            extract_question_items_from_array(&parsed)
        }
        _ => None,
    }
}

fn encode_agy_questions(questions: &[QuestionItem]) -> Value {
    let items: Vec<Value> = questions
        .iter()
        .map(|q| {
            let opts: Vec<Value> = q
                .options
                .iter()
                .map(|opt| {
                    let label = match opt.description.as_deref().map(str::trim) {
                        Some(desc) if !desc.is_empty() => format!("{} — {desc}", opt.label),
                        _ => opt.label.clone(),
                    };
                    Value::String(label)
                })
                .collect();
            json!({
                "question": q.question,
                "options": opts,
                "is_multi_select": q.multi_select,
            })
        })
        .collect();
    Value::Array(items)
}

fn encode_agy_str(s: &str) -> Value {
    Value::String(serde_json::to_string(s).unwrap_or_else(|_| s.to_string()))
}

fn encode_agy_todo_steps(items: &[crate::ir::TodoItem]) -> Value {
    let steps: Vec<Value> = items
        .iter()
        .map(|item| {
            let mut obj = Map::new();
            obj.insert("title".into(), Value::String(item.content.clone()));
            if let Some(st) = &item.status {
                obj.insert("status".into(), Value::String(st.clone()));
            }
            Value::Object(obj)
        })
        .collect();
    Value::Array(steps)
}

#[allow(clippy::too_many_lines)]
fn encode_agy_tool(tool: &Tool) -> AntigravityToolCall {
    let mut args = Map::new();
    match tool {
        Tool::Write { file_path, content } => {
            args.insert("Path".into(), encode_agy_str(file_path));
            args.insert("Content".into(), encode_agy_str(content));
            AntigravityToolCall {
                name: "write_file".to_string(),
                args,
            }
        }
        Tool::Edit {
            file_path,
            old_string,
            new_string,
            ..
        } => {
            args.insert("Path".into(), encode_agy_str(file_path));
            args.insert("Target".into(), encode_agy_str(old_string));
            args.insert("Replacement".into(), encode_agy_str(new_string));
            AntigravityToolCall {
                name: "edit_file".to_string(),
                args,
            }
        }
        Tool::MultiEdit { file_path, edits } => {
            args.insert("Path".into(), encode_agy_str(file_path));
            let items: Vec<Value> = edits
                .iter()
                .map(|op| {
                    json!({
                        "Target": op.old_string,
                        "Replacement": op.new_string,
                    })
                })
                .collect();
            let raw_array = serde_json::to_string(&items).unwrap_or_else(|_| "[]".to_string());
            args.insert("Edits".into(), encode_agy_str(&raw_array));
            AntigravityToolCall {
                name: "edit_file".to_string(),
                args,
            }
        }
        Tool::Bash { command, .. } => {
            args.insert("CommandLine".into(), encode_agy_str(command));
            AntigravityToolCall {
                name: "run_command".to_string(),
                args,
            }
        }
        Tool::Read { file_path, .. } => {
            args.insert("Path".into(), encode_agy_str(file_path));
            AntigravityToolCall {
                name: "read_file".to_string(),
                args,
            }
        }
        Tool::Patch { patch, files } => {
            args.insert("patch".into(), Value::String(patch.clone()));
            args.insert("files".into(), json!(files));
            AntigravityToolCall {
                name: "apply_patch".to_string(),
                args,
            }
        }
        Tool::WebSearch { query } => {
            args.insert("query".into(), encode_agy_str(query));
            AntigravityToolCall {
                name: "search_web".to_string(),
                args,
            }
        }
        Tool::WebFetch { url, prompt } => {
            args.insert("Url".into(), encode_agy_str(url));
            if let Some(p) = prompt {
                args.insert("prompt".into(), encode_agy_str(p));
            }
            AntigravityToolCall {
                name: "read_url_content".to_string(),
                args,
            }
        }
        Tool::Todo { items } => {
            args.insert("steps".into(), encode_agy_todo_steps(items));
            AntigravityToolCall {
                name: "update_steps".to_string(),
                args,
            }
        }
        Tool::Question { questions } => {
            args.insert("questions".into(), encode_agy_questions(questions));
            AntigravityToolCall {
                name: "ask_question".to_string(),
                args,
            }
        }
        Tool::Other { name, input } => {
            if let Some(obj) = input.as_object() {
                args.clone_from(obj);
            } else {
                args.insert("input".into(), input.clone());
            }
            AntigravityToolCall {
                name: name.clone(),
                args,
            }
        }
    }
}

fn detect_generic_error(raw: &str) -> bool {
    if raw.starts_with("Error") {
        return true;
    }
    if let Some(idx) = raw.find("Command exited with code ") {
        let rest = &raw[idx + "Command exited with code ".len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(code) = digits.parse::<i32>() {
            return code != 0;
        }
    }
    false
}

/// On-disk store rooted at `~/.gemini/antigravity-cli` (or custom test root).
#[derive(Debug, Clone)]
pub struct AntigravityStore {
    root: PathBuf,
}

impl AntigravityStore {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn default_root() -> Option<Self> {
        if let Some(dir) = std::env::var_os("ANTIGRAVITY_CLI_DIR").filter(|s| !s.is_empty()) {
            return Some(Self::new(PathBuf::from(dir)));
        }
        Some(Self::new(
            home_dir()?.join(".gemini").join("antigravity-cli"),
        ))
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Writes a native Antigravity session into `<root>/conversations/<id>.db`,
    /// indexes it in `<root>/conversation_summaries.db`, and writes the JSONL
    /// log at `<root>/brain/<id>/.system_generated/logs/transcript.jsonl`.
    pub fn save_native_db(
        &self,
        common: &Transcript<Common>,
        native_steps: Option<&Transcript<Antigravity>>,
    ) -> Result<Saved<PathBuf>> {
        let cascade_id = Uuid::new_v4().to_string();
        let trajectory_id = Uuid::new_v4().to_string();
        let cwd = common.meta.cwd.as_deref().map_or_default(str::trim);
        let cwd_uri = if cwd.is_empty() {
            String::new()
        } else {
            encode_file_uri(cwd)
        };
        let upload_dir = self
            .root
            .join("brain")
            .join(&cascade_id)
            .join(".user_uploaded");
        let db_steps = build_db_steps(common, cwd, &upload_dir)?;

        let created_at = db_steps
            .first()
            .map_or(common.meta.timestamp, DbStep::timestamp);
        let last_mod = db_steps
            .last()
            .map_or(common.meta.timestamp, DbStep::timestamp);
        let last_user_step = db_steps.iter().enumerate().rev().find(|(_, s)| s.is_user());
        let last_user_ts = last_user_step.map_or(created_at, |(_, s)| s.timestamp());
        let last_user_idx = last_user_step.map_or(0, |(idx, _)| i64::try_from(idx).unwrap_or(0));

        let title = common
            .meta
            .effective_title(&common.body)
            .unwrap_or_default();
        let preview = db_steps
            .iter()
            .find_map(|s| match s {
                DbStep::UserInput { text, .. } => Some(truncate_chars(text, 200)),
                _ => None,
            })
            .unwrap_or_else(|| title.clone());

        let traj_meta_blob = encode_trajectory_metadata_blob(&cascade_id, &cwd_uri, created_at);
        let conv_db_path = self
            .root
            .join("conversations")
            .join(format!("{cascade_id}.db"));
        write_conversation_db(&ConversationDbInput {
            conv_db_path: &conv_db_path,
            trajectory_id: &trajectory_id,
            cascade_id: &cascade_id,
            cwd,
            cwd_uri: &cwd_uri,
            traj_meta_blob: &traj_meta_blob,
            steps: &db_steps,
        })?;

        let step_count = i64::try_from(db_steps.len()).unwrap_or(0);
        let raw_summary = encode_raw_summary(&SummaryProtoInput {
            preview: &preview,
            step_count: u64::try_from(step_count).unwrap_or(0),
            last_mod,
            trajectory_id: &trajectory_id,
            created_at,
            cwd_uri: &cwd_uri,
            last_user_ts,
            title: &title,
            last_user_idx: u64::try_from(last_user_idx).unwrap_or(0),
            traj_meta_blob: &traj_meta_blob,
        });
        let workspace_uris = if cwd_uri.is_empty() {
            "[]".to_string()
        } else {
            serde_json::to_string(&[&cwd_uri]).unwrap_or_else(|_| "[]".to_string())
        };
        write_summary_row(&SummaryDbRow {
            db_path: &self.root.join("conversation_summaries.db"),
            cascade_id: &cascade_id,
            title: &title,
            preview: &preview,
            step_count,
            last_mod,
            workspace_uris: &workspace_uris,
            last_user_ts,
            last_user_idx,
            raw_summary: &raw_summary,
        })?;

        self.write_transcript_jsonl(common, native_steps, &db_steps, &cascade_id, &title)?;

        Ok(Saved {
            id: cascade_id,
            reference: conv_db_path,
        })
    }

    fn write_transcript_jsonl(
        &self,
        common: &Transcript<Common>,
        native_steps: Option<&Transcript<Antigravity>>,
        db_steps: &[DbStep],
        cascade_id: &str,
        title: &str,
    ) -> Result<()> {
        let mut prepared_steps = if let Some(steps) = native_steps {
            steps.clone()
        } else {
            Antigravity::from_common(common)?
        };
        let mut db_media_iter = db_steps.iter().filter_map(|s| match s {
            DbStep::UserInput { media, .. } => Some(media.as_slice()),
            _ => None,
        });
        for step in &mut prepared_steps.body {
            if step.source == "USER_EXPLICIT" && step.step_type == "USER_INPUT" {
                if let Some(db_media) = db_media_iter.next() {
                    for (m, dm) in step.media.iter_mut().zip(db_media.iter()) {
                        m.uri.clone_from(&dm.uri);
                        m.data = None;
                    }
                } else {
                    for m in &mut step.media {
                        m.data = None;
                    }
                }
            }
        }
        prepared_steps.meta.id = cascade_id.to_string();
        if let Some(first) = prepared_steps.body.first_mut() {
            first.session_id = Some(cascade_id.to_string());
            if first.cwd.is_none() {
                first.cwd.clone_from(&common.meta.cwd);
            }
            if first.title.is_none() && !title.is_empty() {
                first.title = Some(title.to_string());
            }
        }
        let wire = Antigravity::to_text(&prepared_steps)?;
        let transcript_path = self
            .root
            .join("brain")
            .join(cascade_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        atomic_write(&transcript_path, wire.as_bytes())
    }

    fn resolve_transcript_path(&self, conversation_id: &str) -> Option<PathBuf> {
        let logs = self
            .root
            .join("brain")
            .join(conversation_id)
            .join(".system_generated")
            .join("logs");
        let compact = logs.join("transcript.jsonl");
        if compact.is_file() {
            return Some(compact);
        }
        let full = logs.join("transcript_full.jsonl");
        full.is_file().then_some(full)
    }

    fn root_from_transcript_path(transcript_path: &Path, conv_id: &str) -> Option<PathBuf> {
        // Expected shape: `<root>/brain/<conv_id>/.system_generated/logs/<file>`.
        let logs_dir = transcript_path.parent()?;
        let sys_dir = logs_dir.parent()?;
        let conv_dir = sys_dir.parent()?;
        let brain_dir = conv_dir.parent()?;
        if sys_dir.file_name().and_then(|n| n.to_str()) == Some(".system_generated")
            && conv_dir.file_name().and_then(|n| n.to_str()) == Some(conv_id)
            && brain_dir.file_name().and_then(|n| n.to_str()) == Some("brain")
        {
            return brain_dir.parent().map(Path::to_path_buf);
        }
        None
    }

    /// Removes an Antigravity conversation from `conversation_summaries.db`,
    /// `conversations/<conv_id>.db*`, and `brain/<conv_id>/`.
    pub fn delete_session(transcript_path: &Path, conv_id: &str) -> Result<()> {
        let resolved_root = Self::root_from_transcript_path(transcript_path, conv_id)
            .or_else(|| Self::default_root().map(|s| s.root));
        if let Some(root) = resolved_root {
            let summary_db = root.join("conversation_summaries.db");
            if summary_db.is_file() {
                let conn = Connection::open(&summary_db).map_err(agy_sql_err)?;
                let _ = conn.busy_timeout(Duration::from_secs(5));
                conn.execute(
                    "DELETE FROM conversation_summaries WHERE conversation_id = ?1",
                    [conv_id],
                )
                .map_err(agy_sql_err)?;
            }

            let convs_dir = root.join("conversations");
            for suffix in ["db", "db-wal", "db-shm"] {
                let db_file = convs_dir.join(format!("{conv_id}.{suffix}"));
                match std::fs::remove_file(&db_file) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(Error::Io {
                            path: db_file,
                            source,
                        });
                    }
                }
            }

            let brain_conv_dir = root.join("brain").join(conv_id);
            if brain_conv_dir.is_dir() {
                match std::fs::remove_dir_all(&brain_conv_dir) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(Error::Io {
                            path: brain_conv_dir,
                            source,
                        });
                    }
                }
            }
            return Ok(());
        }

        if transcript_path.is_file() {
            std::fs::remove_file(transcript_path).map_err(|source| Error::Io {
                path: transcript_path.to_path_buf(),
                source,
            })?;
        }
        Ok(())
    }

    fn discover_from_db(&self, db_path: &Path) -> Result<Vec<Discovered<PathBuf>>> {
        let sql_err = |source: rusqlite::Error| Error::Sqlite {
            harness: Antigravity::NAME,
            source,
        };
        let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(sql_err)?;
        let mut stmt = conn
            .prepare(
                "SELECT conversation_id, title, last_modified_time, workspace_uris,
                        parent_conversation_id, nesting_depth
                 FROM conversation_summaries",
            )
            .map_err(sql_err)?;

        let mut rows = stmt.query([]).map_err(sql_err)?;
        let mut items = Vec::new();
        while let Some(row) = rows.next().map_err(sql_err)? {
            let conv_id: String = row.get(0).map_err(sql_err)?;
            let raw_title: String = row.get(1).map_err(sql_err)?;
            let raw_mtime: String = row.get(2).map_err(sql_err)?;
            let raw_uris: String = row.get(3).map_err(sql_err)?;
            let parent_id: String = row.get(4).map_err(sql_err)?;
            let nesting_depth: i64 = row.get(5).map_err(sql_err)?;

            if !parent_id.trim().is_empty() || nesting_depth > 0 {
                continue;
            }
            let Some(transcript_path) = self.resolve_transcript_path(&conv_id) else {
                continue;
            };

            let title = (!raw_title.trim().is_empty()).then_some(raw_title);
            let cwd = parse_first_workspace_uri(&raw_uris);
            let parsed_time =
                parse_agy_datetime(&raw_mtime).or_else(|| file_mtime(&transcript_path));
            let ts = parsed_time.unwrap_or_else(Utc::now);

            let meta = Meta {
                id: conv_id,
                source_harness: Some(HarnessId::Antigravity),
                timestamp: ts,
                cwd,
                git_branch: None,
                title,
                model: None,
                cli_version: None,
            };

            items.push(Discovered {
                harness: HarnessId::Antigravity,
                meta,
                updated_at: parsed_time,
                reference: transcript_path,
            });
        }
        Ok(items)
    }

    fn discover_from_filesystem(&self) -> Vec<Discovered<PathBuf>> {
        let mut items = Vec::new();

        if let Ok(entries) = std::fs::read_dir(self.root.join("brain")) {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                let Some(conv_id) = entry.file_name().to_str().map(ToOwned::to_owned) else {
                    continue;
                };
                if let Some(path) = self.resolve_transcript_path(&conv_id)
                    && let Ok(text) = std::fs::read_to_string(&path)
                    && let Ok(parsed) = Antigravity::from_text(&text)
                {
                    let mut meta = parsed.meta;
                    if meta.id.is_empty() {
                        meta.id = conv_id;
                    }
                    let updated = file_mtime(&path);
                    items.push(Discovered {
                        harness: HarnessId::Antigravity,
                        meta,
                        updated_at: updated,
                        reference: path,
                    });
                }
            }
        }

        items
    }
}

const MAX_DB_TOOL_OUTPUT_BYTES: usize = 16_384;

#[derive(Clone)]
struct DbToolCall {
    call_id: String,
    tool_name: String,
    args_json: String,
    arg_pairs: Vec<(String, String)>,
    tool: Tool,
}

#[derive(Clone)]
struct DbMedia {
    mime_type: String,
    uri: String,
    bytes: Vec<u8>,
}

enum DbStep {
    UserInput {
        text: String,
        media: Vec<DbMedia>,
        timestamp: DateTime<Utc>,
        turn_id: String,
    },
    PlannerResponse {
        text: String,
        tool_calls: Vec<DbToolCall>,
        timestamp: DateTime<Utc>,
        turn_id: String,
    },
    GenericTool {
        call: DbToolCall,
        output: String,
        is_error: bool,
        timestamp: DateTime<Utc>,
        turn_id: String,
    },
}

impl DbStep {
    const fn timestamp(&self) -> DateTime<Utc> {
        match self {
            Self::UserInput { timestamp, .. }
            | Self::PlannerResponse { timestamp, .. }
            | Self::GenericTool { timestamp, .. } => *timestamp,
        }
    }

    const fn is_user(&self) -> bool {
        matches!(self, Self::UserInput { .. })
    }
}

struct SummaryProtoInput<'a> {
    preview: &'a str,
    step_count: u64,
    last_mod: DateTime<Utc>,
    trajectory_id: &'a str,
    created_at: DateTime<Utc>,
    cwd_uri: &'a str,
    last_user_ts: DateTime<Utc>,
    title: &'a str,
    last_user_idx: u64,
    traj_meta_blob: &'a [u8],
}

struct SummaryDbRow<'a> {
    db_path: &'a Path,
    cascade_id: &'a str,
    title: &'a str,
    preview: &'a str,
    step_count: i64,
    last_mod: DateTime<Utc>,
    workspace_uris: &'a str,
    last_user_ts: DateTime<Utc>,
    last_user_idx: i64,
    raw_summary: &'a [u8],
}

struct StepMetaInput<'a> {
    trajectory_id: &'a str,
    cascade_id: &'a str,
    idx: u64,
    source_code: u64,
    ts: DateTime<Utc>,
    turn_id: &'a str,
    tool_call_bytes: Option<&'a [u8]>,
    is_generic: bool,
}

struct ConversationDbInput<'a> {
    conv_db_path: &'a Path,
    trajectory_id: &'a str,
    cascade_id: &'a str,
    cwd: &'a str,
    cwd_uri: &'a str,
    traj_meta_blob: &'a [u8],
    steps: &'a [DbStep],
}

fn resolve_tool_path(raw: &str, cwd: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || Path::new(trimmed).is_absolute() || cwd.trim().is_empty() {
        return trimmed.to_string();
    }
    Path::new(cwd).join(trimmed).to_string_lossy().into_owned()
}

fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &raw[..end])
}

fn single_line_summary(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, max_chars)
}

fn read_line_range(offset: Option<u64>, limit: Option<u64>) -> (Option<u64>, Option<u64>) {
    match (offset, limit) {
        (None, None) => (None, None),
        (Some(off), None) => (Some(off.max(1)), None),
        (off, Some(lim)) => {
            let start = off.unwrap_or(1).max(1);
            let end = start.saturating_add(lim.max(1)).saturating_sub(1);
            (Some(start), Some(end))
        }
    }
}

fn build_read_tool_parts(
    file_path: &str,
    offset: Option<u64>,
    limit: Option<u64>,
    cwd: &str,
) -> (String, String, Vec<(String, String)>) {
    let abs_path = resolve_tool_path(file_path, cwd);
    let (start_line, end_line) = read_line_range(offset, limit);
    let mut obj = Map::new();
    obj.insert("Path".into(), Value::String(abs_path.clone()));
    let mut arg_pairs = vec![("Path".to_string(), abs_path)];
    if let Some(start) = start_line {
        obj.insert("StartLine".into(), json!(start));
        arg_pairs.push(("StartLine".to_string(), start.to_string()));
    }
    if let Some(end) = end_line {
        obj.insert("EndLine".into(), json!(end));
        arg_pairs.push(("EndLine".to_string(), end.to_string()));
    }
    (
        "read_file".to_string(),
        Value::Object(obj).to_string(),
        arg_pairs,
    )
}

fn build_multi_edit_tool_parts(
    file_path: &str,
    edits: &[EditOp],
    cwd: &str,
) -> (String, String, Vec<(String, String)>) {
    let abs_path = resolve_tool_path(file_path, cwd);
    let items: Vec<Value> = edits
        .iter()
        .map(|op| {
            json!({
                "Target": op.old_string,
                "Replacement": op.new_string,
            })
        })
        .collect();
    let edits_json = serde_json::to_string(&items).unwrap_or_else(|_| "[]".to_string());
    let args_json = json!({
        "Path": abs_path,
        "Edits": items,
    })
    .to_string();
    let arg_pairs = vec![
        ("Path".to_string(), abs_path),
        ("Edits".to_string(), edits_json),
    ];
    ("edit_file".to_string(), args_json, arg_pairs)
}

fn build_other_tool_parts(name: &str, input: &Value) -> (String, String, Vec<(String, String)>) {
    let args_json = serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string());
    let mut arg_pairs = Vec::new();
    if let Some(obj) = input.as_object() {
        for (k, v) in obj {
            let v_str = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            arg_pairs.push((k.clone(), v_str));
        }
    }
    (name.to_string(), args_json, arg_pairs)
}

fn build_db_tool_call(id: &str, tool: &Tool, cwd: &str) -> DbToolCall {
    let call_id = if id.trim().is_empty() {
        format!("call_{}", Uuid::new_v4().simple())
    } else {
        id.to_string()
    };

    let (tool_name, args_json, arg_pairs) = match tool {
        Tool::Read {
            file_path,
            offset,
            limit,
        } => build_read_tool_parts(file_path, *offset, *limit, cwd),
        Tool::Write { file_path, content } => {
            let abs_path = resolve_tool_path(file_path, cwd);
            let args_json = json!({
                "Path": abs_path,
                "Content": content,
                "Overwrite": true,
            })
            .to_string();
            let arg_pairs = vec![
                ("Path".to_string(), abs_path),
                ("Content".to_string(), content.clone()),
                ("Overwrite".to_string(), "true".to_string()),
            ];
            ("write_file".to_string(), args_json, arg_pairs)
        }
        Tool::Edit {
            file_path,
            old_string,
            new_string,
            ..
        } => {
            let abs_path = resolve_tool_path(file_path, cwd);
            let args_json = json!({
                "Path": abs_path,
                "Target": old_string,
                "Replacement": new_string,
            })
            .to_string();
            let arg_pairs = vec![
                ("Path".to_string(), abs_path),
                ("Target".to_string(), old_string.clone()),
                ("Replacement".to_string(), new_string.clone()),
            ];
            ("edit_file".to_string(), args_json, arg_pairs)
        }
        Tool::MultiEdit { file_path, edits } => build_multi_edit_tool_parts(file_path, edits, cwd),
        Tool::Patch { patch, files } => {
            let first_path = files.first().map_or_default(|f| resolve_tool_path(f, cwd));
            let args_json = json!({
                "Path": first_path,
                "Patch": patch,
            })
            .to_string();
            let arg_pairs = vec![
                ("Path".to_string(), first_path),
                ("Patch".to_string(), patch.clone()),
            ];
            ("edit_file".to_string(), args_json, arg_pairs)
        }
        Tool::Bash { command, .. } => {
            let summary = single_line_summary(command, 80);
            let args_json = json!({
                "CommandLine": command,
                "WaitMsBeforeAsync": 5000,
                "toolSummary": summary,
            })
            .to_string();
            let arg_pairs = vec![
                ("CommandLine".to_string(), command.clone()),
                ("WaitMsBeforeAsync".to_string(), "5000".to_string()),
                ("toolSummary".to_string(), summary),
            ];
            ("run_command".to_string(), args_json, arg_pairs)
        }
        Tool::WebSearch { .. } | Tool::WebFetch { .. } | Tool::Todo { .. } => {
            let (name, input) = tool.to_claude_shape();
            build_other_tool_parts(&name, &input)
        }
        Tool::Question { questions } => {
            let questions_val = encode_agy_questions(questions);
            let args_json = json!({ "questions": questions_val }).to_string();
            let arg_pairs = vec![("questions".to_string(), questions_val.to_string())];
            ("ask_question".to_string(), args_json, arg_pairs)
        }
        Tool::Other { name, input } => build_other_tool_parts(name, input),
    };

    DbToolCall {
        call_id,
        tool_name,
        args_json,
        arg_pairs,
        tool: tool.clone(),
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
        out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(TABLE[((n >> 6) & 0x3f) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[(n & 0x3f) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(b - b'0' + 52)),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() || !clean.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    let (chunks, _) = clean.as_chunks::<4>();
    for chunk in chunks {
        let c0 = val(chunk[0])?;
        let c1 = val(chunk[1])?;
        let c2 = if chunk[2] == b'=' { 0 } else { val(chunk[2])? };
        let c3 = if chunk[3] == b'=' { 0 } else { val(chunk[3])? };
        let combined = (c0 << 18) | (c1 << 12) | (c2 << 6) | c3;
        out.push(u8::try_from((combined >> 16) & 0xff).ok()?);
        if chunk[2] != b'=' {
            out.push(u8::try_from((combined >> 8) & 0xff).ok()?);
        }
        if chunk[3] != b'=' {
            out.push(u8::try_from(combined & 0xff).ok()?);
        }
    }
    Some(out)
}

fn mime_to_ext(mime: &str) -> &'static str {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "bin",
    }
}

fn push_user_db_step(
    msg: &Message,
    upload_dir: &Path,
    img_seq: &mut usize,
    steps: &mut Vec<DbStep>,
) -> Result<()> {
    let mut text_parts = Vec::new();
    let mut media = Vec::new();
    for block in &msg.content {
        match block {
            Block::Text { text } if !text.trim().is_empty() => {
                text_parts.push(text.trim().to_string());
            }
            Block::Image { media_type, data } => {
                if let Some(bytes) = base64_decode(data) {
                    let ts_ms = msg.timestamp.timestamp_millis().max(0);
                    let ext = mime_to_ext(media_type);
                    let filename = format!("uploaded_media_{ts_ms}_{img_seq}.{ext}");
                    *img_seq += 1;
                    let path = upload_dir.join(filename);
                    atomic_write(&path, &bytes)?;
                    media.push(DbMedia {
                        mime_type: media_type.clone(),
                        uri: path.display().to_string(),
                        bytes,
                    });
                }
            }
            _ => {}
        }
    }
    if !text_parts.is_empty() || !media.is_empty() {
        steps.push(DbStep::UserInput {
            text: text_parts.join("\n\n"),
            media,
            timestamp: msg.timestamp,
            turn_id: Uuid::new_v4().to_string(),
        });
    }
    Ok(())
}

fn build_db_steps(
    common: &Transcript<Common>,
    cwd: &str,
    upload_dir: &Path,
) -> Result<Vec<DbStep>> {
    let mut tool_results: HashMap<String, (ToolOutput, bool)> = HashMap::new();
    for msg in &common.body {
        for block in &msg.content {
            if let Block::ToolResult {
                tool_use_id,
                content,
                is_error,
            } = block
                && !tool_use_id.trim().is_empty()
            {
                tool_results.insert(tool_use_id.clone(), (content.clone(), *is_error));
            }
        }
    }

    let mut steps: Vec<DbStep> = Vec::new();
    let mut img_seq = 0usize;
    for msg in &common.body {
        match msg.role {
            Role::User => push_user_db_step(msg, upload_dir, &mut img_seq, &mut steps)?,
            Role::Assistant => {
                let mut text_parts = Vec::new();
                let mut calls: Vec<(String, DbToolCall)> = Vec::new();
                for block in &msg.content {
                    match block {
                        Block::Text { text } if !text.trim().is_empty() => {
                            text_parts.push(text.trim().to_string());
                        }
                        Block::ToolUse { id, tool } => {
                            calls.push((id.clone(), build_db_tool_call(id, tool, cwd)));
                        }
                        _ => {}
                    }
                }
                if !text_parts.is_empty() || !calls.is_empty() {
                    let turn_id = Uuid::new_v4().to_string();
                    let db_calls: Vec<DbToolCall> = calls.iter().map(|(_, c)| c.clone()).collect();
                    steps.push(DbStep::PlannerResponse {
                        text: text_parts.join("\n\n"),
                        tool_calls: db_calls,
                        timestamp: msg.timestamp,
                        turn_id: turn_id.clone(),
                    });
                    for (orig_id, call) in calls {
                        let (raw_output, is_error) = tool_results.get(&orig_id).map_or_else(
                            || (String::new(), false),
                            |(out, err)| {
                                let text = if !*err
                                    && let Tool::Question { questions } = &call.tool
                                    && let Some(answers) = parse_question_answers(questions, out)
                                {
                                    format_antigravity_question_result(&answers)
                                } else {
                                    out.as_text()
                                };
                                (text, *err)
                            },
                        );
                        let output = truncate_utf8_bytes(&raw_output, MAX_DB_TOOL_OUTPUT_BYTES);
                        steps.push(DbStep::GenericTool {
                            call,
                            output,
                            is_error,
                            timestamp: msg.timestamp,
                            turn_id: turn_id.clone(),
                        });
                    }
                }
            }
        }
    }

    if steps.is_empty() {
        steps.push(DbStep::UserInput {
            text: "Resumed session".to_string(),
            media: Vec::new(),
            timestamp: common.meta.timestamp,
            turn_id: Uuid::new_v4().to_string(),
        });
    }
    Ok(steps)
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn encode_file_uri(cwd: &str) -> String {
    let mut encoded = String::with_capacity(cwd.len() + 7);
    encoded.push_str("file://");
    for byte in cwd.as_bytes() {
        if *byte == b' ' {
            encoded.push_str("%20");
        } else {
            encoded.push(char::from(*byte));
        }
    }
    encoded
}

fn format_agy_db_time(dt: DateTime<Utc>) -> String {
    dt.format("%Y-%m-%d %H:%M:%S%.9f+00:00").to_string()
}

struct PbWriter(Vec<u8>);

impl PbWriter {
    const fn new() -> Self {
        Self(Vec::new())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    fn write_varint(&mut self, mut val: u64) {
        while val >= 0x80 {
            self.0.push(u8::try_from((val & 0x7f) | 0x80).unwrap_or(0));
            val >>= 7;
        }
        self.0.push(u8::try_from(val).unwrap_or(0));
    }

    fn write_tag(&mut self, field: u32, wire_type: u32) {
        self.write_varint(u64::from((field << 3) | wire_type));
    }

    fn write_uint(&mut self, field: u32, val: u64) {
        if val != 0 {
            self.write_uint_always(field, val);
        }
    }

    fn write_uint_always(&mut self, field: u32, val: u64) {
        self.write_tag(field, 0);
        self.write_varint(val);
    }

    fn write_bytes(&mut self, field: u32, data: &[u8]) {
        if !data.is_empty() {
            self.write_tag(field, 2);
            self.write_varint(u64::try_from(data.len()).unwrap_or(0));
            self.0.extend_from_slice(data);
        }
    }

    fn write_str(&mut self, field: u32, text: &str) {
        self.write_bytes(field, text.as_bytes());
    }

    fn write_timestamp(&mut self, field: u32, dt: DateTime<Utc>) {
        let mut ts = Self::new();
        ts.write_uint(1, u64::try_from(dt.timestamp().max(0)).unwrap_or(0));
        ts.write_uint(2, u64::from(dt.timestamp_subsec_nanos()));
        self.write_bytes(field, &ts.into_bytes());
    }
}

fn encode_workspace_msg(cwd_uri: &str) -> Vec<u8> {
    let mut w = PbWriter::new();
    w.write_str(1, cwd_uri);
    w.into_bytes()
}

fn encode_trajectory_metadata_blob(
    cascade_id: &str,
    cwd_uri: &str,
    created_at: DateTime<Utc>,
) -> Vec<u8> {
    let mut w = PbWriter::new();
    w.write_bytes(1, &encode_workspace_msg(cwd_uri));
    w.write_timestamp(2, created_at);
    w.write_str(6, cascade_id);
    w.write_str(7, cwd_uri);
    w.write_str(18, "default-cli-project");
    w.write_uint(25, 1);
    w.into_bytes()
}

fn encode_tool_call(call: &DbToolCall) -> Vec<u8> {
    let mut w = PbWriter::new();
    w.write_str(1, &call.call_id);
    w.write_str(2, &call.tool_name);
    w.write_str(3, &call.args_json);
    w.into_bytes()
}

fn encode_step_metadata(input: &StepMetaInput<'_>) -> Vec<u8> {
    let mut w = PbWriter::new();
    w.write_timestamp(1, input.ts);
    w.write_uint(3, input.source_code);
    if let Some(tc_bytes) = input.tool_call_bytes {
        w.write_bytes(4, tc_bytes);
    }
    w.write_str(12, input.turn_id);

    let mut f20 = PbWriter::new();
    f20.write_str(1, input.trajectory_id);
    f20.write_uint(2, input.idx);
    f20.write_uint(3, 3);
    f20.write_str(4, input.cascade_id);
    w.write_bytes(20, &f20.into_bytes());

    if input.source_code == 2 {
        w.write_timestamp(32, input.ts);
    }
    if input.is_generic {
        w.write_uint(38, 1);
    }
    w.into_bytes()
}

fn encode_user_input_step(
    meta_bytes: &[u8],
    text: &str,
    cwd_uri: &str,
    media: &[DbMedia],
) -> Vec<u8> {
    let mut w = PbWriter::new();
    w.write_uint(1, 14);
    w.write_uint(4, 3);
    w.write_bytes(5, meta_bytes);

    let mut f3 = PbWriter::new();
    f3.write_str(1, text);
    let mut f12 = PbWriter::new();
    f12.write_str(12, cwd_uri);

    let mut f19 = PbWriter::new();
    f19.write_str(2, text);
    f19.write_bytes(3, &f3.into_bytes());
    for m in media {
        let mut f9 = PbWriter::new();
        f9.write_str(1, &m.mime_type);
        f9.write_bytes(2, &m.bytes);
        f9.write_str(4, "clipboard");
        f9.write_str(5, &m.uri);
        f19.write_bytes(9, &f9.into_bytes());
    }
    f19.write_bytes(12, &f12.into_bytes());

    w.write_bytes(19, &f19.into_bytes());
    w.into_bytes()
}

fn encode_planner_response_step(
    meta_bytes: &[u8],
    text: &str,
    tool_calls: &[DbToolCall],
) -> Vec<u8> {
    let mut w = PbWriter::new();
    w.write_uint(1, 15);
    w.write_uint(4, 3);
    w.write_bytes(5, meta_bytes);

    let mut f20 = PbWriter::new();
    if !text.is_empty() {
        f20.write_str(1, text);
    }
    for tc in tool_calls {
        f20.write_bytes(7, &encode_tool_call(tc));
    }
    if !text.is_empty() {
        f20.write_str(8, text);
    }
    f20.write_uint(12, 2);

    w.write_bytes(20, &f20.into_bytes());
    w.into_bytes()
}

fn count_text_lines(text: &str) -> u64 {
    if text.is_empty() {
        0
    } else {
        u64::try_from(text.lines().count().max(1)).unwrap_or(0)
    }
}

fn line_diff_counts(old_string: &str, new_string: &str) -> (u64, u64) {
    (count_text_lines(new_string), count_text_lines(old_string))
}

fn patch_diff_counts(patch: &str) -> (u64, u64) {
    let mut added = 0u64;
    let mut removed = 0u64;
    for line in patch.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

fn encode_display_file_diff(uri: &str, added: u64, removed: u64) -> Vec<u8> {
    let mut counts = PbWriter::new();
    counts.write_uint(1, added);
    counts.write_uint(2, removed);

    let mut f4 = PbWriter::new();
    f4.write_str(1, uri);
    f4.write_bytes(2, &counts.into_bytes());

    let mut item = PbWriter::new();
    item.write_bytes(4, &f4.into_bytes());
    item.into_bytes()
}

fn encode_display_file_ref(uri: &str, start_line: Option<u64>, end_line: Option<u64>) -> Vec<u8> {
    let mut f2 = PbWriter::new();
    f2.write_str(1, uri);
    if let Some(start) = start_line {
        f2.write_uint(2, start);
    }
    if let Some(end) = end_line {
        f2.write_uint(3, end);
    }

    let mut item = PbWriter::new();
    item.write_bytes(2, &f2.into_bytes());
    item.into_bytes()
}

fn encode_any_file_edit(edit_type: u64, abs_path: &str, added: u64, removed: u64) -> Vec<u8> {
    let mut counts = PbWriter::new();
    counts.write_uint(1, added);
    counts.write_uint(2, removed);

    let mut body = PbWriter::new();
    body.write_uint(1, edit_type);
    body.write_str(2, abs_path);
    body.write_bytes(4, &counts.into_bytes());

    let mut any = PbWriter::new();
    any.write_str(1, "type.googleapis.com/exa.cortex.core.tools.FileEdit");
    any.write_bytes(2, &body.into_bytes());
    any.into_bytes()
}

fn encode_read_display_and_any(
    file_path: &str,
    offset: Option<u64>,
    limit: Option<u64>,
    cwd: &str,
) -> (Vec<u8>, Option<Vec<u8>>) {
    let abs = resolve_tool_path(file_path, cwd);
    let uri = encode_file_uri(&abs);
    let (start_line, end_line) = read_line_range(offset, limit);

    let mut f3 = PbWriter::new();
    f3.write_str(5, "Analyzed");
    f3.write_str(6, "description");
    f3.write_str(7, "files");
    f3.write_bytes(9, &encode_display_file_ref(&uri, start_line, end_line));

    let mut any_body = PbWriter::new();
    any_body.write_str(3, &abs);
    if let Some(start) = start_line {
        any_body.write_uint(4, start);
    }
    if let Some(end) = end_line {
        any_body.write_uint(5, end);
    }
    let mut f6 = PbWriter::new();
    f6.write_str(1, "type.googleapis.com/exa.cortex.core.tools.ReadFile");
    f6.write_bytes(2, &any_body.into_bytes());

    (f3.into_bytes(), Some(f6.into_bytes()))
}

fn encode_edited_display_and_any(
    edit_type: u64,
    abs: &str,
    added: u64,
    removed: u64,
) -> (Vec<u8>, Option<Vec<u8>>) {
    let uri = encode_file_uri(abs);
    let mut f3 = PbWriter::new();
    f3.write_str(5, "Edited");
    f3.write_str(6, "edit");
    f3.write_str(7, "edits");
    f3.write_bytes(9, &encode_display_file_ref(&uri, None, None));
    f3.write_bytes(9, &encode_display_file_diff(&uri, added, removed));

    (
        f3.into_bytes(),
        Some(encode_any_file_edit(edit_type, abs, added, removed)),
    )
}

fn encode_patch_display_and_any(
    patch: &str,
    files: &[String],
    cwd: &str,
) -> (Vec<u8>, Option<Vec<u8>>) {
    let (added, removed) = patch_diff_counts(patch);
    let mut f3 = PbWriter::new();
    f3.write_str(5, "Edited");
    f3.write_str(6, "edit");
    f3.write_str(7, "edits");

    let mut first_abs = None;
    for file in files {
        let abs = resolve_tool_path(file, cwd);
        let uri = encode_file_uri(&abs);
        f3.write_bytes(9, &encode_display_file_ref(&uri, None, None));
        if first_abs.is_none() {
            first_abs = Some((abs, uri));
        }
    }
    let f6 = first_abs.map(|(abs, uri)| {
        f3.write_bytes(9, &encode_display_file_diff(&uri, added, removed));
        encode_any_file_edit(3, &abs, added, removed)
    });
    (f3.into_bytes(), f6)
}

fn encode_bash_display_and_any(
    command: &str,
    workdir: Option<&str>,
    output: &str,
    is_error: bool,
    cwd: &str,
) -> (Vec<u8>, Option<Vec<u8>>) {
    let eff_cwd = workdir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(cwd);
    let summary = single_line_summary(command, 80);
    let exit_code = u64::from(is_error);

    let mut f9 = PbWriter::new();
    f9.write_str(1, &summary);

    let mut cmd_info = PbWriter::new();
    cmd_info.write_str(1, command);
    cmd_info.write_str(2, eff_cwd);
    cmd_info.write_uint_always(3, exit_code);
    cmd_info.write_str(4, output);

    let mut f10 = PbWriter::new();
    f10.write_bytes(3, &cmd_info.into_bytes());

    let mut f3 = PbWriter::new();
    f3.write_str(5, "Ran");
    f3.write_str(6, "terminal");
    f3.write_str(7, "terminal");
    f3.write_bytes(9, &f9.into_bytes());
    f3.write_bytes(10, &f10.into_bytes());

    let mut any_body = PbWriter::new();
    any_body.write_str(5, "bash");
    any_body.write_str(6, command);
    any_body.write_str(7, eff_cwd);
    let mut f6 = PbWriter::new();
    f6.write_str(1, "type.googleapis.com/exa.cortex.core.tools.RunCommand");
    f6.write_bytes(2, &any_body.into_bytes());

    (f3.into_bytes(), Some(f6.into_bytes()))
}

fn encode_tool_display_and_any(
    tool: &Tool,
    output: &str,
    is_error: bool,
    cwd: &str,
) -> (Vec<u8>, Option<Vec<u8>>) {
    match tool {
        Tool::Read {
            file_path,
            offset,
            limit,
        } => encode_read_display_and_any(file_path, *offset, *limit, cwd),
        Tool::Write { file_path, content } => {
            let abs = resolve_tool_path(file_path, cwd);
            encode_edited_display_and_any(2, &abs, count_text_lines(content), 0)
        }
        Tool::Edit {
            file_path,
            old_string,
            new_string,
            ..
        } => {
            let abs = resolve_tool_path(file_path, cwd);
            let (added, removed) = line_diff_counts(old_string, new_string);
            encode_edited_display_and_any(3, &abs, added, removed)
        }
        Tool::MultiEdit { file_path, edits } => {
            let abs = resolve_tool_path(file_path, cwd);
            let (added, removed) = edits.iter().fold((0u64, 0u64), |(a, r), op| {
                let (ea, er) = line_diff_counts(&op.old_string, &op.new_string);
                (a + ea, r + er)
            });
            encode_edited_display_and_any(3, &abs, added, removed)
        }
        Tool::Patch { patch, files } => encode_patch_display_and_any(patch, files, cwd),
        Tool::Bash { command, workdir } => {
            encode_bash_display_and_any(command, workdir.as_deref(), output, is_error, cwd)
        }
        Tool::WebSearch { .. } | Tool::WebFetch { .. } | Tool::Todo { .. } => {
            let (name, _) = tool.to_claude_shape();
            let mut f9 = PbWriter::new();
            f9.write_str(1, &name);

            let mut f3 = PbWriter::new();
            f3.write_str(5, "Ran");
            f3.write_str(6, "build");
            f3.write_str(7, "tools");
            f3.write_bytes(9, &f9.into_bytes());

            (f3.into_bytes(), None)
        }
        Tool::Question { .. } => {
            let mut f9 = PbWriter::new();
            f9.write_str(1, "ask_question");

            let mut f3 = PbWriter::new();
            f3.write_str(5, "Ran");
            f3.write_str(6, "build");
            f3.write_str(7, "tools");
            f3.write_bytes(9, &f9.into_bytes());

            (f3.into_bytes(), None)
        }
        Tool::Other { name, .. } => {
            let mut f9 = PbWriter::new();
            f9.write_str(1, name);

            let mut f3 = PbWriter::new();
            f3.write_str(5, "Ran");
            f3.write_str(6, "build");
            f3.write_str(7, "tools");
            f3.write_bytes(9, &f9.into_bytes());

            (f3.into_bytes(), None)
        }
    }
}

fn encode_generic_tool_step(
    meta_bytes: &[u8],
    call: &DbToolCall,
    output: &str,
    is_error: bool,
    cwd: &str,
) -> Vec<u8> {
    let mut w = PbWriter::new();
    w.write_uint(1, 132);
    w.write_uint(4, 3);
    w.write_bytes(5, meta_bytes);

    let mut f140 = PbWriter::new();
    for (k, v) in &call.arg_pairs {
        let mut pair = PbWriter::new();
        pair.write_str(1, k);
        pair.write_str(2, v);
        f140.write_bytes(1, &pair.into_bytes());
    }

    let (display_bytes, any_bytes) = encode_tool_display_and_any(&call.tool, output, is_error, cwd);
    let mut f2 = PbWriter::new();
    f2.write_str(1, output);
    f2.write_bytes(3, &display_bytes);
    if let Some(any) = any_bytes {
        f2.write_bytes(6, &any);
    }
    f140.write_bytes(2, &f2.into_bytes());

    w.write_bytes(140, &f140.into_bytes());
    w.into_bytes()
}

fn encode_raw_summary(input: &SummaryProtoInput<'_>) -> Vec<u8> {
    let mut w = PbWriter::new();
    w.write_str(1, input.preview);
    w.write_uint(2, input.step_count);
    w.write_timestamp(3, input.last_mod);
    w.write_str(4, input.trajectory_id);
    w.write_uint(5, 1);
    w.write_timestamp(7, input.created_at);
    w.write_bytes(9, &encode_workspace_msg(input.cwd_uri));
    w.write_timestamp(10, input.last_user_ts);

    let mut f15 = PbWriter::new();
    f15.write_str(1, input.title);
    f15.write_uint(21, 1);
    w.write_bytes(15, &f15.into_bytes());

    w.write_uint(16, input.last_user_idx);
    w.write_bytes(17, input.traj_meta_blob);
    w.write_uint(22, 4);
    w.write_uint(28, 4);
    w.into_bytes()
}

fn agy_sql_err(source: rusqlite::Error) -> Error {
    Error::Sqlite {
        harness: Antigravity::NAME,
        source,
    }
}

fn encode_db_step_row(
    input: &ConversationDbInput<'_>,
    idx: usize,
    step: &DbStep,
) -> (i64, Vec<u8>, Vec<u8>) {
    let step_idx = u64::try_from(idx).unwrap_or(0);
    match step {
        DbStep::UserInput {
            text,
            media,
            timestamp,
            turn_id,
        } => {
            let meta = encode_step_metadata(&StepMetaInput {
                trajectory_id: input.trajectory_id,
                cascade_id: input.cascade_id,
                idx: step_idx,
                source_code: 4,
                ts: *timestamp,
                turn_id,
                tool_call_bytes: None,
                is_generic: false,
            });
            let payload = encode_user_input_step(&meta, text, input.cwd_uri, media);
            (14i64, meta, payload)
        }
        DbStep::PlannerResponse {
            text,
            tool_calls,
            timestamp,
            turn_id,
        } => {
            let meta = encode_step_metadata(&StepMetaInput {
                trajectory_id: input.trajectory_id,
                cascade_id: input.cascade_id,
                idx: step_idx,
                source_code: 2,
                ts: *timestamp,
                turn_id,
                tool_call_bytes: None,
                is_generic: false,
            });
            let payload = encode_planner_response_step(&meta, text, tool_calls);
            (15i64, meta, payload)
        }
        DbStep::GenericTool {
            call,
            output,
            is_error,
            timestamp,
            turn_id,
        } => {
            let tc_bytes = encode_tool_call(call);
            let meta = encode_step_metadata(&StepMetaInput {
                trajectory_id: input.trajectory_id,
                cascade_id: input.cascade_id,
                idx: step_idx,
                source_code: 2,
                ts: *timestamp,
                turn_id,
                tool_call_bytes: Some(&tc_bytes),
                is_generic: true,
            });
            let payload = encode_generic_tool_step(&meta, call, output, *is_error, input.cwd);
            (132i64, meta, payload)
        }
    }
}

fn write_conversation_db(input: &ConversationDbInput<'_>) -> Result<()> {
    if let Some(parent) = input.conv_db_path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| Error::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let mut conn = Connection::open(input.conv_db_path).map_err(agy_sql_err)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA user_version = 1;
         CREATE TABLE IF NOT EXISTS `trajectory_meta` (`trajectory_id` text,`cascade_id` text,`trajectory_type` integer,`source` integer,PRIMARY KEY (`trajectory_id`));
         CREATE TABLE IF NOT EXISTS `steps` (`idx` integer,`step_type` integer NOT NULL DEFAULT 0,`status` integer NOT NULL DEFAULT 0,`has_subtrajectory` numeric NOT NULL DEFAULT false,`metadata` blob,`error_details` blob,`permissions` blob,`task_details` blob,`render_info` blob,`step_payload` blob,`step_format` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
         CREATE INDEX IF NOT EXISTS `idx_steps_status` ON `steps`(`status`);
         CREATE INDEX IF NOT EXISTS `idx_steps_step_type` ON `steps`(`step_type`);
         CREATE TABLE IF NOT EXISTS `gen_metadata` (`idx` integer,`data` blob,`size` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
         CREATE TABLE IF NOT EXISTS `executor_metadata` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
         CREATE TABLE IF NOT EXISTS `parent_references` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
         CREATE TABLE IF NOT EXISTS `trajectory_metadata_blob` (`id` text DEFAULT \"main\",`data` blob,PRIMARY KEY (`id`));
         CREATE TABLE IF NOT EXISTS `battle_mode_infos` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));",
    )
    .map_err(agy_sql_err)?;

    let tx = conn.transaction().map_err(agy_sql_err)?;
    tx.execute(
        "INSERT OR REPLACE INTO trajectory_meta (trajectory_id, cascade_id, trajectory_type, source)
         VALUES (?1, ?2, 4, 17)",
        rusqlite::params![input.trajectory_id, input.cascade_id],
    )
    .map_err(agy_sql_err)?;
    tx.execute(
        "INSERT OR REPLACE INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)",
        rusqlite::params![input.traj_meta_blob],
    )
    .map_err(agy_sql_err)?;

    for (idx, step) in input.steps.iter().enumerate() {
        let (step_type, meta_blob, payload_blob) = encode_db_step_row(input, idx, step);
        tx.execute(
            "INSERT INTO steps (idx, step_type, status, has_subtrajectory, metadata, step_payload, step_format)
             VALUES (?1, ?2, 3, 0, ?3, ?4, 0)",
            rusqlite::params![
                i64::try_from(idx).unwrap_or(0),
                step_type,
                meta_blob,
                payload_blob
            ],
        )
        .map_err(agy_sql_err)?;
    }

    tx.commit().map_err(agy_sql_err)?;
    Ok(())
}

fn write_summary_row(row: &SummaryDbRow<'_>) -> Result<()> {
    if let Some(parent) = row.db_path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| Error::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let conn = Connection::open(row.db_path).map_err(agy_sql_err)?;
    conn.busy_timeout(Duration::from_secs(2))
        .map_err(agy_sql_err)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE IF NOT EXISTS `conversation_summaries` (
             `conversation_id` text,
             `title` text NOT NULL DEFAULT \"\",
             `preview` text NOT NULL DEFAULT \"\",
             `step_count` integer NOT NULL DEFAULT 0,
             `last_modified_time` datetime NOT NULL,
             `workspace_uris` text NOT NULL,
             `status` text NOT NULL DEFAULT \"\",
             `source` text NOT NULL DEFAULT \"\",
             `project_id` text NOT NULL DEFAULT \"\",
             `agent_name` text NOT NULL DEFAULT \"\",
             `parent_conversation_id` text NOT NULL DEFAULT \"\",
             `nesting_depth` integer NOT NULL DEFAULT 0,
             `battle_id` text NOT NULL DEFAULT \"\",
             `winning_conversation_id` text NOT NULL DEFAULT \"\",
             `not_fully_idle` numeric NOT NULL DEFAULT false,
             `killed` numeric NOT NULL DEFAULT false,
             `last_user_input_time` datetime NOT NULL,
             `last_user_input_step_index` integer NOT NULL DEFAULT -1,
             `app_data_dir` text NOT NULL DEFAULT \"\",
             `raw_summary` blob,
             `group_id` text NOT NULL DEFAULT \"\",
             PRIMARY KEY (`conversation_id`)
         );",
    )
    .map_err(agy_sql_err)?;

    let last_mod_str = format_agy_db_time(row.last_mod);
    let last_user_str = format_agy_db_time(row.last_user_ts);
    conn.execute(
        "INSERT OR REPLACE INTO conversation_summaries (
             conversation_id, title, preview, step_count, last_modified_time,
             workspace_uris, status, source, project_id, last_user_input_time,
             last_user_input_step_index, app_data_dir, raw_summary
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', '', 'default-cli-project', ?7, ?8, 'antigravity-cli', ?9)",
        rusqlite::params![
            row.cascade_id,
            row.title,
            row.preview,
            row.step_count,
            last_mod_str,
            row.workspace_uris,
            last_user_str,
            row.last_user_idx,
            row.raw_summary
        ],
    )
    .map_err(agy_sql_err)?;
    Ok(())
}

fn parse_first_workspace_uri(raw: &str) -> Option<String> {
    let arr: Vec<Value> = serde_json::from_str(raw).ok()?;
    let first = arr.iter().find_map(Value::as_str)?;
    let path_part = first.strip_prefix("file://").unwrap_or(first);
    if path_part.trim().is_empty() {
        return None;
    }
    Some(percent_decode(path_part))
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_agy_datetime(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let iso = trimmed.replacen(' ', "T", 1);
    let dt = DateTime::parse_from_rfc3339(&iso).ok()?.with_timezone(&Utc);
    (dt.year() > 1970).then_some(dt)
}

impl SessionReader for AntigravityStore {
    type H = Antigravity;
    type Ref = PathBuf;

    fn discover(&self) -> Result<Vec<Discovered<Self::Ref>>> {
        let db_path = self.root.join("conversation_summaries.db");
        let mut items = if db_path.is_file() {
            self.discover_from_db(&db_path)?
        } else {
            self.discover_from_filesystem()
        };
        items.sort_by(|a, b| {
            let ta = a.updated_at.unwrap_or(a.meta.timestamp);
            let tb = b.updated_at.unwrap_or(b.meta.timestamp);
            tb.cmp(&ta)
        });
        Ok(items)
    }

    fn load(&self, reference: &Self::Ref) -> Result<Transcript<Self::H>> {
        let text = std::fs::read_to_string(reference).map_err(|source| Error::Io {
            path: reference.clone(),
            source,
        })?;
        Antigravity::from_text(&text)
    }
}

impl SessionWriter for AntigravityStore {
    type H = Antigravity;
    type Ref = PathBuf;

    fn save(&self, transcript: &Transcript<Self::H>) -> Result<Saved<Self::Ref>> {
        let common = Antigravity::to_common(transcript)?;
        self.save_native_db(&common, Some(transcript))
    }

    fn save_common(&self, common: &Transcript<Common>) -> Result<Saved<Self::Ref>> {
        self.save_native_db(common, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|win| win == needle)
    }

    fn tool_result(id: &str, text: &str) -> Block {
        Block::ToolResult {
            tool_use_id: id.to_string(),
            content: ToolOutput::Text(text.to_string()),
            is_error: false,
        }
    }

    fn sample_tool_transcript(ts: DateTime<Utc>) -> Transcript<Common> {
        let tool_uses = vec![
            Block::Text {
                text: "Running checks and updates.".to_string(),
            },
            Block::ToolUse {
                id: "tc_read".to_string(),
                tool: Tool::Read {
                    file_path: "src/main.rs".to_string(),
                    offset: Some(1),
                    limit: Some(20),
                },
            },
            Block::ToolUse {
                id: "tc_edit".to_string(),
                tool: Tool::Edit {
                    file_path: "src/main.rs".to_string(),
                    old_string: "fn old() {}".to_string(),
                    new_string: "fn new() {}\n// ok".to_string(),
                    replace_all: false,
                },
            },
            Block::ToolUse {
                id: "tc_write".to_string(),
                tool: Tool::Write {
                    file_path: "README.md".to_string(),
                    content: "# Demo\nUpdated".to_string(),
                },
            },
            Block::ToolUse {
                id: "tc_bash".to_string(),
                tool: Tool::Bash {
                    command: "cargo test".to_string(),
                    workdir: None,
                },
            },
        ];
        Transcript::new(
            Meta {
                id: "src-session".to_string(),
                source_harness: Some(HarnessId::ClaudeCode),
                timestamp: ts,
                cwd: Some("/workspace/demo".to_string()),
                git_branch: None,
                title: Some("Native tool export".to_string()),
                model: Some("claude-sonnet-4-6".to_string()),
                cli_version: None,
            },
            vec![
                Message {
                    role: Role::User,
                    content: vec![Block::Text {
                        text: "Inspect and update main.rs".to_string(),
                    }],
                    timestamp: ts,
                    model: None,
                    stop_reason: None,
                },
                Message {
                    role: Role::Assistant,
                    content: tool_uses,
                    timestamp: ts,
                    model: Some("claude-sonnet-4-6".to_string()),
                    stop_reason: Some(StopReason::ToolUse),
                },
                Message {
                    role: Role::User,
                    content: vec![
                        tool_result("tc_read", "fn old() {}"),
                        tool_result("tc_edit", "Edited src/main.rs"),
                        tool_result("tc_write", "Created README.md"),
                        tool_result("tc_bash", "test result: ok"),
                    ],
                    timestamp: ts,
                    model: None,
                    stop_reason: None,
                },
                Message {
                    role: Role::Assistant,
                    content: vec![Block::Text {
                        text: "All done.".to_string(),
                    }],
                    timestamp: ts,
                    model: Some("claude-sonnet-4-6".to_string()),
                    stop_reason: Some(StopReason::EndTurn),
                },
            ],
        )
    }

    #[test]
    fn save_common_writes_native_tool_steps_to_db()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let store = AntigravityStore::new(dir.path());
        let common = sample_tool_transcript(Utc::now());

        let saved = store.save_common(&common)?;
        let conn = Connection::open(&saved.reference)?;
        let mut stmt = conn.prepare("SELECT step_type, step_payload FROM steps ORDER BY idx")?;
        let rows: Vec<(i64, Vec<u8>)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let types: Vec<i64> = rows.iter().map(|(t, _)| *t).collect();
        assert_eq!(types, vec![14, 15, 132, 132, 132, 132, 15]);

        for (step_type, payload) in &rows {
            if *step_type == 15 {
                assert!(!contains_bytes(payload, b"[Read "));
                assert!(!contains_bytes(payload, b"[Edit "));
                assert!(!contains_bytes(payload, b"[Write "));
                assert!(!contains_bytes(payload, b"[Bash: "));
            }
        }

        let generic_payloads: Vec<&[u8]> = rows
            .iter()
            .filter(|(t, _)| *t == 132)
            .map(|(_, p)| p.as_slice())
            .collect();
        assert_eq!(generic_payloads.len(), 4);

        assert!(contains_bytes(generic_payloads[0], b"read_file"));
        assert!(contains_bytes(generic_payloads[0], b"Analyzed"));
        assert!(contains_bytes(generic_payloads[0], b"ReadFile"));

        assert!(contains_bytes(generic_payloads[1], b"edit_file"));
        assert!(contains_bytes(generic_payloads[1], b"Edited"));
        assert!(contains_bytes(generic_payloads[1], b"FileEdit"));

        assert!(contains_bytes(generic_payloads[2], b"write_file"));
        assert!(contains_bytes(generic_payloads[2], b"Edited"));
        assert!(contains_bytes(generic_payloads[2], b"FileEdit"));

        assert!(contains_bytes(generic_payloads[3], b"run_command"));
        assert!(contains_bytes(generic_payloads[3], b"Ran"));
        assert!(contains_bytes(generic_payloads[3], b"RunCommand"));

        Ok(())
    }

    #[test]
    fn base64_roundtrip_works() {
        let raw = b"\x89PNG\r\n\x1a\nhello-image";
        let encoded = base64_encode(raw);
        let decoded = base64_decode(&encoded);
        assert_eq!(decoded.as_deref(), Some(raw.as_slice()));
    }

    #[test]
    fn save_and_load_common_preserves_images_natively()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let store = AntigravityStore::new(dir.path());
        let ts = Utc::now();
        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let b64 = base64_encode(png_bytes);

        let common = Transcript::new(
            Meta {
                id: "ses-img-1".to_string(),
                source_harness: Some(HarnessId::ClaudeCode),
                timestamp: ts,
                cwd: Some("/tmp/repo".to_string()),
                git_branch: None,
                title: Some("Image Handoff".to_string()),
                model: None,
                cli_version: None,
            },
            vec![Message {
                role: Role::User,
                content: vec![
                    Block::Text {
                        text: "Check this screenshot".to_string(),
                    },
                    Block::Image {
                        media_type: "image/png".to_string(),
                        data: b64.clone(),
                    },
                ],
                timestamp: ts,
                model: None,
                stop_reason: None,
            }],
        );

        let saved = store.save_common(&common)?;
        let conn = Connection::open(&saved.reference)?;
        let payload: Vec<u8> =
            conn.query_row("SELECT step_payload FROM steps WHERE idx = 0", [], |r| {
                r.get(0)
            })?;
        assert!(contains_bytes(&payload, b"image/png"));
        assert!(contains_bytes(&payload, b"clipboard"));
        assert!(contains_bytes(&payload, png_bytes));

        let upload_dir = dir
            .path()
            .join("brain")
            .join(&saved.id)
            .join(".user_uploaded");
        let uploaded_files: Vec<PathBuf> = std::fs::read_dir(&upload_dir)?
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .collect();
        assert_eq!(uploaded_files.len(), 1);
        assert_eq!(std::fs::read(&uploaded_files[0])?, png_bytes);

        let transcript_path = dir
            .path()
            .join("brain")
            .join(&saved.id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let reloaded = store.load_common(&transcript_path)?;
        assert_eq!(reloaded.body.len(), 1);
        assert_eq!(
            reloaded.body[0].content,
            vec![
                Block::Text {
                    text: "Check this screenshot".to_string(),
                },
                Block::Image {
                    media_type: "image/png".to_string(),
                    data: b64,
                },
            ]
        );

        Ok(())
    }
}
