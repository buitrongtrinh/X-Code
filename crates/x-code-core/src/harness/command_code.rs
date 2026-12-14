//! Native codec and local store for **Command Code** (`~/.commandcode/projects/`).
//!
//! Verified against `command-code` 1.93.5 (`parseV3Lines`, `migrateToV3`,
//! `toStoredEntry` / `fromV2`, and `readSessionMeta`):
//! - Sessions live at `~/.commandcode/projects/<slug>/<session-id>.jsonl`
//!   alongside `<session-id>.meta.json`.
//! - Format **V3** (current): line 1 is `{"type":"session","version":3,"id":...,"timestamp":...,"cwd":...}`,
//!   followed by tree entries `{"type":"message","id":"<8-hex>","parentId":...,"timestamp":...,"message":{...}}`.
//! - Format **V2** (legacy Vercel AI SDK entries): lines with `role: "user" | "assistant" | "tool"`,
//!   `content` (`tool-call` / `tool-result`), and `metadata.version == 2`.
//! - [`CommandCode`] reads V3, V2, and Pi-style entries seamlessly and always
//!   emits clean V3 sessions on write.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::harness::{
    HarnessId, atomic_write, det_uuid, encode_project_slug, file_mtime, home_dir, parse_data_url,
    parse_timestamp, walk_files,
};
use crate::ir::{
    Block, Message, Meta, QuestionItem, Role, StopReason, ToolOutput, collect_question_tools,
    format_claude_question_text, normalize_tool, parse_question_answers,
};
use crate::traits::{
    Common, Discovered, FromCommon, Harness, Saved, SessionReader, SessionWriter, TextParser,
    TextSerializer, ToCommon, Transcript,
};
use crate::tree::{TreeNode, active_branch_indices};

/// Marker type for Command Code sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandCode;

impl Harness for CommandCode {
    const NAME: &'static str = "command_code";
    type Body = CommandCodeSession;
}

/// Parsed Command Code session body (header + tree entries + optional sidecar meta).
#[derive(Debug, Clone, PartialEq)]
pub struct CommandCodeSession {
    pub header: Option<Value>,
    pub sidecar_meta: Option<CommandCodeSidecarMeta>,
    pub entries: Vec<CommandCodeEntry>,
}

/// Companion `<session-id>.meta.json` sidecar file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandCodeSidecarMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, alias = "name", skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(
        default,
        rename = "gitBranch",
        alias = "git_branch",
        skip_serializing_if = "Option::is_none"
    )]
    pub git_branch: Option<String>,
    #[serde(default, rename = "createdAt", skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

/// One parsed JSONL line inside a Command Code session transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandCodeEntry {
    pub entry_type: String,
    pub id: Option<String>,
    pub parent_id: Option<String>,
    pub timestamp: Option<DateTime<Utc>>,
    pub raw: Value,
}

