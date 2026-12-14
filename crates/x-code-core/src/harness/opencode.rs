//! Native codec and SQLite/CLI store for **`OpenCode`**
//! (`~/.local/share/opencode/opencode.db`).
//!
//! Supports both:
//! - **`OpenCode` v2** (`session_v2`, `session_message`, `session_part` tables;
//!   `opencode session export` / `opencode session import --directory <cwd> <file>`), and
//! - **`OpenCode` v1** (`session`, `message`, `part` tables; `opencode export` / `opencode import`).

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::harness::{HarnessId, det_uuid, home_dir, parse_data_url, parse_timestamp};
use crate::ir::{
    Block, Message, Meta, Role, StopReason, Tool, ToolOutput, effective_question_header,
    format_claude_question_text, normalize_tool, parse_question_answers,
};
use crate::traits::{
    Common, Discovered, FromCommon, Harness, Saved, SessionReader, SessionWriter, TextParser,
    TextSerializer, ToCommon, Transcript,
};

/// Marker type for `OpenCode` sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenCode;

impl Harness for OpenCode {
    const NAME: &'static str = "opencode";
    type Body = OpenCodeExport;
}

/// Native `OpenCode` export shape (compatible with both v1 and v2 export JSON).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenCodeExport {
    pub info: OpenCodeSessionInfo,
    #[serde(default)]
    pub messages: Vec<OpenCodeMessageEntry>,
}

/// Top-level session metadata in `OpenCode`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenCodeSessionInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<OpenCodeLocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<OpenCodeTime>,
    #[serde(
        default,
        alias = "time_created",
        skip_serializing_if = "Option::is_none"
    )]
    pub time_created: Option<i64>,
}

impl OpenCodeSessionInfo {
    fn resolved_directory(&self) -> Option<String> {
        self.directory
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.location
                    .as_ref()
                    .and_then(|l| l.directory.as_deref())
                    .filter(|s| !s.is_empty())
            })
            .map(ToOwned::to_owned)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeLocation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeTime {
    #[serde(default)]
    pub created: Option<i64>,
    #[serde(default)]
    pub updated: Option<i64>,
}

/// One message entry paired with its ordered parts (supports both v1 `{info, parts}`
/// and v2 flat `{id, type, text, content, ...}` JSON shapes).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OpenCodeMessageEntry {
    V1 {
        info: Value,
        #[serde(default)]
        parts: Vec<Value>,
    },
    V2(Value),
}

impl OpenCodeMessageEntry {
    fn id(&self) -> Option<&str> {
        match self {
            Self::V1 { info, .. } => info.get("id").and_then(Value::as_str),
            Self::V2(val) => val.get("id").and_then(Value::as_str),
        }
    }

    fn role_str(&self) -> Option<&str> {
        match self {
            Self::V1 { info, .. } => info
                .get("role")
                .or_else(|| info.get("type"))
                .and_then(Value::as_str),
            Self::V2(val) => val
                .get("type")
                .or_else(|| val.get("role"))
                .and_then(Value::as_str),
        }
    }

    fn created_ts(&self) -> Option<DateTime<Utc>> {
        let root = match self {
            Self::V1 { info, .. } => info,
            Self::V2(val) => val,
        };
        root.get("time")
            .and_then(|t| t.get("created"))
            .and_then(parse_timestamp)
    }

    fn model_id(&self) -> Option<String> {
        let root = match self {
            Self::V1 { info, .. } => info,
            Self::V2(val) => val,
        };
        if let Some(s) = root.get("modelID").and_then(Value::as_str) {
            return Some(s.to_string());
        }
        extract_session_model(root.get("model"))
    }

    fn finish_str(&self) -> Option<&str> {
        let root = match self {
            Self::V1 { info, .. } => info,
            Self::V2(val) => val,
        };
        root.get("finish").and_then(Value::as_str)
    }

    fn parts_or_content(&self) -> Vec<Value> {
        match self {
            Self::V1 { info, parts } => {
                if !parts.is_empty() {
                    return parts.clone();
                }
                v2_inline_parts(info)
            }
            Self::V2(val) => v2_inline_parts(val),
        }
    }
}

fn v2_inline_parts(val: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(text) = val.get("text").and_then(Value::as_str)
        && !text.trim().is_empty()
    {
        out.push(json!({ "type": "text", "text": text }));
    }
    if let Some(files) = val.get("files").and_then(Value::as_array) {
        for f in files {
            if let Some(mime) = f.get("mime").and_then(Value::as_str)
                && let Some(url) = f.get("url").and_then(Value::as_str)
            {
                out.push(json!({ "type": "file", "mime": mime, "url": url }));
            }
        }
    }
    if let Some(arr) = val.get("content").and_then(Value::as_array) {
        out.extend(arr.iter().cloned());
    }
    out
}

impl TextParser for OpenCode {
    fn from_text(text: &str) -> Result<Transcript<Self>> {
        let export: OpenCodeExport = serde_json::from_str(text).map_err(|err| Error::Parse {
            harness: Self::NAME,
            message: err.to_string(),
        })?;
        let meta = extract_meta(&export);
        Ok(Transcript::new(meta, export))
    }
}

impl TextSerializer for OpenCode {
    fn to_text(transcript: &Transcript<Self>) -> Result<String> {
        serde_json::to_string_pretty(&transcript.body).map_err(|err| Error::Serialize {
            harness: Self::NAME,
            message: err.to_string(),
        })
    }
}

impl ToCommon for OpenCode {
    #[allow(clippy::too_many_lines)]
    fn to_common(transcript: &Transcript<Self>) -> Result<Transcript<Common>> {
        let revert_msg_id = extract_revert_message_id(transcript.body.info.revert.as_ref());
        let mut out: Vec<Message> = Vec::new();

        for entry in &transcript.body.messages {
            if let Some(ref cutoff) = revert_msg_id
                && entry.id() == Some(cutoff.as_str())
            {
                break;
            }

            let Some(role_str) = entry.role_str() else {
                continue;
            };
            let msg_ts = entry.created_ts().unwrap_or(transcript.meta.timestamp);
            let parts = entry.parts_or_content();

            match role_str {
                "user" => {
                    let mut blocks = Vec::new();
                    for part in &parts {
                        let kind = part.get("type").and_then(Value::as_str).unwrap_or_default();
                        match kind {
                            "text" => {
                                if part
                                    .get("synthetic")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false)
                                {
                                    continue;
                                }
                                if let Some(text) = part.get("text").and_then(Value::as_str)
                                    && !text.trim().is_empty()
                                {
                                    blocks.push(Block::Text {
                                        text: text.to_string(),
                                    });
                                }
                            }
                            "file" => {
                                if let Some(mime) = part.get("mime").and_then(Value::as_str)
                                    && mime.starts_with("image/")
                                    && let Some(url) = part.get("url").and_then(Value::as_str)
                                    && let Some((media_type, data)) = parse_data_url(url)
                                {
                                    blocks.push(Block::Image { media_type, data });
                                }
                            }
                            _ => {}
                        }
                    }
                    if !blocks.is_empty() {
                        out.push(Message {
                            role: Role::User,
                            content: blocks,
                            timestamp: msg_ts,
                            model: None,
                            stop_reason: None,
                        });
                    }
                }
                "assistant" => {
                    let model = entry.model_id();
                    let finish = entry.finish_str().map(parse_finish);
                    let mut current_blocks: Vec<Block> = Vec::new();

                    for part in &parts {
                        let kind = part.get("type").and_then(Value::as_str).unwrap_or_default();
                        match kind {
                            "text" => {
                                if part
                                    .get("synthetic")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false)
                                {
                                    continue;
                                }
                                if let Some(text) = part.get("text").and_then(Value::as_str)
                                    && !text.trim().is_empty()
                                {
                                    current_blocks.push(Block::Text {
                                        text: text.to_string(),
                                    });
                                }
                            }
                            "reasoning" => {
                                if let Some(text) = part.get("text").and_then(Value::as_str)
                                    && !text.trim().is_empty()
                                {
                                    current_blocks.push(Block::Thinking {
                                        text: text.to_string(),
                                    });
                                }
                            }
                            "tool" => {
                                // v1 uses `tool` + `callID`; v2 uses `name` + `id`.
                                let tool_name = part
                                    .get("tool")
                                    .or_else(|| part.get("name"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown");
                                let call_id = part
                                    .get("callID")
                                    .or_else(|| part.get("id"))
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string();
                                let state = part.get("state");
                                let input = state
                                    .and_then(|s| s.get("input"))
                                    .cloned()
                                    .unwrap_or(Value::Null);
                                let tool = normalize_tool(tool_name, input);

                                current_blocks.push(Block::ToolUse {
                                    id: call_id.clone(),
                                    tool,
                                });

                                out.push(Message {
                                    role: Role::Assistant,
                                    content: std::mem::take(&mut current_blocks),
                                    timestamp: msg_ts,
                                    model: model.clone(),
                                    stop_reason: Some(StopReason::ToolUse),
                                });

                                if let Some(state_obj) = state {
                                    let status = state_obj
                                        .get("status")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    match status {
                                        "completed" => {
                                            // v1 uses `state.output`; v2 uses `state.content` (array of {type:"text",text}).
                                            let mut output = extract_opencode_output(
                                                state_obj
                                                    .get("output")
                                                    .or_else(|| state_obj.get("content")),
                                            );
                                            if output.as_text().trim().is_empty()
                                                && let Some(meta_answers) = state_obj
                                                    .get("metadata")
                                                    .and_then(|m| m.get("answers"))
                                            {
                                                output = ToolOutput::Json(
                                                    json!({ "answers": meta_answers }),
                                                );
                                            }
                                            out.push(Message {
                                                role: Role::User,
                                                content: vec![Block::ToolResult {
                                                    tool_use_id: call_id,
                                                    content: output,
                                                    is_error: false,
                                                }],
                                                timestamp: msg_ts,
                                                model: None,
                                                stop_reason: None,
                                            });
                                        }
                                        "error" => {
                                            let err_out = extract_opencode_output(
                                                state_obj
                                                    .get("error")
                                                    .or_else(|| state_obj.get("content"))
                                                    .or_else(|| state_obj.get("output")),
                                            );
                                            out.push(Message {
                                                role: Role::User,
                                                content: vec![Block::ToolResult {
                                                    tool_use_id: call_id,
                                                    content: err_out,
                                                    is_error: true,
                                                }],
                                                timestamp: msg_ts,
                                                model: None,
                                                stop_reason: None,
                                            });
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            _ => {}
                        }
                    }

                    if !current_blocks.is_empty() {
                        out.push(Message {
                            role: Role::Assistant,
                            content: current_blocks,
                            timestamp: msg_ts,
                            model,
                            stop_reason: finish,
                        });
                    }
                }
                _ => {}
            }
        }

        Ok(Transcript::new(transcript.meta.clone(), out))
    }
}

impl FromCommon for OpenCode {
    #[allow(clippy::too_many_lines)]
    fn from_common(transcript: &Transcript<Common>) -> Result<Transcript<Self>> {
        let session_id = format_opencode_session_id(&transcript.meta.id);
        let mut meta = transcript.meta.clone();
        meta.id.clone_from(&session_id);
        meta.source_harness = Some(HarnessId::OpenCode);
        if meta.title.is_none() {
            meta.title = meta.effective_title(&transcript.body);
        }

        let created_ms = meta.timestamp.timestamp_millis();
        let cwd = meta.cwd.clone().unwrap_or_default();
        let same_harness = transcript.meta.source_harness == Some(HarnessId::OpenCode);
        let detected = detect_opencode_default_model();
        let (provider_id, default_model) = if same_harness {
            let p = detected
                .as_ref()
                .map_or_else(|| "opencode".to_string(), |(prov, _)| prov.clone());
            let m = meta
                .model
                .clone()
                .or_else(|| detected.as_ref().map(|(_, m)| m.clone()))
                .unwrap_or_else(|| "default".to_string());
            (p, m)
        } else {
            meta.model = None;
            meta.cli_version = None;
            detected
                .clone()
                .unwrap_or_else(|| ("opencode".to_string(), "default".to_string()))
        };

        let mut entries: Vec<OpenCodeMessageEntry> = Vec::new();
        let mut last_user_msg_id: Option<String> = None;

        for (msg_idx, msg) in transcript.body.iter().enumerate() {
            let msg_id = format!("msg_{}", det_uuid(&session_id, "oc-msg", msg_idx).simple());
            let msg_ms = msg.timestamp.timestamp_millis();

            match msg.role {
                Role::User => {
                    let mut parts = Vec::new();
                    for (part_idx, block) in msg.content.iter().enumerate() {
                        let prt_id = format!(
                            "prt_{}",
                            det_uuid(&session_id, &format!("oc-uprt-{msg_idx}"), part_idx).simple()
                        );
                        match block {
                            Block::Text { text } => {
                                parts.push(json!({
                                    "id": prt_id,
                                    "sessionID": session_id,
                                    "messageID": msg_id,
                                    "type": "text",
                                    "text": text,
                                    "time": { "start": msg_ms, "end": msg_ms },
                                }));
                            }
                            Block::Image { media_type, data } => {
                                parts.push(json!({
                                    "id": prt_id,
                                    "sessionID": session_id,
                                    "messageID": msg_id,
                                    "type": "file",
                                    "mime": media_type,
                                    "url": format!("data:{media_type};base64,{data}"),
                                }));
                            }
                            Block::ToolResult { .. }
                            | Block::Thinking { .. }
                            | Block::ToolUse { .. } => {}
                        }
                    }

                    if !parts.is_empty() {
                        last_user_msg_id = Some(msg_id.clone());
                        let info = json!({
                            "id": msg_id,
                            "sessionID": session_id,
                            "role": "user",
                            "agent": "build",
                            "time": { "created": msg_ms, "completed": msg_ms },
                            "model": { "providerID": provider_id, "modelID": default_model },
                        });
                        entries.push(OpenCodeMessageEntry::V1 { info, parts });
                    }
                }
                Role::Assistant => {
                    let parent_id = last_user_msg_id.clone().unwrap_or_else(|| msg_id.clone());
                    let model_id = if same_harness {
                        msg.model.clone().unwrap_or_else(|| default_model.clone())
                    } else {
                        default_model.clone()
                    };

                    let mut parts = vec![json!({
                        "id": format!("prt_{}", det_uuid(&session_id, "oc-step", msg_idx).simple()),
                        "sessionID": session_id,
                        "messageID": msg_id,
                        "type": "step-start",
                    })];

                    for (part_idx, block) in msg.content.iter().enumerate() {
                        let prt_id = format!(
                            "prt_{}",
                            det_uuid(&session_id, &format!("oc-aprt-{msg_idx}"), part_idx).simple()
                        );
                        match block {
                            Block::Text { text } => {
                                parts.push(json!({
                                    "id": prt_id,
                                    "sessionID": session_id,
                                    "messageID": msg_id,
                                    "type": "text",
                                    "text": text,
                                    "time": { "start": msg_ms, "end": msg_ms },
                                }));
                            }
                            Block::Thinking { text } => {
                                parts.push(json!({
                                    "id": prt_id,
                                    "sessionID": session_id,
                                    "messageID": msg_id,
                                    "type": "reasoning",
                                    "text": text,
                                    "time": { "start": msg_ms, "end": msg_ms },
                                }));
                            }
                            Block::Image { media_type, data } => {
                                parts.push(json!({
                                    "id": prt_id,
                                    "sessionID": session_id,
                                    "messageID": msg_id,
                                    "type": "file",
                                    "mime": media_type,
                                    "url": format!("data:{media_type};base64,{data}"),
                                    "time": { "start": msg_ms, "end": msg_ms },
                                }));
                            }
                            Block::ToolUse { id, tool } => {
                                let (oc_tool, oc_input) = to_opencode_tool(tool);
                                let mut state = Map::new();
                                state.insert("input".into(), oc_input);
                                state.insert("title".into(), Value::String(oc_tool.clone()));
                                state.insert("metadata".into(), json!({}));
                                state.insert(
                                    "time".into(),
                                    json!({ "start": msg_ms, "end": msg_ms }),
                                );

                                if let Some((result_out, is_error)) =
                                    find_following_tool_result(&transcript.body, msg_idx, id)
                                {
                                    if is_error {
                                        state
                                            .insert("status".into(), Value::String("error".into()));
                                        state.insert(
                                            "error".into(),
                                            Value::String(result_out.as_text()),
                                        );
                                    } else if let Tool::Question { questions } = tool
                                        && let Some(answers) =
                                            parse_question_answers(questions, result_out)
                                    {
                                        state.insert(
                                            "status".into(),
                                            Value::String("completed".into()),
                                        );
                                        state.insert(
                                            "output".into(),
                                            Value::String(format_claude_question_text(
                                                questions, &answers,
                                            )),
                                        );
                                        state.insert(
                                            "metadata".into(),
                                            json!({ "answers": answers }),
                                        );
                                    } else {
                                        state.insert(
                                            "status".into(),
                                            Value::String("completed".into()),
                                        );
                                        state.insert(
                                            "output".into(),
                                            Value::String(result_out.as_text()),
                                        );
                                    }
                                } else {
                                    state
                                        .insert("status".into(), Value::String("completed".into()));
                                    state.insert("output".into(), Value::String(String::new()));
                                }

                                parts.push(json!({
                                    "id": prt_id,
                                    "sessionID": session_id,
                                    "messageID": msg_id,
                                    "type": "tool",
                                    "tool": oc_tool,
                                    "callID": id,
                                    "state": Value::Object(state),
                                }));
                            }
                            Block::ToolResult { .. } => {}
                        }
                    }

                    let finish = finish_str(msg.stop_reason.as_ref());
                    let info = json!({
                        "id": msg_id,
                        "sessionID": session_id,
                        "role": "assistant",
                        "modelID": model_id,
                        "providerID": provider_id,
                        "mode": "build",
                        "agent": "build",
                        "parentID": parent_id,
                        "path": { "cwd": cwd, "root": cwd },
                        "finish": finish,
                        "cost": 0.0,
                        "tokens": {
                            "input": 0,
                            "output": 0,
                            "reasoning": 0,
                            "cache": { "read": 0, "write": 0 },
                        },
                        "time": { "created": msg_ms, "completed": msg_ms },
                    });
                    entries.push(OpenCodeMessageEntry::V1 { info, parts });
                }
            }
        }

        let slug_suffix = &det_uuid(&session_id, "oc-slug", 0).simple().to_string()[..8];
        let export = OpenCodeExport {
            info: OpenCodeSessionInfo {
                id: session_id,
                slug: Some(format!("superresume-{slug_suffix}")),
                directory: Some(cwd.clone()),
                location: Some(OpenCodeLocation {
                    directory: Some(cwd),
                }),
                title: Some(meta.title.clone().unwrap_or_default()),
                version: Some(meta.cli_version.clone().unwrap_or_else(|| "0.1.0".into())),
                model: if same_harness || detected.is_some() {
                    Some(json!({
                        "id": default_model,
                        "modelID": default_model,
                        "providerID": provider_id,
                    }))
                } else {
                    None
                },
                revert: None,
                time: Some(OpenCodeTime {
                    created: Some(created_ms),
                    updated: Some(created_ms),
                }),
                time_created: None,
            },
            messages: entries,
        };

        Ok(Transcript::new(meta, export))
    }
}

/// Builds an `OpenCode` v2 export payload (`opencode session import` format)
/// from a normalized [`Transcript<OpenCode>`].
#[allow(clippy::too_many_lines)]
fn build_v2_import_payload(transcript: &Transcript<OpenCode>) -> Value {
    let info = &transcript.body.info;
    let session_id = &info.id;
    let cwd = info.resolved_directory().unwrap_or_default();
    let created_ms = info
        .time
        .as_ref()
        .and_then(|t| t.created)
        .unwrap_or_else(|| Utc::now().timestamp_millis());
    let (provider_id, model_id) = extract_provider_and_model(info.model.as_ref())
        .or_else(detect_opencode_default_model)
        .unwrap_or_else(|| ("opencode".to_string(), "default".to_string()));

    let mut v2_messages = Vec::new();
    for (idx, entry) in transcript.body.messages.iter().enumerate() {
        let msg_id = entry.id().map_or_else(
            || format!("msg_{}", det_uuid(session_id, "oc-v2-msg", idx).simple()),
            ToOwned::to_owned,
        );
        let msg_ms = entry
            .created_ts()
            .map_or(created_ms, |dt| dt.timestamp_millis());
        let parts = entry.parts_or_content();

        match entry.role_str() {
            Some("user") => {
                let mut text_chunks = Vec::new();
                let mut files = Vec::new();
                for p in &parts {
                    match p.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                text_chunks.push(t);
                            }
                        }
                        Some("file") => files.push(p.clone()),
                        _ => {}
                    }
                }
                v2_messages.push(json!({
                    "id": msg_id,
                    "type": "user",
                    "time": { "created": msg_ms },
                    "text": text_chunks.join("\n"),
                    "files": files,
                    "agents": [],
                }));
            }
            Some("assistant") => {
                let mut content = Vec::new();
                for p in &parts {
                    match p.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                content.push(json!({ "type": "text", "text": t }));
                            }
                        }
                        Some("reasoning") => {
                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                content.push(json!({
                                    "type": "reasoning",
                                    "text": t,
                                    "time": { "created": msg_ms, "completed": msg_ms },
                                }));
                            }
                        }
                        Some("tool") => {
                            let name = p
                                .get("tool")
                                .or_else(|| p.get("name"))
                                .and_then(Value::as_str)
                                .unwrap_or("tool");
                            let v2_name = if name == "bash" { "shell" } else { name };
                            let call_id = p
                                .get("callID")
                                .or_else(|| p.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or("call_0");
                            let st = p.get("state");
                            let status = st
                                .and_then(|s| s.get("status"))
                                .and_then(Value::as_str)
                                .unwrap_or("completed");
                            let input = st
                                .and_then(|s| s.get("input"))
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            let out_text = extract_opencode_output(st.and_then(|s| {
                                s.get("output")
                                    .or_else(|| s.get("error"))
                                    .or_else(|| s.get("content"))
                            }))
                            .as_text();

                            let state_val = if status == "error" {
                                json!({
                                    "status": "error",
                                    "input": input,
                                    "error": { "type": "error", "message": out_text },
                                })
                            } else {
                                json!({
                                    "status": "completed",
                                    "input": input,
                                    "content": [{ "type": "text", "text": out_text }],
                                    "metadata": st.and_then(|s| s.get("metadata")).cloned().unwrap_or_else(|| json!({})),
                                })
                            };

                            content.push(json!({
                                "type": "tool",
                                "id": call_id,
                                "name": v2_name,
                                "executed": false,
                                "state": state_val,
                                "time": { "created": msg_ms, "ran": msg_ms, "completed": msg_ms },
                            }));
                        }
                        _ => {}
                    }
                }
                if !content.is_empty() {
                    v2_messages.push(json!({
                        "id": msg_id,
                        "type": "assistant",
                        "time": { "created": msg_ms, "completed": msg_ms },
                        "agent": "build",
                        "model": { "id": entry.model_id().unwrap_or_else(|| model_id.clone()), "providerID": provider_id },
                        "content": content,
                        "finish": entry.finish_str().unwrap_or("stop"),
                        "cost": 0,
                        "tokens": {
                            "input": 0,
                            "output": 0,
                            "reasoning": 0,
                            "cache": { "read": 0, "write": 0 },
                        },
                    }));
                }
            }
            _ => {}
        }
    }

    let mut info_obj = serde_json::Map::new();
    info_obj.insert("id".into(), json!(session_id));
    info_obj.insert("projectID".into(), json!("global"));
    info_obj.insert("agent".into(), json!("build"));
    if info.model.is_some() {
        info_obj.insert(
            "model".into(),
            json!({ "id": model_id, "providerID": provider_id }),
        );
    }
    info_obj.insert("cost".into(), json!(0));
    info_obj.insert(
        "tokens".into(),
        json!({
            "input": 0,
            "output": 0,
            "reasoning": 0,
            "cache": { "read": 0, "write": 0 },
        }),
    );
    info_obj.insert(
        "time".into(),
        json!({ "created": created_ms, "updated": created_ms }),
    );
    info_obj.insert(
        "title".into(),
        json!(info.title.clone().unwrap_or_default()),
    );
    info_obj.insert("location".into(), json!({ "directory": cwd }));

    json!({
        "info": Value::Object(info_obj),
        "messages": v2_messages,
    })
}