impl CommandCodeEntry {
    fn from_value(raw: Value) -> Option<Self> {
        let obj = raw.as_object()?;
        // V3 lines carry `type`, while V2 lines carry top-level `role` + `content`.
        let entry_type = if let Some(t) = obj.get("type").and_then(Value::as_str) {
            t.to_string()
        } else if obj.get("role").and_then(Value::as_str).is_some() {
            "v2_message".to_string()
        } else {
            return None;
        };

        let id = obj
            .get("id")
            .or_else(|| obj.get("uuid"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let parent_id = obj
            .get("parentId")
            .or_else(|| obj.get("parentUuid"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let timestamp = obj.get("timestamp").and_then(parse_timestamp).or_else(|| {
            obj.get("message")
                .and_then(|m| m.get("timestamp"))
                .and_then(parse_timestamp)
        });

        Some(Self {
            entry_type,
            id,
            parent_id,
            timestamp,
            raw,
        })
    }

    fn is_header(&self) -> bool {
        matches!(
            self.entry_type.as_str(),
            "session" | "header" | "session_header"
        )
    }

    fn is_conversational(&self) -> bool {
        match self.entry_type.as_str() {
            "message" | "user" | "assistant" => self.raw.get("message").is_some(),
            "v2_message" => matches!(
                self.raw.get("role").and_then(Value::as_str),
                Some("user" | "assistant" | "tool")
            ),
            _ => false,
        }
    }
}

impl TextParser for CommandCode {
    fn from_text(text: &str) -> Result<Transcript<Self>> {
        let mut header = None;
        let mut entries = Vec::new();

        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let Some(entry) = CommandCodeEntry::from_value(value) else {
                continue;
            };
            if header.is_none() && entry.is_header() {
                header = Some(entry.raw.clone());
            } else {
                entries.push(entry);
            }
        }

        if header.is_none() && entries.is_empty() {
            return Err(Error::Parse {
                harness: Self::NAME,
                message: "no valid Command Code JSONL records found".into(),
            });
        }

        let session = CommandCodeSession {
            header,
            sidecar_meta: None,
            entries,
        };
        let meta = extract_meta(&session);
        Ok(Transcript::new(meta, session))
    }
}

impl TextSerializer for CommandCode {
    fn to_text(transcript: &Transcript<Self>) -> Result<String> {
        let mut out = String::new();
        if let Some(hdr) = &transcript.body.header {
            let line = serde_json::to_string(hdr).map_err(|err| Error::Serialize {
                harness: Self::NAME,
                message: err.to_string(),
            })?;
            out.push_str(&line);
            out.push('\n');
        }
        for entry in &transcript.body.entries {
            let line = serde_json::to_string(&entry.raw).map_err(|err| Error::Serialize {
                harness: Self::NAME,
                message: err.to_string(),
            })?;
            out.push_str(&line);
            out.push('\n');
        }
        Ok(out)
    }
}

impl ToCommon for CommandCode {
    #[allow(clippy::too_many_lines)]
    fn to_common(transcript: &Transcript<Self>) -> Result<Transcript<Common>> {
        let nodes: Vec<TreeNode<'_>> = transcript
            .body
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| TreeNode {
                index,
                id: entry.id.as_deref(),
                parent_id: entry.parent_id.as_deref(),
                timestamp: entry.timestamp,
                is_conversational: entry.is_conversational(),
            })
            .collect();

        let active_indices = active_branch_indices(&nodes);
        let mut messages = Vec::new();

        for idx in active_indices {
            let entry = &transcript.body.entries[idx];
            if !entry.is_conversational() {
                continue;
            }
            let ts = entry.timestamp.unwrap_or(transcript.meta.timestamp);

            if entry.entry_type == "v2_message" {
                if let Some(msg) = parse_v2_entry(&entry.raw, ts) {
                    messages.push(msg);
                }
                continue;
            }

            let Some(msg_obj) = entry.raw.get("message").and_then(Value::as_object) else {
                continue;
            };
            let role_str = msg_obj
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or(entry.entry_type.as_str());

            match role_str {
                "user" => {
                    let blocks = parse_content(msg_obj.get("content"));
                    if !blocks.is_empty() {
                        messages.push(Message {
                            role: Role::User,
                            content: blocks,
                            timestamp: ts,
                            model: None,
                            stop_reason: None,
                        });
                    }
                }
                "assistant" => {
                    let blocks = parse_content(msg_obj.get("content"));
                    if !blocks.is_empty() {
                        let model = entry
                            .raw
                            .get("model")
                            .or_else(|| msg_obj.get("model"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        let stop_reason = msg_obj
                            .get("stopReason")
                            .or_else(|| msg_obj.get("stop_reason"))
                            .and_then(Value::as_str)
                            .map(parse_stop_reason);
                        messages.push(Message {
                            role: Role::Assistant,
                            content: blocks,
                            timestamp: ts,
                            model,
                            stop_reason,
                        });
                    }
                }
                "toolResult" | "tool_result" | "tool" => {
                    let tool_use_id = msg_obj
                        .get("toolCallId")
                        .or_else(|| msg_obj.get("tool_call_id"))
                        .or_else(|| msg_obj.get("tool_use_id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let is_error = msg_obj
                        .get("isError")
                        .or_else(|| msg_obj.get("is_error"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let content = parse_tool_output(msg_obj.get("content"));
                    messages.push(Message {
                        role: Role::User,
                        content: vec![Block::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                        }],
                        timestamp: ts,
                        model: None,
                        stop_reason: None,
                    });
                }
                _ => {}
            }
        }

        let mut meta = transcript.meta.clone();
        if meta.title.is_none() {
            meta.title = meta.effective_title(&messages);
        }
        Ok(Transcript::new(meta, messages))
    }
}

impl FromCommon for CommandCode {
    fn from_common(transcript: &Transcript<Common>) -> Result<Transcript<Self>> {
        let session_id = if transcript.meta.id.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            transcript.meta.id.clone()
        };

        let same_harness = transcript.meta.source_harness == Some(HarnessId::CommandCode);
        let mut meta = transcript.meta.clone();
        meta.id.clone_from(&session_id);
        meta.source_harness = Some(HarnessId::CommandCode);
        if !same_harness {
            meta.model = None;
            meta.cli_version = None;
        }
        if meta.title.is_none() {
            meta.title = meta.effective_title(&transcript.body);
        }

        let created_iso = meta.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true);
        let cwd = meta.cwd.clone().unwrap_or_default();

        // Command Code V3 header (`version: 3`, `isSessionHeaderV3`).
        let header = json!({
            "type": "session",
            "version": 3,
            "id": session_id,
            "timestamp": created_iso,
            "cwd": cwd,
        });

        let id_map = build_tool_id_map(&session_id, &transcript.body);
        let question_tools = collect_question_tools(&transcript.body);
        let mut entries = Vec::with_capacity(transcript.body.len());
        let mut parent_id: Option<String> = None;

        for (idx, msg) in transcript.body.iter().enumerate() {
            let content = serialize_v3_blocks(&msg.content, &id_map, &question_tools);
            if content.is_empty() {
                continue;
            }

            let entry_id = det_uuid(&session_id, "cmd-v3-entry", idx)
                .simple()
                .to_string()[..8]
                .to_string();
            let ts_str = msg.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true);
            let role_str = match msg.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };

            let mut line_obj = Map::new();
            line_obj.insert("type".into(), Value::String("message".into()));
            line_obj.insert("id".into(), Value::String(entry_id.clone()));
            line_obj.insert(
                "parentId".into(),
                parent_id
                    .as_ref()
                    .map_or(Value::Null, |p| Value::String(p.clone())),
            );
            line_obj.insert("timestamp".into(), Value::String(ts_str));
            line_obj.insert(
                "message".into(),
                json!({
                    "role": role_str,
                    "content": content,
                }),
            );
            if same_harness
                && msg.role == Role::Assistant
                && let Some(m) = msg.model.as_deref().or(meta.model.as_deref())
            {
                line_obj.insert("model".into(), Value::String(m.to_string()));
            }

            if let Some(entry) = CommandCodeEntry::from_value(Value::Object(line_obj)) {
                entries.push(entry);
                parent_id = Some(entry_id);
            }
        }

        let sidecar_meta = Some(CommandCodeSidecarMeta {
            id: Some(meta.id.clone()),
            title: meta.title.clone(),
            model: meta.model.clone(),
            cwd: meta.cwd.clone(),
            git_branch: meta.git_branch.clone(),
            created_at: Some(created_iso),
        });

        Ok(Transcript::new(
            meta,
            CommandCodeSession {
                header: Some(header),
                sidecar_meta,
                entries,
            },
        ))
    }
}

fn build_tool_id_map(session_id: &str, messages: &[Message]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (idx, block) in messages.iter().flat_map(|m| &m.content).enumerate() {
        if let Block::ToolUse { id, .. } = block
            && !map.contains_key(id)
        {
            let cleaned: String = id
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let safe = if cleaned.is_empty() {
                format!(
                    "call_{}",
                    &det_uuid(session_id, "cmd-tool", idx).simple().to_string()[..12]
                )
            } else {
                cleaned
            };
            map.insert(id.clone(), safe);
        }
    }
    map
}

fn serialize_v3_blocks(
    blocks: &[Block],
    id_map: &HashMap<String, String>,
    question_tools: &HashMap<&str, &[QuestionItem]>,
) -> Vec<Value> {
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            Block::Text { text } => {
                out.push(json!({ "type": "text", "text": text }));
            }
            Block::Thinking { text } => {
                out.push(json!({ "type": "thinking", "thinking": text, "signature": "" }));
            }
            Block::ToolUse { id, tool } => {
                let mapped_id = id_map.get(id).cloned().unwrap_or_else(|| id.clone());
                let (name, input) = tool.to_claude_shape();
                out.push(json!({
                    "type": "tool_use",
                    "id": mapped_id,
                    "name": name,
                    "input": input,
                }));
            }
            Block::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let mapped_id = id_map
                    .get(tool_use_id)
                    .cloned()
                    .unwrap_or_else(|| tool_use_id.clone());
                let text = if !*is_error
                    && let Some(questions) = question_tools.get(tool_use_id.as_str())
                    && let Some(answers) = parse_question_answers(questions, content)
                {
                    format_claude_question_text(questions, &answers)
                } else {
                    content.as_text()
                };
                let mut obj = Map::new();
                obj.insert("type".into(), Value::String("tool_result".into()));
                obj.insert("tool_use_id".into(), Value::String(mapped_id));
                obj.insert("content".into(), json!([{ "type": "text", "text": text }]));
                if *is_error {
                    obj.insert("is_error".into(), Value::Bool(true));
                }
                out.push(Value::Object(obj));
            }
            Block::Image { media_type, data } => {
                out.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": media_type,
                        "data": data,
                    }
                }));
            }
        }
    }
    out
}