fn extract_provider_and_model(val: Option<&Value>) -> Option<(String, String)> {
    let obj = val?.as_object()?;
    let model = obj
        .get("id")
        .or_else(|| obj.get("modelID"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let provider = obj
        .get("providerID")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("opencode")
        .to_string();
    Some((provider, model))
}

fn detect_opencode_default_model() -> Option<(String, String)> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let state_root = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".local/state")));
    if let Some(root) = state_root {
        let model_json = root.join("opencode/model.json");
        if let Ok(raw) = std::fs::read_to_string(model_json)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(first) = val
                .get("recent")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
            && let (Some(prov), Some(mid)) = (
                first
                    .get("providerID")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
                first
                    .get("modelID")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
            )
        {
            return Some((prov.to_string(), mid.to_string()));
        }
    }

    let config_root = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    if let Some(root) = config_root {
        let cfg_json = root.join("opencode/opencode.json");
        if let Ok(raw) = std::fs::read_to_string(cfg_json)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(model_str) = val.get("model").and_then(Value::as_str)
            && let Some((prov, mid)) = model_str.split_once('/')
            && !prov.is_empty()
            && !mid.is_empty()
        {
            return Some((prov.to_string(), mid.to_string()));
        }
    }

    None
}

fn format_opencode_session_id(raw: &str) -> String {
    if raw.starts_with("ses_") && raw.len() > 8 {
        raw.to_string()
    } else {
        format!("ses_{}", Uuid::new_v4().simple())
    }
}

fn find_following_tool_result<'a>(
    messages: &'a [Message],
    assistant_idx: usize,
    call_id: &str,
) -> Option<(&'a ToolOutput, bool)> {
    for msg in messages.iter().skip(assistant_idx + 1) {
        if msg.role != Role::User {
            continue;
        }
        let mut has_user_prompt = false;
        for block in &msg.content {
            match block {
                Block::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } if tool_use_id == call_id => {
                    return Some((content, *is_error));
                }
                Block::ToolResult { .. } => {}
                _ => has_user_prompt = true,
            }
        }
        if has_user_prompt {
            return None;
        }
    }
    None
}

fn to_opencode_tool(tool: &Tool) -> (String, Value) {
    match tool {
        Tool::Bash { command, workdir } => {
            let mut obj = Map::new();
            obj.insert("command".into(), Value::String(command.clone()));
            if let Some(w) = workdir {
                obj.insert("workdir".into(), Value::String(w.clone()));
            }
            ("bash".into(), Value::Object(obj))
        }
        Tool::Write { file_path, content } => (
            "write".into(),
            json!({
                "filePath": file_path,
                "content": content,
            }),
        ),
        Tool::Edit {
            file_path,
            old_string,
            new_string,
            replace_all,
        } => {
            let mut obj = Map::new();
            obj.insert("filePath".into(), Value::String(file_path.clone()));
            obj.insert("oldString".into(), Value::String(old_string.clone()));
            obj.insert("newString".into(), Value::String(new_string.clone()));
            if *replace_all {
                obj.insert("replaceAll".into(), Value::Bool(true));
            }
            ("edit".into(), Value::Object(obj))
        }
        Tool::MultiEdit { file_path, edits } => (
            "multiedit".into(),
            json!({
                "filePath": file_path,
                "edits": edits,
            }),
        ),
        Tool::Patch { patch, files } => (
            "patch".into(),
            json!({
                "patch": patch,
                "files": files,
            }),
        ),
        Tool::Read {
            file_path,
            offset,
            limit,
        } => {
            let mut obj = Map::new();
            obj.insert("filePath".into(), Value::String(file_path.clone()));
            if let Some(o) = offset {
                obj.insert("offset".into(), json!(o));
            }
            if let Some(l) = limit {
                obj.insert("limit".into(), json!(l));
            }
            ("read".into(), Value::Object(obj))
        }
        Tool::WebSearch { query } => ("websearch".into(), json!({ "query": query })),
        Tool::WebFetch { url, prompt } => {
            let mut obj = Map::new();
            obj.insert("url".into(), Value::String(url.clone()));
            if let Some(p) = prompt {
                obj.insert("prompt".into(), Value::String(p.clone()));
            }
            ("webfetch".into(), Value::Object(obj))
        }
        Tool::Todo { items } => ("todowrite".into(), json!({ "todos": items })),
        Tool::Question { questions } => (
            "question".into(),
            json!({ "questions": encode_opencode_questions(questions) }),
        ),
        Tool::Other { name, input } => {
            let obj_in = if input.is_object() {
                input.clone()
            } else {
                json!({ "input": input })
            };
            (name.to_ascii_lowercase(), obj_in)
        }
    }
}

fn encode_opencode_questions(questions: &[crate::ir::QuestionItem]) -> Vec<Value> {
    questions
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
            let mut obj = Map::new();
            obj.insert("question".into(), Value::String(q.question.clone()));
            obj.insert(
                "header".into(),
                Value::String(effective_question_header(q, idx)),
            );
            obj.insert("options".into(), Value::Array(opts));
            if q.multi_select {
                obj.insert("multiple".into(), Value::Bool(true));
            }
            Value::Object(obj)
        })
        .collect()
}

fn finish_str(sr: Option<&StopReason>) -> &'static str {
    match sr {
        Some(StopReason::MaxTokens) => "length",
        Some(StopReason::ToolUse) => "tool-calls",
        Some(StopReason::Error) => "error",
        _ => "stop",
    }
}

fn extract_meta(export: &OpenCodeExport) -> Meta {
    let info = &export.info;
    let created_ms = info
        .time
        .as_ref()
        .and_then(|t| t.created)
        .or(info.time_created);
    let timestamp = created_ms
        .and_then(epoch_to_utc)
        .unwrap_or(DateTime::UNIX_EPOCH);

    let title = info
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty() && !t.starts_with("New session - "))
        .map(ToOwned::to_owned);

    let model = extract_session_model(info.model.as_ref()).or_else(|| {
        export
            .messages
            .iter()
            .filter(|m| m.role_str() == Some("assistant"))
            .find_map(OpenCodeMessageEntry::model_id)
    });

    Meta {
        id: info.id.clone(),
        source_harness: Some(HarnessId::OpenCode),
        timestamp,
        cwd: info.resolved_directory(),
        git_branch: None,
        title,
        model,
        cli_version: info.version.clone(),
    }
}