fn parse_v2_entry(raw: &Value, ts: DateTime<Utc>) -> Option<Message> {
    let role_str = raw.get("role")?.as_str()?;
    let content = raw.get("content")?;
    match role_str {
        "assistant" => {
            let blocks = parse_content(Some(content));
            (!blocks.is_empty()).then_some(Message {
                role: Role::Assistant,
                content: blocks,
                timestamp: ts,
                model: None,
                stop_reason: None,
            })
        }
        "user" | "tool" => {
            let blocks = parse_content(Some(content));
            (!blocks.is_empty()).then_some(Message {
                role: Role::User,
                content: blocks,
                timestamp: ts,
                model: None,
                stop_reason: None,
            })
        }
        _ => None,
    }
}

#[allow(clippy::too_many_lines)]
fn extract_meta(session: &CommandCodeSession) -> Meta {
    let mut id = String::new();
    let mut timestamp = None;
    let mut cwd = None;
    let mut git_branch = None;
    let mut title = None;
    let mut model = None;
    let mut cli_version = None;

    if let Some(hdr) = &session.header {
        if let Some(s) = hdr
            .get("id")
            .or_else(|| hdr.get("sessionId"))
            .and_then(Value::as_str)
        {
            id = s.to_string();
        }
        timestamp = hdr.get("timestamp").and_then(parse_timestamp);
        cwd = hdr
            .get("cwd")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        git_branch = hdr
            .get("gitBranch")
            .or_else(|| hdr.get("git_branch"))
            .and_then(Value::as_str)
            .filter(|b| *b != "-")
            .map(ToOwned::to_owned);
        title = hdr
            .get("title")
            .or_else(|| hdr.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_string());
        model = hdr
            .get("model")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        cli_version = hdr
            .get("cliVersion")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
    }

    for entry in &session.entries {
        if timestamp.is_none() && entry.timestamp.is_some() {
            timestamp = entry.timestamp;
        }
        if id.is_empty()
            && let Some(sid) = entry.raw.get("sessionId").and_then(Value::as_str)
        {
            id = sid.to_string();
        }
        if cwd.is_none()
            && let Some(c) = entry.raw.get("cwd").and_then(Value::as_str)
        {
            cwd = Some(c.to_string());
        }
        if git_branch.is_none()
            && let Some(b) = entry.raw.get("gitBranch").and_then(Value::as_str)
            && b != "-"
            && !b.is_empty()
        {
            git_branch = Some(b.to_string());
        }
        match entry.entry_type.as_str() {
            "session_info" | "title" => {
                if let Some(t) = entry
                    .raw
                    .get("title")
                    .or_else(|| entry.raw.get("name"))
                    .and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    title = Some(t.trim().to_string());
                }
            }
            "model_change" => {
                if let Some(m) = entry
                    .raw
                    .get("modelId")
                    .or_else(|| entry.raw.get("model"))
                    .and_then(Value::as_str)
                {
                    model = Some(m.to_string());
                }
            }
            _ => {
                if let Some(m) = entry
                    .raw
                    .get("model")
                    .or_else(|| entry.raw.get("message").and_then(|msg| msg.get("model")))
                    .and_then(Value::as_str)
                {
                    model = Some(m.to_string());
                }
            }
        }
    }

    if let Some(sidecar) = &session.sidecar_meta {
        if id.is_empty()
            && let Some(sid) = &sidecar.id
        {
            id.clone_from(sid);
        }
        if let Some(t) = sidecar.title.as_deref().filter(|s| !s.trim().is_empty()) {
            title = Some(t.trim().to_string());
        }
        if let Some(m) = sidecar.model.as_deref().filter(|s| !s.is_empty()) {
            model = Some(m.to_string());
        }
        if cwd.is_none() && sidecar.cwd.is_some() {
            cwd.clone_from(&sidecar.cwd);
        }
        if git_branch.is_none() && sidecar.git_branch.is_some() {
            git_branch.clone_from(&sidecar.git_branch);
        }
    }

    Meta {
        id,
        source_harness: Some(HarnessId::CommandCode),
        timestamp: timestamp.unwrap_or(DateTime::UNIX_EPOCH),
        cwd,
        git_branch,
        title,
        model,
        cli_version,
    }
}