fn extract_session_model(model: Option<&Value>) -> Option<String> {
    let val = model?;
    if let Some(s) = val.as_str()
        && !s.is_empty()
    {
        return Some(s.to_string());
    }
    val.get("modelID")
        .or_else(|| val.get("model_id"))
        .or_else(|| val.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn extract_revert_message_id(revert: Option<&Value>) -> Option<String> {
    let val = revert?;
    if let Some(s) = val.as_str()
        && !s.is_empty()
    {
        return Some(s.to_string());
    }
    val.get("messageID")
        .or_else(|| val.get("message_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn extract_opencode_output(val: Option<&Value>) -> ToolOutput {
    let Some(v) = val else {
        return ToolOutput::Text(String::new());
    };
    if let Some(s) = v.as_str() {
        return ToolOutput::Text(s.to_string());
    }
    if let Some(arr) = v.as_array() {
        let texts: Vec<&str> = arr
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        if !texts.is_empty() {
            return ToolOutput::Text(texts.join("\n"));
        }
    }
    ToolOutput::Json(v.clone())
}

fn parse_finish(s: &str) -> StopReason {
    match s {
        "stop" | "end_turn" => StopReason::EndTurn,
        "tool-calls" | "tool_calls" | "tool_use" => StopReason::ToolUse,
        "length" | "max_tokens" => StopReason::MaxTokens,
        "error" => StopReason::Error,
        "cancelled" | "aborted" => StopReason::Aborted,
        other => StopReason::Other(other.to_string()),
    }
}

fn epoch_to_utc(n: i64) -> Option<DateTime<Utc>> {
    if n.abs() >= 1_000_000_000_000 {
        Utc.timestamp_millis_opt(n).single()
    } else {
        Utc.timestamp_opt(n, 0).single()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DbLayout {
    V2,
    V1,
    Empty,
}

/// Local store for `OpenCode`'s SQLite database (`opencode.db`).
#[derive(Debug, Clone)]
pub struct OpenCodeStore {
    db_path: PathBuf,
    prefer_cli_import: bool,
}

impl OpenCodeStore {
    /// Creates a store targeting `db_path` directly (hermetic SQLite read/write).
    #[must_use]
    pub fn new(db_path: impl Into<PathBuf>) -> Self {
        Self {
            db_path: db_path.into(),
            prefer_cli_import: false,
        }
    }

    /// Resolves `$OPENCODE_DB`, then `$OPENCODE_DATA/opencode.db`, then
    /// `$XDG_DATA_HOME/opencode/opencode.db`, then `~/.local/share/opencode/opencode.db`.
    #[must_use]
    pub fn default_db() -> Option<Self> {
        if let Some(p) = std::env::var_os("OPENCODE_DB").filter(|s| !s.is_empty()) {
            return Some(Self {
                db_path: PathBuf::from(p),
                prefer_cli_import: true,
            });
        }
        let path =
            if let Some(data_dir) = std::env::var_os("OPENCODE_DATA").filter(|s| !s.is_empty()) {
                PathBuf::from(data_dir).join("opencode.db")
            } else if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|s| !s.is_empty()) {
                PathBuf::from(xdg).join("opencode").join("opencode.db")
            } else {
                home_dir()?
                    .join(".local")
                    .join("share")
                    .join("opencode")
                    .join("opencode.db")
            };
        Some(Self {
            db_path: path,
            prefer_cli_import: true,
        })
    }

    fn open_ro(&self) -> Result<Connection> {
        let conn = Connection::open_with_flags(
            &self.db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|source| Error::Sqlite {
            harness: OpenCode::NAME,
            source,
        })?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|source| Error::Sqlite {
                harness: OpenCode::NAME,
                source,
            })?;
        Ok(conn)
    }

    fn open_rw(&self) -> Result<Connection> {
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| Error::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let conn = Connection::open(&self.db_path).map_err(|source| Error::Sqlite {
            harness: OpenCode::NAME,
            source,
        })?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|source| Error::Sqlite {
                harness: OpenCode::NAME,
                source,
            })?;
        Ok(conn)
    }

    fn detect_layout(conn: &Connection) -> Result<DbLayout> {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .map_err(|source| Error::Sqlite {
                harness: OpenCode::NAME,
                source,
            })?;
        let tables: HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|source| Error::Sqlite {
                harness: OpenCode::NAME,
                source,
            })?
            .map_while(std::result::Result::ok)
            .collect();

        if tables.contains("session_v2") {
            Ok(DbLayout::V2)
        } else if tables.contains("session") {
            Ok(DbLayout::V1)
        } else {
            Ok(DbLayout::Empty)
        }
    }

    /// `WHERE` clause for `discover`: hides archived sessions, sub-agent children,
    /// and sessions that never received a message.
    fn discover_where_clause(
        conn: &Connection,
        cols: &HashSet<String>,
        table: &str,
        message_table: &str,
    ) -> String {
        let mut conditions = Vec::new();
        if cols.contains("time_archived") {
            conditions.push("time_archived IS NULL".to_string());
        }
        if cols.contains("parent_id") {
            conditions.push("(parent_id IS NULL OR parent_id = '')".to_string());
        }
        if Self::table_columns(conn, message_table)
            .is_ok_and(|message_cols| message_cols.contains("session_id"))
        {
            conditions.push(format!(
                "EXISTS (SELECT 1 FROM {message_table} m WHERE m.session_id = {table}.id)"
            ));
        }
        if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        }
    }

    fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
        let sql = format!("PRAGMA table_info({table})");
        let mut stmt = conn.prepare(&sql).map_err(|source| Error::Sqlite {
            harness: OpenCode::NAME,
            source,
        })?;
        let mut cols = HashSet::new();
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|source| Error::Sqlite {
                harness: OpenCode::NAME,
                source,
            })?;
        for col in rows.flatten() {
            cols.insert(col);
        }
        Ok(cols)
    }

    fn session_select_expr(cols: &HashSet<String>, name: &str) -> String {
        if cols.contains(name) {
            name.to_string()
        } else {
            format!("NULL AS {name}")
        }
    }

    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Deletes a session and its messages/parts from the `OpenCode` `SQLite` database.
    pub fn delete_session(&self, session_id: &str) -> Result<()> {
        if !self.db_path.exists() {
            return Ok(());
        }
        let sql_err = |source: rusqlite::Error| Error::Sqlite {
            harness: OpenCode::NAME,
            source,
        };
        let mut conn = self.open_rw()?;
        let layout = Self::detect_layout(&conn)?;
        let tables: HashSet<String> = {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
                .map_err(sql_err)?;
            let mapped = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(sql_err)?;
            mapped.map_while(std::result::Result::ok).collect()
        };

        let tx = conn.transaction().map_err(sql_err)?;
        match layout {
            DbLayout::V2 => {
                if tables.contains("session_part") {
                    tx.execute(
                        "DELETE FROM session_part WHERE session_id = ?1",
                        [session_id],
                    )
                    .map_err(sql_err)?;
                }
                if tables.contains("session_message") {
                    tx.execute(
                        "DELETE FROM session_message WHERE session_id = ?1",
                        [session_id],
                    )
                    .map_err(sql_err)?;
                }
                if tables.contains("session_v2") {
                    tx.execute("DELETE FROM session_v2 WHERE id = ?1", [session_id])
                        .map_err(sql_err)?;
                }
            }
            DbLayout::V1 => {
                if tables.contains("part") {
                    tx.execute("DELETE FROM part WHERE session_id = ?1", [session_id])
                        .map_err(sql_err)?;
                }
                if tables.contains("message") {
                    tx.execute("DELETE FROM message WHERE session_id = ?1", [session_id])
                        .map_err(sql_err)?;
                }
                if tables.contains("session") {
                    tx.execute("DELETE FROM session WHERE id = ?1", [session_id])
                        .map_err(sql_err)?;
                }
            }
            DbLayout::Empty => {}
        }
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    fn write_private_temp(json_text: &str) -> Option<PathBuf> {
        let tmp = std::env::temp_dir().join(format!("superresume-oc-{}.json", Uuid::new_v4()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp).ok()?;
        if file.write_all(json_text.as_bytes()).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
        Some(tmp)
    }

    fn try_cli_import(&self, transcript: &Transcript<OpenCode>) -> Option<Result<Saved<String>>> {
        let is_v2 = self
            .open_ro()
            .ok()
            .and_then(|c| Self::detect_layout(&c).ok())
            .is_none_or(|l| l != DbLayout::V1);

        if is_v2 {
            let v2_json = match serde_json::to_string(&build_v2_import_payload(transcript)) {
                Ok(s) => s,
                Err(err) => {
                    return Some(Err(Error::Serialize {
                        harness: OpenCode::NAME,
                        message: err.to_string(),
                    }));
                }
            };
            let tmp = Self::write_private_temp(&v2_json)?;
            let mut cmd = Command::new("opencode");
            cmd.arg("session").arg("import");
            if let Some(dir) = transcript.body.info.resolved_directory() {
                cmd.arg("--directory").arg(dir);
            }
            cmd.arg(&tmp)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            match cmd.output() {
                Ok(out) => {
                    let _ = std::fs::remove_file(&tmp);
                    if out.status.success() {
                        let stdout = String::from_utf8_lossy(&out.stdout);
                        let id = parse_imported_id(&stdout)
                            .unwrap_or_else(|| transcript.meta.id.clone());
                        return Some(Ok(Saved {
                            id: id.clone(),
                            reference: id,
                        }));
                    }
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    return Some(Err(Error::ExternalCommand {
                        harness: OpenCode::NAME,
                        message: format!("`opencode session import` failed: {}", stderr.trim()),
                    }));
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let _ = std::fs::remove_file(&tmp);
                    return None;
                }
                Err(err) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Some(Err(Error::ExternalCommand {
                        harness: OpenCode::NAME,
                        message: err.to_string(),
                    }));
                }
            }
        }

        // Legacy OpenCode v1 CLI import (`opencode import <file>`).
        let export_json = serde_json::to_string(&transcript.body).ok()?;
        let tmp = Self::write_private_temp(&export_json)?;
        let output = match Command::new("opencode")
            .arg("import")
            .arg(&tmp)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(o) => o,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let _ = std::fs::remove_file(&tmp);
                return None;
            }
            Err(err) => {
                let _ = std::fs::remove_file(&tmp);
                return Some(Err(Error::ExternalCommand {
                    harness: OpenCode::NAME,
                    message: err.to_string(),
                }));
            }
        };
        let _ = std::fs::remove_file(&tmp);
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let id = parse_imported_id(&stdout).unwrap_or_else(|| transcript.meta.id.clone());
            Some(Ok(Saved {
                id: id.clone(),
                reference: id,
            }))
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Some(Err(Error::ExternalCommand {
                harness: OpenCode::NAME,
                message: format!("`opencode import` failed: {}", stderr.trim()),
            }))
        }
    }

    #[allow(clippy::too_many_lines)]
    fn save_sqlite_direct(&self, transcript: &Transcript<OpenCode>) -> Result<Saved<String>> {
        let mut conn = self.open_rw()?;
        if Self::detect_layout(&conn)? == DbLayout::V2 {
            return Self::save_sqlite_direct_v2(&mut conn, transcript);
        }
        conn.execute_batch(
            r"
            CREATE TABLE IF NOT EXISTS session (
                id TEXT PRIMARY KEY,
                slug TEXT,
                directory TEXT,
                title TEXT,
                version TEXT,
                time_created INTEGER,
                time_updated INTEGER,
                time_archived INTEGER,
                model TEXT,
                revert TEXT
            );
            CREATE TABLE IF NOT EXISTS message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER,
                data TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS part (
                id TEXT PRIMARY KEY,
                message_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                time_created INTEGER,
                time_updated INTEGER,
                data TEXT NOT NULL
            );
            ",
        )
        .map_err(|source| Error::Sqlite {
            harness: OpenCode::NAME,
            source,
        })?;

        let session_cols = Self::table_columns(&conn, "session")?;
        let message_cols = Self::table_columns(&conn, "message")?;
        let part_cols = Self::table_columns(&conn, "part")?;

        let info = &transcript.body.info;
        let id = info.id.clone();
        let now_ms = info
            .time
            .as_ref()
            .and_then(|t| t.created)
            .unwrap_or_else(|| Utc::now().timestamp_millis());

        let tx = conn.transaction().map_err(|source| Error::Sqlite {
            harness: OpenCode::NAME,
            source,
        })?;

        let mut col_names = vec!["id"];
        let mut vals: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(id.clone())];

        if session_cols.contains("project_id") {
            col_names.push("project_id");
            vals.push(rusqlite::types::Value::Text("global".into()));
        }
        if session_cols.contains("slug") {
            col_names.push("slug");
            vals.push(rusqlite::types::Value::Text(
                info.slug.clone().unwrap_or_else(|| id.clone()),
            ));
        }
        if session_cols.contains("directory") {
            col_names.push("directory");
            vals.push(rusqlite::types::Value::Text(
                info.resolved_directory().unwrap_or_default(),
            ));
        }
        if session_cols.contains("title") {
            col_names.push("title");
            vals.push(rusqlite::types::Value::Text(
                info.title.clone().unwrap_or_default(),
            ));
        }
        if session_cols.contains("version") {
            col_names.push("version");
            vals.push(rusqlite::types::Value::Text(
                info.version.clone().unwrap_or_else(|| "0.1.0".into()),
            ));
        }
        if session_cols.contains("time_created") {
            col_names.push("time_created");
            vals.push(rusqlite::types::Value::Integer(now_ms));
        }
        if session_cols.contains("time_updated") {
            col_names.push("time_updated");
            vals.push(rusqlite::types::Value::Integer(now_ms));
        }
        if session_cols.contains("model")
            && let Some(m) = &info.model
        {
            col_names.push("model");
            vals.push(rusqlite::types::Value::Text(m.to_string()));
        }

        let placeholders: Vec<String> = (1..=col_names.len()).map(|i| format!("?{i}")).collect();
        let insert_session_sql = format!(
            "INSERT INTO session ({}) VALUES ({})",
            col_names.join(", "),
            placeholders.join(", ")
        );
        tx.execute(&insert_session_sql, rusqlite::params_from_iter(vals))
            .map_err(|source| Error::Sqlite {
                harness: OpenCode::NAME,
                source,
            })?;

        let msg_has_updated = message_cols.contains("time_updated");
        let part_has_created = part_cols.contains("time_created");
        let part_has_updated = part_cols.contains("time_updated");

        for (m_idx, entry) in transcript.body.messages.iter().enumerate() {
            let msg_id = entry.id().map_or_else(
                || format!("msg_{}", det_uuid(&id, "oc-db-msg", m_idx).simple()),
                ToOwned::to_owned,
            );
            let msg_ts = entry
                .created_ts()
                .map_or(now_ms, |dt| dt.timestamp_millis());
            let (msg_info, parts) = match entry {
                OpenCodeMessageEntry::V1 { info, parts } => (info.clone(), parts.clone()),
                OpenCodeMessageEntry::V2(val) => (val.clone(), v2_inline_parts(val)),
            };
            let msg_data = serde_json::to_string(&msg_info).map_err(|err| Error::Serialize {
                harness: OpenCode::NAME,
                message: err.to_string(),
            })?;

            if msg_has_updated {
                tx.execute(
                    "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![msg_id, id, msg_ts, msg_ts, msg_data],
                )
            } else {
                tx.execute(
                    "INSERT INTO message (id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![msg_id, id, msg_ts, msg_data],
                )
            }
            .map_err(|source| Error::Sqlite {
                harness: OpenCode::NAME,
                source,
            })?;

            for (p_idx, part) in parts.iter().enumerate() {
                let prt_id = part.get("id").and_then(Value::as_str).map_or_else(
                    || format!("prt_{}", det_uuid(&msg_id, "oc-db-prt", p_idx).simple()),
                    ToOwned::to_owned,
                );
                let part_data = serde_json::to_string(part).map_err(|err| Error::Serialize {
                    harness: OpenCode::NAME,
                    message: err.to_string(),
                })?;

                match (part_has_created, part_has_updated) {
                    (true, true) => tx.execute(
                        "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        rusqlite::params![prt_id, msg_id, id, msg_ts, msg_ts, part_data],
                    ),
                    (true, false) => tx.execute(
                        "INSERT INTO part (id, message_id, session_id, time_created, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                        rusqlite::params![prt_id, msg_id, id, msg_ts, part_data],
                    ),
                    _ => tx.execute(
                        "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
                        rusqlite::params![prt_id, msg_id, id, part_data],
                    ),
                }
                .map_err(|source| Error::Sqlite {
                    harness: OpenCode::NAME,
                    source,
                })?;
            }
        }

        tx.commit().map_err(|source| Error::Sqlite {
            harness: OpenCode::NAME,
            source,
        })?;

        Ok(Saved {
            id: id.clone(),
            reference: id,
        })
    }

    #[allow(clippy::too_many_lines)]
    fn save_sqlite_direct_v2(
        conn: &mut Connection,
        transcript: &Transcript<OpenCode>,
    ) -> Result<Saved<String>> {
        let info = &transcript.body.info;
        let id = info.id.clone();
        let cwd = info.resolved_directory().unwrap_or_default();
        let now_ms = info
            .time
            .as_ref()
            .and_then(|t| t.created)
            .unwrap_or_else(|| Utc::now().timestamp_millis());

        let project_cols = Self::table_columns(conn, "project")?;
        let session_cols = Self::table_columns(conn, "session_v2")?;
        let message_cols = Self::table_columns(conn, "session_message")?;
        let part_cols = Self::table_columns(conn, "session_part")?;

        let tx = conn.transaction().map_err(|source| Error::Sqlite {
            harness: OpenCode::NAME,
            source,
        })?;

        let project_id = if project_cols.is_empty() {
            "global".to_string()
        } else {
            Self::ensure_v2_project(&tx, &project_cols, &cwd, now_ms)?
        };

        let mut col_names: Vec<&str> = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        push_oc_col(&session_cols, &mut col_names, &mut vals, "id", id.clone());
        push_oc_col(
            &session_cols,
            &mut col_names,
            &mut vals,
            "project_id",
            project_id,
        );
        push_oc_col(
            &session_cols,
            &mut col_names,
            &mut vals,
            "slug",
            info.slug.clone().unwrap_or_else(|| id.clone()),
        );
        push_oc_col(
            &session_cols,
            &mut col_names,
            &mut vals,
            "directory",
            cwd.clone(),
        );
        push_oc_col(&session_cols, &mut col_names, &mut vals, "path", cwd);
        push_oc_col(
            &session_cols,
            &mut col_names,
            &mut vals,
            "title",
            info.title.clone().unwrap_or_default(),
        );
        push_oc_col(
            &session_cols,
            &mut col_names,
            &mut vals,
            "version",
            info.version.clone().unwrap_or_else(|| "0.1.0".into()),
        );
        push_oc_col(
            &session_cols,
            &mut col_names,
            &mut vals,
            "time_created",
            now_ms,
        );
        push_oc_col(
            &session_cols,
            &mut col_names,
            &mut vals,
            "time_updated",
            now_ms,
        );
        if session_cols.contains("model")
            && let Some(m) = &info.model
        {
            col_names.push("model");
            vals.push(rusqlite::types::Value::Text(m.to_string()));
        }

        let placeholders: Vec<String> = (1..=col_names.len()).map(|i| format!("?{i}")).collect();
        let insert_session_sql = format!(
            "INSERT INTO session_v2 ({}) VALUES ({})",
            col_names.join(", "),
            placeholders.join(", ")
        );
        tx.execute(&insert_session_sql, rusqlite::params_from_iter(vals))
            .map_err(|source| Error::Sqlite {
                harness: OpenCode::NAME,
                source,
            })?;

        let v2_payload = build_v2_import_payload(transcript);
        let empty_msgs = Vec::new();
        let v2_messages = v2_payload
            .get("messages")
            .and_then(Value::as_array)
            .unwrap_or(&empty_msgs);

        for (m_idx, raw_msg) in v2_messages.iter().enumerate() {
            let mut msg_obj = raw_msg.clone();
            let msg_id = msg_obj.get("id").and_then(Value::as_str).map_or_else(
                || format!("msg_{}", det_uuid(&id, "oc-v2-db-msg", m_idx).simple()),
                ToOwned::to_owned,
            );
            let msg_type = msg_obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("user")
                .to_string();
            let msg_ts = msg_obj
                .get("time")
                .and_then(|t| t.get("created"))
                .and_then(Value::as_i64)
                .unwrap_or(now_ms);
            let seq = i64::try_from(m_idx + 1).unwrap_or(i64::MAX);

            let parts = if msg_type == "assistant" {
                msg_obj
                    .as_object_mut()
                    .and_then(|obj| obj.insert("content".into(), json!([])))
                    .and_then(|prev| prev.as_array().cloned())
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            let msg_data = serde_json::to_string(&msg_obj).map_err(|err| Error::Serialize {
                harness: OpenCode::NAME,
                message: err.to_string(),
            })?;

            let mut m_cols: Vec<&str> = Vec::new();
            let mut m_vals: Vec<rusqlite::types::Value> = Vec::new();
            push_oc_col(
                &message_cols,
                &mut m_cols,
                &mut m_vals,
                "id",
                msg_id.clone(),
            );
            push_oc_col(
                &message_cols,
                &mut m_cols,
                &mut m_vals,
                "session_id",
                id.clone(),
            );
            push_oc_col(&message_cols, &mut m_cols, &mut m_vals, "type", msg_type);
            push_oc_col(&message_cols, &mut m_cols, &mut m_vals, "seq", seq);
            push_oc_col(
                &message_cols,
                &mut m_cols,
                &mut m_vals,
                "time_created",
                msg_ts,
            );
            push_oc_col(
                &message_cols,
                &mut m_cols,
                &mut m_vals,
                "time_updated",
                msg_ts,
            );
            push_oc_col(&message_cols, &mut m_cols, &mut m_vals, "data", msg_data);
            let m_ph: Vec<String> = (1..=m_cols.len()).map(|i| format!("?{i}")).collect();
            let m_sql = format!(
                "INSERT INTO session_message ({}) VALUES ({})",
                m_cols.join(", "),
                m_ph.join(", ")
            );
            tx.execute(&m_sql, rusqlite::params_from_iter(m_vals))
                .map_err(|source| Error::Sqlite {
                    harness: OpenCode::NAME,
                    source,
                })?;

            for (p_idx, part) in parts.iter().enumerate() {
                let part_type = part
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("text")
                    .to_string();
                let call_id = if part_type == "tool" {
                    part.get("id")
                        .or_else(|| part.get("callID"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                } else {
                    None
                };
                let ordinal = i64::try_from(p_idx).unwrap_or(i64::MAX);
                let part_data = serde_json::to_string(part).map_err(|err| Error::Serialize {
                    harness: OpenCode::NAME,
                    message: err.to_string(),
                })?;

                let mut p_cols: Vec<&str> = Vec::new();
                let mut p_vals: Vec<rusqlite::types::Value> = Vec::new();
                push_oc_col(
                    &part_cols,
                    &mut p_cols,
                    &mut p_vals,
                    "message_id",
                    msg_id.clone(),
                );
                push_oc_col(
                    &part_cols,
                    &mut p_cols,
                    &mut p_vals,
                    "session_id",
                    id.clone(),
                );
                push_oc_col(&part_cols, &mut p_cols, &mut p_vals, "ordinal", ordinal);
                push_oc_col(&part_cols, &mut p_cols, &mut p_vals, "type", part_type);
                if part_cols.contains("call_id") {
                    p_cols.push("call_id");
                    p_vals.push(
                        call_id.map_or(rusqlite::types::Value::Null, rusqlite::types::Value::Text),
                    );
                }
                push_oc_col(&part_cols, &mut p_cols, &mut p_vals, "time_created", msg_ts);
                push_oc_col(&part_cols, &mut p_cols, &mut p_vals, "time_updated", msg_ts);
                push_oc_col(&part_cols, &mut p_cols, &mut p_vals, "data", part_data);
                let p_ph: Vec<String> = (1..=p_cols.len()).map(|i| format!("?{i}")).collect();
                let p_sql = format!(
                    "INSERT INTO session_part ({}) VALUES ({})",
                    p_cols.join(", "),
                    p_ph.join(", ")
                );
                tx.execute(&p_sql, rusqlite::params_from_iter(p_vals))
                    .map_err(|source| Error::Sqlite {
                        harness: OpenCode::NAME,
                        source,
                    })?;
            }
        }

        tx.commit().map_err(|source| Error::Sqlite {
            harness: OpenCode::NAME,
            source,
        })?;

        Ok(Saved {
            id: id.clone(),
            reference: id,
        })
    }

    fn ensure_v2_project(
        tx: &rusqlite::Transaction<'_>,
        project_cols: &HashSet<String>,
        cwd: &str,
        now_ms: i64,
    ) -> Result<String> {
        if !cwd.is_empty()
            && project_cols.contains("worktree")
            && let Ok(existing) = tx.query_row(
                "SELECT id FROM project WHERE worktree = ?1 LIMIT 1",
                [cwd],
                |row| row.get::<_, String>(0),
            )
        {
            return Ok(existing);
        }
        if let Ok(existing) = tx.query_row(
            "SELECT id FROM project WHERE id = 'global' LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        ) {
            return Ok(existing);
        }

        let worktree = if cwd.is_empty() { "/" } else { cwd };
        let mut p_cols: Vec<&str> = Vec::new();
        let mut p_vals: Vec<rusqlite::types::Value> = Vec::new();
        push_oc_col(
            project_cols,
            &mut p_cols,
            &mut p_vals,
            "id",
            "global".to_string(),
        );
        push_oc_col(
            project_cols,
            &mut p_cols,
            &mut p_vals,
            "worktree",
            worktree.to_string(),
        );
        push_oc_col(
            project_cols,
            &mut p_cols,
            &mut p_vals,
            "time_created",
            now_ms,
        );
        push_oc_col(
            project_cols,
            &mut p_cols,
            &mut p_vals,
            "time_updated",
            now_ms,
        );
        push_oc_col(project_cols, &mut p_cols, &mut p_vals, "time_active", 0i64);
        push_oc_col(
            project_cols,
            &mut p_cols,
            &mut p_vals,
            "sandboxes",
            "[]".to_string(),
        );
        let ph: Vec<String> = (1..=p_cols.len()).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "INSERT OR IGNORE INTO project ({}) VALUES ({})",
            p_cols.join(", "),
            ph.join(", ")
        );
        tx.execute(&sql, rusqlite::params_from_iter(p_vals))
            .map_err(|source| Error::Sqlite {
                harness: OpenCode::NAME,
                source,
            })?;
        Ok("global".to_string())
    }
}

fn push_oc_col<V: Into<rusqlite::types::Value>>(
    cols: &HashSet<String>,
    names: &mut Vec<&'static str>,
    vals: &mut Vec<rusqlite::types::Value>,
    col: &'static str,
    val: V,
) {
    if cols.contains(col) {
        names.push(col);
        vals.push(val.into());
    }
}

fn parse_imported_id(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Imported session:") {
            let id = rest.trim();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
        for tok in trimmed.split_whitespace() {
            if tok.starts_with("ses_") && tok.len() > 8 {
                return Some(
                    tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                        .to_string(),
                );
            }
        }
    }
    None
}

impl SessionReader for OpenCodeStore {
    type H = OpenCode;
    type Ref = String;

    fn discover(&self) -> Result<Vec<Discovered<Self::Ref>>> {
        if !self.db_path.exists() {
            return Ok(Vec::new());
        }
        let conn = self.open_ro()?;
        let (table, message_table) = match Self::detect_layout(&conn)? {
            DbLayout::V2 => ("session_v2", "session_message"),
            DbLayout::V1 => ("session", "message"),
            DbLayout::Empty => return Ok(Vec::new()),
        };

        let cols = Self::table_columns(&conn, table)?;
        if !cols.contains("id") {
            return Ok(Vec::new());
        }

        let directory_col = Self::session_select_expr(&cols, "directory");
        let title_col = Self::session_select_expr(&cols, "title");
        let version_col = Self::session_select_expr(&cols, "version");
        let created_col = Self::session_select_expr(&cols, "time_created");
        let updated_col = Self::session_select_expr(&cols, "time_updated");
        let model_col = Self::session_select_expr(&cols, "model");
        let where_clause = Self::discover_where_clause(&conn, &cols, table, message_table);
        let order_clause = if cols.contains("time_created") {
            "ORDER BY time_created DESC"
        } else {
            ""
        };

        let sql = format!(
            "SELECT id, {directory_col}, {title_col}, {version_col}, {created_col}, {updated_col}, {model_col} FROM {table} {where_clause} {order_clause}"
        );
        let mut stmt = conn.prepare(&sql).map_err(|source| Error::Sqlite {
            harness: OpenCode::NAME,
            source,
        })?;

        let rows = stmt
            .query_map([], |row| {
                let id: String = row.get(0)?;
                let directory: Option<String> = row.get(1)?;
                let title: Option<String> = row.get(2)?;
                let version: Option<String> = row.get(3)?;
                let time_created: Option<i64> = row.get(4)?;
                let time_updated: Option<i64> = row.get(5)?;
                let model_raw: Option<String> = row.get(6)?;
                Ok((
                    id,
                    directory,
                    title,
                    version,
                    time_created,
                    time_updated,
                    model_raw,
                ))
            })
            .map_err(|source| Error::Sqlite {
                harness: OpenCode::NAME,
                source,
            })?;

        let mut out = Vec::new();
        for row in rows.flatten() {
            let (id, directory, raw_title, version, time_created, time_updated, model_raw) = row;
            let timestamp = time_created
                .and_then(epoch_to_utc)
                .unwrap_or(DateTime::UNIX_EPOCH);
            let updated_at = time_updated.or(time_created).and_then(epoch_to_utc);
            let title = raw_title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty() && !t.starts_with("New session - "))
                .map(ToOwned::to_owned);
            let model = model_raw
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| extract_session_model(Some(&v)))
                .or(model_raw.filter(|s| !s.is_empty() && !s.starts_with('{')));