#[allow(clippy::too_many_lines)]
fn parse_content(content: Option<&Value>) -> Vec<Block> {
    let Some(val) = content else {
        return Vec::new();
    };
    if let Some(text) = val.as_str() {
        if text.trim().is_empty() {
            return Vec::new();
        }
        return vec![Block::Text {
            text: text.to_string(),
        }];
    }
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };

    let mut blocks = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(kind) = item.get("type").and_then(Value::as_str) else {
            continue;
        };
        match kind {
            "text" => {
                if let Some(text) = item.get("text").and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    blocks.push(Block::Text {
                        text: text.to_string(),
                    });
                }
            }
            "thinking" | "reasoning" => {
                if let Some(text) = item
                    .get("thinking")
                    .or_else(|| item.get("text"))
                    .and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    blocks.push(Block::Thinking {
                        text: text.to_string(),
                    });
                }
            }
            "tool_use" | "toolCall" | "tool_call" | "tool-call" => {
                let id = item
                    .get("id")
                    .or_else(|| item.get("toolCallId"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let name = item
                    .get("name")
                    .or_else(|| item.get("toolName"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let raw_input = item
                    .get("input")
                    .or_else(|| item.get("arguments"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let input = if let Some(s) = raw_input.as_str() {
                    serde_json::from_str::<Value>(s).unwrap_or(raw_input)
                } else {
                    raw_input
                };
                blocks.push(Block::ToolUse {
                    id,
                    tool: normalize_tool(name, input),
                });
            }
            "tool_result" | "toolResult" | "tool-result" => {
                let tool_use_id = item
                    .get("tool_use_id")
                    .or_else(|| item.get("toolCallId"))
                    .or_else(|| item.get("tool_call_id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let is_error = item
                    .get("is_error")
                    .or_else(|| item.get("isError"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let output = parse_tool_output(item.get("content").or_else(|| item.get("output")));
                blocks.push(Block::ToolResult {
                    tool_use_id,
                    content: output,
                    is_error,
                });
            }
            "image" => {
                if let Some(img_url) = item.get("image").and_then(Value::as_str)
                    && let Some((media_type, data)) = parse_data_url(img_url)
                {
                    blocks.push(Block::Image { media_type, data });
                } else {
                    let source = item.get("source").unwrap_or(item);
                    if let (Some(media_type), Some(data)) = (
                        source
                            .get("media_type")
                            .or_else(|| source.get("mimeType"))
                            .and_then(Value::as_str),
                        source.get("data").and_then(Value::as_str),
                    ) {
                        blocks.push(Block::Image {
                            media_type: media_type.to_string(),
                            data: data.to_string(),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    blocks
}

fn parse_tool_output(val: Option<&Value>) -> ToolOutput {
    let Some(v) = val else {
        return ToolOutput::Text(String::new());
    };
    if let Some(s) = v.as_str() {
        return ToolOutput::Text(s.to_string());
    }
    if let Some(inner) = v.get("value").and_then(Value::as_str) {
        return ToolOutput::Text(inner.to_string());
    }
    if let Some(arr) = v.as_array() {
        let texts: Vec<&str> = arr
            .iter()
            .filter_map(|e| e.get("text").and_then(Value::as_str))
            .collect();
        if !texts.is_empty() {
            return ToolOutput::Text(texts.join("\n"));
        }
    }
    ToolOutput::Json(v.clone())
}

fn parse_stop_reason(s: &str) -> StopReason {
    match s {
        "stop" | "end_turn" => StopReason::EndTurn,
        "toolUse" | "tool_use" | "tool_calls" => StopReason::ToolUse,
        "length" | "max_tokens" => StopReason::MaxTokens,
        "aborted" | "cancelled" => StopReason::Aborted,
        "error" => StopReason::Error,
        other => StopReason::Other(other.to_string()),
    }
}

/// Local store for Command Code sessions (`~/.commandcode/projects`).
#[derive(Debug, Clone)]
pub struct CommandCodeStore {
    projects_dir: PathBuf,
}

impl CommandCodeStore {
    #[must_use]
    pub fn new(projects_dir: impl Into<PathBuf>) -> Self {
        Self {
            projects_dir: projects_dir.into(),
        }
    }

    /// Resolves `$COMMANDCODE_DIR/projects` or `~/.commandcode/projects`.
    #[must_use]
    pub fn default_root() -> Option<Self> {
        if let Some(dir) = std::env::var_os("COMMANDCODE_DIR").filter(|s| !s.is_empty()) {
            return Some(Self::new(PathBuf::from(dir).join("projects")));
        }
        home_dir().map(|h| Self::new(h.join(".commandcode").join("projects")))
    }

    fn sidecar_meta_path(jsonl_path: &Path) -> Option<PathBuf> {
        let stem = jsonl_path.file_stem()?.to_str()?;
        Some(jsonl_path.with_file_name(format!("{stem}.meta.json")))
    }

    fn read_sidecar_meta(jsonl_path: &Path) -> Option<CommandCodeSidecarMeta> {
        let sidecar_path = Self::sidecar_meta_path(jsonl_path)?;
        let text = std::fs::read_to_string(sidecar_path).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn scan_meta(path: &Path) -> Option<Meta> {
        let file = File::open(path).ok()?;
        let reader = BufReader::new(file);
        let mut header = None;
        let mut entries = Vec::new();
        for line in reader.lines().take(32).flatten() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let Some(entry) = CommandCodeEntry::from_value(val) else {
                continue;
            };
            if header.is_none() && entry.is_header() {
                header = Some(entry.raw);
            } else {
                entries.push(entry);
            }
        }
        if header.is_none() && entries.is_empty() {
            return None;
        }
        let session = CommandCodeSession {
            header,
            sidecar_meta: Self::read_sidecar_meta(path),
            entries,
        };
        let mut meta = extract_meta(&session);
        if meta.id.is_empty()
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            meta.id = stem.to_string();
        }
        Some(meta)
    }

    /// Removes the Command Code `.jsonl` file and its optional `.meta.json` sidecar.
    pub fn delete_session(path: &Path) -> Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(Error::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
        if let Some(meta_path) = Self::sidecar_meta_path(path)
            && meta_path.exists()
        {
            let _ = std::fs::remove_file(meta_path);
        }
        Ok(())
    }
}

fn is_command_code_session_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        && !name.ends_with(".checkpoints.jsonl")
        && !name.ends_with(".prompts.jsonl")
}

impl SessionReader for CommandCodeStore {
    type H = CommandCode;
    type Ref = PathBuf;

    fn discover(&self) -> Result<Vec<Discovered<Self::Ref>>> {
        if !self.projects_dir.exists() {
            return Ok(Vec::new());
        }
        let mut files = Vec::new();
        walk_files(&self.projects_dir, &[], &mut files);

        let mut out = Vec::new();
        for path in files {
            if !is_command_code_session_file(&path) {
                continue;
            }
            if let Some(meta) = Self::scan_meta(&path) {
                out.push(Discovered {
                    harness: HarnessId::CommandCode,
                    meta,
                    updated_at: file_mtime(&path),
                    reference: path,
                });
            }
        }
        Ok(out)
    }

    fn load(&self, reference: &Self::Ref) -> Result<Transcript<CommandCode>> {
        let text = std::fs::read_to_string(reference).map_err(|source| Error::Io {
            path: reference.clone(),
            source,
        })?;
        let mut transcript = CommandCode::from_text(&text)?;
        if let Some(sidecar) = Self::read_sidecar_meta(reference) {
            transcript.body.sidecar_meta = Some(sidecar);
            transcript.meta = extract_meta(&transcript.body);
        }
        if transcript.meta.id.is_empty()
            && let Some(stem) = reference.file_stem().and_then(|s| s.to_str())
        {
            transcript.meta.id = stem.to_string();
        }
        Ok(transcript)
    }
}

impl SessionWriter for CommandCodeStore {
    type H = CommandCode;
    type Ref = PathBuf;

    fn save(&self, transcript: &Transcript<CommandCode>) -> Result<Saved<Self::Ref>> {
        let id = if transcript.meta.id.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            transcript.meta.id.clone()
        };

        let slug = encode_project_slug(transcript.meta.cwd.as_deref().unwrap_or_default());
        let jsonl_path = self.projects_dir.join(&slug).join(format!("{id}.jsonl"));
        let text = CommandCode::to_text(transcript)?;
        atomic_write(&jsonl_path, text.as_bytes())?;

        if let Some(sidecar) = &transcript.body.sidecar_meta
            && let Some(meta_path) = Self::sidecar_meta_path(&jsonl_path)
            && let Ok(meta_json) = serde_json::to_vec_pretty(sidecar)
        {
            let _ = atomic_write(&meta_path, &meta_json);
        }

        Ok(Saved {
            id,
            reference: jsonl_path,
        })
    }

    fn save_common(&self, common: &Transcript<Common>) -> Result<Saved<Self::Ref>> {
        let mut fresh = common.clone();
        fresh.meta.id = Uuid::new_v4().to_string();
        let native = CommandCode::from_common(&fresh)?;
        self.save(&native)
    }
}