            out.push(Discovered {
                harness: HarnessId::OpenCode,
                meta: Meta {
                    id: id.clone(),
                    source_harness: Some(HarnessId::OpenCode),
                    timestamp,
                    cwd: directory,
                    git_branch: None,
                    title,
                    model,
                    cli_version: version,
                },
                updated_at,
                reference: id,
            });
        }
        Ok(out)
    }

    #[allow(clippy::too_many_lines)]
    fn load(&self, reference: &Self::Ref) -> Result<Transcript<OpenCode>> {
        if !self.db_path.exists() {
            return Err(Error::NotFound(reference.clone()));
        }
        let conn = self.open_ro()?;
        let layout = Self::detect_layout(&conn)?;
        let session_table = match layout {
            DbLayout::V2 => "session_v2",
            DbLayout::V1 => "session",
            DbLayout::Empty => return Err(Error::NotFound(reference.clone())),
        };
        let cols = Self::table_columns(&conn, session_table)?;

        let directory_col = Self::session_select_expr(&cols, "directory");
        let title_col = Self::session_select_expr(&cols, "title");
        let version_col = Self::session_select_expr(&cols, "version");
        let created_col = Self::session_select_expr(&cols, "time_created");
        let updated_col = Self::session_select_expr(&cols, "time_updated");
        let model_col = Self::session_select_expr(&cols, "model");
        let revert_col = Self::session_select_expr(&cols, "revert");

        let sql = format!(
            "SELECT id, {directory_col}, {title_col}, {version_col}, {created_col}, {updated_col}, {model_col}, {revert_col} FROM {session_table} WHERE id = ?1"
        );
        let session_info = conn
            .query_row(&sql, [reference], |row| {
                let id: String = row.get(0)?;
                let directory: Option<String> = row.get(1)?;
                let title: Option<String> = row.get(2)?;
                let version: Option<String> = row.get(3)?;
                let created: Option<i64> = row.get(4)?;
                let updated: Option<i64> = row.get(5)?;
                let model_raw: Option<String> = row.get(6)?;
                let revert_raw: Option<String> = row.get(7)?;
                Ok(OpenCodeSessionInfo {
                    id,
                    slug: None,
                    directory: directory.clone(),
                    location: directory.map(|d| OpenCodeLocation { directory: Some(d) }),
                    title,
                    version,
                    model: model_raw.and_then(|s| {
                        serde_json::from_str::<Value>(&s)
                            .ok()
                            .or(Some(Value::String(s)))
                    }),
                    revert: revert_raw.and_then(|s| {
                        serde_json::from_str::<Value>(&s)
                            .ok()
                            .or(Some(Value::String(s)))
                    }),
                    time: Some(OpenCodeTime { created, updated }),
                    time_created: created,
                })
            })
            .map_err(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => Error::NotFound(reference.clone()),
                other => Error::Sqlite {
                    harness: OpenCode::NAME,
                    source: other,
                },
            })?;

        let mut parts_by_msg: HashMap<String, Vec<Value>> = HashMap::new();
        let part_sql = if layout == DbLayout::V2 {
            "SELECT message_id, data FROM session_part WHERE session_id = ?1 ORDER BY ordinal ASC"
        } else {
            "SELECT message_id, data FROM part WHERE session_id = ?1 ORDER BY id ASC"
        };
        {
            let mut stmt = conn.prepare(part_sql).map_err(|source| Error::Sqlite {
                harness: OpenCode::NAME,
                source,
            })?;
            let rows = stmt
                .query_map([reference], |row| {
                    let message_id: String = row.get(0)?;
                    let data: String = row.get(1)?;
                    Ok((message_id, data))
                })
                .map_err(|source| Error::Sqlite {
                    harness: OpenCode::NAME,
                    source,
                })?;
            for row in rows.flatten() {
                let (message_id, data) = row;
                if let Ok(val) = serde_json::from_str::<Value>(&data) {
                    parts_by_msg.entry(message_id).or_default().push(val);
                }
            }
        }

        let mut messages = Vec::new();
        if layout == DbLayout::V2 {
            let mut stmt = conn
                .prepare("SELECT id, type, data FROM session_message WHERE session_id = ?1 ORDER BY seq ASC, time_created ASC")
                .map_err(|source| Error::Sqlite {
                    harness: OpenCode::NAME,
                    source,
                })?;
            let rows = stmt
                .query_map([reference], |row| {
                    let id: String = row.get(0)?;
                    let msg_type: String = row.get(1)?;
                    let data: String = row.get(2)?;
                    Ok((id, msg_type, data))
                })
                .map_err(|source| Error::Sqlite {
                    harness: OpenCode::NAME,
                    source,
                })?;
            for row in rows.flatten() {
                let (msg_id, msg_type, data) = row;
                let Ok(mut info) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                if let Some(obj) = info.as_object_mut() {
                    obj.entry("id")
                        .or_insert_with(|| Value::String(msg_id.clone()));
                    obj.entry("type").or_insert_with(|| Value::String(msg_type));
                }
                let parts = parts_by_msg.remove(&msg_id).unwrap_or_default();
                if parts.is_empty() {
                    messages.push(OpenCodeMessageEntry::V2(info));
                } else {
                    messages.push(OpenCodeMessageEntry::V1 { info, parts });
                }
            }
        } else {
            let mut stmt = conn
                .prepare("SELECT id, data FROM message WHERE session_id = ?1 ORDER BY time_created ASC, id ASC")
                .map_err(|source| Error::Sqlite {
                    harness: OpenCode::NAME,
                    source,
                })?;
            let rows = stmt
                .query_map([reference], |row| {
                    let id: String = row.get(0)?;
                    let data: String = row.get(1)?;
                    Ok((id, data))
                })
                .map_err(|source| Error::Sqlite {
                    harness: OpenCode::NAME,
                    source,
                })?;
            for row in rows.flatten() {
                let (msg_id, data) = row;
                let Ok(mut info) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                if let Some(obj) = info.as_object_mut() {
                    obj.entry("id")
                        .or_insert_with(|| Value::String(msg_id.clone()));
                }
                let parts = parts_by_msg.remove(&msg_id).unwrap_or_default();
                messages.push(OpenCodeMessageEntry::V1 { info, parts });
            }
        }

        let export = OpenCodeExport {
            info: session_info,
            messages,
        };
        let meta = extract_meta(&export);
        Ok(Transcript::new(meta, export))
    }
}

impl SessionWriter for OpenCodeStore {
    type H = OpenCode;
    type Ref = String;

    fn save(&self, transcript: &Transcript<OpenCode>) -> Result<Saved<Self::Ref>> {
        if self.prefer_cli_import
            && let Some(result) = self.try_cli_import(transcript)
        {
            return result;
        }
        self.save_sqlite_direct(transcript)
    }

    fn save_common(&self, common: &Transcript<Common>) -> Result<Saved<Self::Ref>> {
        let mut fresh = common.clone();
        fresh.meta.id = format!("ses_{}", Uuid::new_v4().simple());
        let native = OpenCode::from_common(&fresh)?;
        self.save(&native)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Block, Message, Meta, Role, StopReason, Tool, ToolOutput};
    use crate::traits::FromCommon;

    #[test]
    fn v2_import_payload_includes_project_id_tool_time_and_error_state() {
        let now = Utc::now();
        let common = Transcript::new(
            Meta {
                id: "ses_0123456789abcdef0123456789".into(),
                source_harness: Some(HarnessId::ClaudeCode),
                timestamp: now,
                cwd: Some("/tmp/repo".into()),
                git_branch: None,
                model: Some("claude-sonnet-4-6".into()),
                title: Some("Test".into()),
                cli_version: None,
            },
            vec![
                Message {
                    role: Role::User,
                    content: vec![Block::Text {
                        text: "run ls".into(),
                    }],
                    timestamp: now,
                    model: None,
                    stop_reason: None,
                },
                Message {
                    role: Role::Assistant,
                    content: vec![
                        Block::ToolUse {
                            id: "call_ok".into(),
                            tool: Tool::Bash {
                                command: "ls".into(),
                                workdir: None,
                            },
                        },
                        Block::ToolUse {
                            id: "call_err".into(),
                            tool: Tool::Bash {
                                command: "false".into(),
                                workdir: None,
                            },
                        },
                    ],
                    timestamp: now,
                    model: Some("claude-sonnet-4-6".into()),
                    stop_reason: Some(StopReason::ToolUse),
                },
                Message {
                    role: Role::User,
                    content: vec![
                        Block::ToolResult {
                            tool_use_id: "call_ok".into(),
                            content: ToolOutput::Text("ok".into()),
                            is_error: false,
                        },
                        Block::ToolResult {
                            tool_use_id: "call_err".into(),
                            content: ToolOutput::Text("exit 1".into()),
                            is_error: true,
                        },
                    ],
                    timestamp: now,
                    model: None,
                    stop_reason: None,
                },
            ],
        );
        let Ok(native) = OpenCode::from_common(&common) else {
            return;
        };
        let payload = build_v2_import_payload(&native);

        assert_eq!(payload["info"]["projectID"], "global");
        let assistant = &payload["messages"][1];
        assert_ne!(assistant["model"]["providerID"], "anthropic");
        assert_ne!(assistant["model"]["id"], "claude-sonnet-4-6");
        let ok_tool = &assistant["content"][0];
        assert_eq!(ok_tool["executed"], false);
        assert!(ok_tool["time"]["created"].is_number());
        assert!(ok_tool["time"]["ran"].is_number());
        assert!(ok_tool["time"]["completed"].is_number());
        assert_eq!(ok_tool["state"]["status"], "completed");

        let err_tool = &assistant["content"][1];
        assert_eq!(err_tool["state"]["status"], "error");
        assert_eq!(err_tool["state"]["error"]["type"], "error");
        assert_eq!(err_tool["state"]["error"]["message"], "exit 1");
    }
}
