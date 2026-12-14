//! Native codec and local store for **Claude Code** (`~/.claude/projects/`).
//!
//! Claude Code stores one append-only JSONL file per session under
//! `~/.claude/projects/<encoded-cwd>/<uuid>.jsonl` (overridable via
//! `$CLAUDE_CONFIG_DIR/projects`). Messages form a `parentUuid -> uuid` tree
//! when the user rewinds; [`ClaudeCode::to_common`] walks the active branch
//! from the newest conversational leaf back to the root via [`crate::tree`],
//! and [`ClaudeCode::from_common`] emits a clean single-branch JSONL chain
//! anchored by a `summary` header line.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::harness::{
    HarnessId, atomic_write, det_uuid, encode_project_slug, file_mtime, home_dir, parse_timestamp,
    walk_files,
};
use crate::ir::{
    Block, Message, Meta, QuestionItem, Role, StopReason, ToolOutput, collect_question_tools,
    format_claude_question_text, format_claude_tool_use_result, normalize_tool,
    parse_question_answers,
};
use crate::traits::{
    Common, Discovered, FromCommon, Harness, Saved, SessionReader, SessionWriter, TextParser,
    TextSerializer, ToCommon, Transcript,
};
use crate::tree::{TreeNode, active_branch_indices};

/// Marker type for Claude Code sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaudeCode;

impl Harness for ClaudeCode {
    const NAME: &'static str = "claude_code";
    type Body = Vec<ClaudeRecord>;
}

/// One parsed JSONL record from a Claude Code session file.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ClaudeRecord {
    pub record_type: String,
    pub uuid: Option<String>,
    pub parent_uuid: Option<String>,
    pub session_id: Option<String>,
    pub timestamp: Option<DateTime<Utc>>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub version: Option<String>,
    pub is_compact_summary: bool,
    pub is_sidechain: bool,
    pub is_meta: bool,
    pub is_visible_in_transcript_only: bool,
    pub raw: Value,
}

impl ClaudeRecord {
    fn from_value(raw: Value) -> Option<Self> {
        let obj = raw.as_object()?;
        let record_type = obj.get("type")?.as_str()?.to_string();
        let uuid = obj
            .get("uuid")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let parent_uuid = obj
            .get("parentUuid")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let session_id = obj
            .get("sessionId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let timestamp = obj.get("timestamp").and_then(parse_timestamp);
        let cwd = obj
            .get("cwd")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let git_branch = obj
            .get("gitBranch")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let version = obj
            .get("version")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let is_compact_summary = obj
            .get("isCompactSummary")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_sidechain = obj
            .get("isSidechain")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_meta = obj.get("isMeta").and_then(Value::as_bool).unwrap_or(false);
        let is_visible_in_transcript_only = obj
            .get("isVisibleInTranscriptOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        Some(Self {
            record_type,
            uuid,
            parent_uuid,
            session_id,
            timestamp,
            cwd,
            git_branch,
            version,
            is_compact_summary,
            is_sidechain,
            is_meta,
            is_visible_in_transcript_only,
            raw,
        })
    }

    fn is_conversational(&self) -> bool {
        matches!(self.record_type.as_str(), "user" | "assistant")
            && !self.is_compact_summary
            && !self.is_sidechain
            && !self.is_meta
            && !self.is_visible_in_transcript_only
            && self.raw.get("message").is_some()
    }
}

impl TextParser for ClaudeCode {
    fn from_text(text: &str) -> Result<Transcript<Self>> {
        let mut records = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if let Some(rec) = ClaudeRecord::from_value(value) {
                records.push(rec);
            }
        }

        if records.is_empty() {
            return Err(Error::Parse {
                harness: Self::NAME,
                message: "no valid Claude Code JSONL records found".into(),
            });
        }

        let meta = extract_meta(&records);
        Ok(Transcript::new(meta, records))
    }
}

impl TextSerializer for ClaudeCode {
    fn to_text(transcript: &Transcript<Self>) -> Result<String> {
        let mut out = String::new();
        for rec in &transcript.body {
            let line = serde_json::to_string(&rec.raw).map_err(|err| Error::Serialize {
                harness: Self::NAME,
                message: err.to_string(),
            })?;
            out.push_str(&line);
            out.push('\n');
        }
        Ok(out)
    }
}

impl ToCommon for ClaudeCode {
    fn to_common(transcript: &Transcript<Self>) -> Result<Transcript<Common>> {
        let nodes: Vec<TreeNode<'_>> = transcript
            .body
            .iter()
            .enumerate()
            .map(|(index, rec)| TreeNode {
                index,
                id: rec.uuid.as_deref(),
                parent_id: rec.parent_uuid.as_deref(),
                timestamp: rec.timestamp,
                is_conversational: rec.is_conversational(),
            })
            .collect();

        let active = active_branch_indices(&nodes)
            .into_iter()
            .map(|idx| &transcript.body[idx]);
        let messages = messages_from_records(active, transcript.meta.timestamp);
        Ok(Transcript::new(transcript.meta.clone(), messages))
    }
}

/// Converts records of the active branch (root → leaf order) into IR messages,
/// skipping bookkeeping records and messages without any supported block.
fn messages_from_records<'a>(
    records: impl IntoIterator<Item = &'a ClaudeRecord>,
    fallback_ts: DateTime<Utc>,
) -> Vec<Message> {
    let mut messages = Vec::new();
    for rec in records {
        if !rec.is_conversational() {
            continue;
        }
        let Some(msg_obj) = rec.raw.get("message").and_then(Value::as_object) else {
            continue;
        };
        let role = match rec.record_type.as_str() {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            _ => continue,
        };

        let mut blocks = parse_claude_content(msg_obj.get("content"));
        if blocks.is_empty() {
            continue;
        }
        if role == Role::User
            && let Some(answers) = rec.raw.get("toolUseResult").and_then(|r| r.get("answers"))
        {
            for block in &mut blocks {
                if let Block::ToolResult {
                    content,
                    is_error: false,
                    ..
                } = block
                    && content.as_text().trim().is_empty()
                {
                    *content = ToolOutput::Json(json!({ "answers": answers }));
                }
            }
        }

        let model = if role == Role::Assistant {
            msg_obj
                .get("model")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        } else {
            None
        };
        let stop_reason = if role == Role::Assistant {
            msg_obj
                .get("stop_reason")
                .and_then(Value::as_str)
                .map(parse_stop_reason)
        } else {
            None
        };

        messages.push(Message {
            role,
            content: blocks,
            timestamp: rec.timestamp.unwrap_or(fallback_ts),
            model,
            stop_reason,
        });
    }
    messages
}

/// Fields of one JSONL line needed to rebuild the active branch. Deserializing
/// into this skips `message` and every other payload without allocating it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_excessive_bools)]
struct RecordHeader {
    #[serde(rename = "type")]
    record_type: Option<String>,
    uuid: Option<String>,
    parent_uuid: Option<String>,
    timestamp: Option<Value>,
    #[serde(default)]
    is_compact_summary: bool,
    #[serde(default)]
    is_sidechain: bool,
    #[serde(default)]
    is_meta: bool,
    #[serde(default)]
    is_visible_in_transcript_only: bool,
    message: Option<IgnoredAny>,
}

/// Result of [`ClaudeStore::load_tail_common`].
#[derive(Debug)]
pub struct TailLoad {
    /// Metadata plus messages built from the tail records only.
    pub transcript: Transcript<Common>,
    /// Conversational records parsed for the tail.
    pub records_read: usize,
    /// Conversational records on the whole active branch. One message can span
    /// several records (Claude Code writes each content block separately).
    pub records_total: usize,
}

/// Position and tree links of one record, as indexed by [`ClaudeStore::load_tail_common`].
struct IndexedRecord {
    offset: u64,
    len: usize,
    uuid: Option<String>,
    parent_uuid: Option<String>,
    timestamp: Option<DateTime<Utc>>,
    is_conversational: bool,
}

impl IndexedRecord {
    fn from_header(header: RecordHeader, offset: u64, len: usize) -> Option<Self> {
        let record_type = header.record_type?;
        let is_conversational = matches!(record_type.as_str(), "user" | "assistant")
            && !header.is_compact_summary
            && !header.is_sidechain
            && !header.is_meta
            && !header.is_visible_in_transcript_only
            && header.message.is_some();
        Some(Self {
            offset,
            len,
            uuid: header.uuid,
            parent_uuid: header.parent_uuid,
            timestamp: header.timestamp.as_ref().and_then(parse_timestamp),
            is_conversational,
        })
    }
}

impl FromCommon for ClaudeCode {
    fn from_common(transcript: &Transcript<Common>) -> Result<Transcript<Self>> {
        let session_id = if Uuid::parse_str(&transcript.meta.id).is_ok() {
            transcript.meta.id.clone()
        } else {
            Uuid::new_v4().to_string()
        };

        let same_harness = transcript.meta.source_harness == Some(HarnessId::ClaudeCode);
        let mut meta = transcript.meta.clone();
        meta.id.clone_from(&session_id);
        meta.source_harness = Some(HarnessId::ClaudeCode);
        if !same_harness {
            meta.model = None;
            meta.cli_version = None;
        }
        if meta.title.is_none() {
            meta.title = meta.effective_title(&transcript.body);
        }

        let id_map = build_tool_id_map(&session_id, &transcript.body);
        let question_tools = collect_question_tools(&transcript.body);
        let mut records: Vec<ClaudeRecord> = Vec::with_capacity(transcript.body.len() + 1);
        let mut parent_uuid: Option<String> = None;
        let mut last_turn_uuid: Option<String> = None;

        for (idx, msg) in transcript.body.iter().enumerate() {
            let content = serialize_claude_blocks(&msg.content, &id_map, &question_tools);
            if content.is_empty() {
                continue;
            }

            let turn_uuid = det_uuid(&session_id, "claude-turn", idx).to_string();
            let role_str = match msg.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            let ts_str = msg.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true);

            let mut api_msg = Map::new();
            api_msg.insert("role".into(), Value::String(role_str.to_string()));
            api_msg.insert("content".into(), Value::Array(content));
            if msg.role == Role::Assistant {
                if same_harness && let Some(m) = msg.model.as_deref().or(meta.model.as_deref()) {
                    api_msg.insert("model".into(), Value::String(m.to_string()));
                }
                if let Some(sr) = &msg.stop_reason {
                    api_msg.insert(
                        "stop_reason".into(),
                        Value::String(stop_reason_str(sr).to_string()),
                    );
                }
            }

            let mut env = Map::new();
            env.insert("type".into(), Value::String(role_str.to_string()));
            env.insert("uuid".into(), Value::String(turn_uuid.clone()));
            env.insert(
                "parentUuid".into(),
                parent_uuid
                    .as_ref()
                    .map_or(Value::Null, |p| Value::String(p.clone())),
            );
            env.insert("sessionId".into(), Value::String(session_id.clone()));
            env.insert("timestamp".into(), Value::String(ts_str));
            if let Some(cwd) = &meta.cwd {
                env.insert("cwd".into(), Value::String(cwd.clone()));
            }
            if let Some(branch) = &meta.git_branch {
                env.insert("gitBranch".into(), Value::String(branch.clone()));
            }
            if same_harness && let Some(ver) = &meta.cli_version {
                env.insert("version".into(), Value::String(ver.clone()));
            }
            env.insert("message".into(), Value::Object(api_msg));
            if msg.role == Role::User {
                maybe_insert_question_result(&mut env, msg, &id_map, &question_tools);
            }

            if let Some(rec) = ClaudeRecord::from_value(Value::Object(env)) {
                records.push(rec);
                parent_uuid = Some(turn_uuid.clone());
                last_turn_uuid = Some(turn_uuid);
            }
        }

        // Prepend a summary record anchored to `last_turn_uuid` so `claude --resume`
        // displays a clean title and resolves the active leaf properly.
        if let (Some(title), Some(leaf_uuid)) = (
            meta.title.as_deref().filter(|t| !t.is_empty()),
            last_turn_uuid,
        ) {
            let summary_val = json!({
                "type": "summary",
                "summary": title,
                "leafUuid": leaf_uuid,
            });
            if let Some(summary_rec) = ClaudeRecord::from_value(summary_val) {
                records.insert(0, summary_rec);
            }
        }

        Ok(Transcript::new(meta, records))
    }
}

fn build_tool_id_map(session_id: &str, messages: &[Message]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut counter = 0usize;
    for msg in messages {
        for block in &msg.content {
            if let Block::ToolUse { id, .. } = block
                && !map.contains_key(id)
            {
                let safe = sanitize_tool_id(id, session_id, counter);
                counter += 1;
                map.insert(id.clone(), safe);
            }
        }
    }
    map
}

fn sanitize_tool_id(raw: &str, session_id: &str, idx: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        format!(
            "toolu_{}",
            det_uuid(session_id, "claude-tool", idx).simple()
        )
    } else {
        cleaned
    }
}

fn maybe_insert_question_result(
    env: &mut Map<String, Value>,
    msg: &Message,
    id_map: &HashMap<String, String>,
    question_tools: &HashMap<&str, &[QuestionItem]>,
) {
    let mut results = msg.content.iter().filter_map(|b| match b {
        Block::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => Some((tool_use_id, content, *is_error)),
        _ => None,
    });
    if let (Some((tool_use_id, content, false)), None) = (results.next(), results.next())
        && let Some(questions) = question_tools.get(tool_use_id.as_str())
        && let Some(answers) = parse_question_answers(questions, content)
    {
        let mapped_id = id_map
            .get(tool_use_id)
            .cloned()
            .unwrap_or_else(|| tool_use_id.clone());
        env.insert("sourceToolUseID".into(), Value::String(mapped_id));
        env.insert(
            "toolUseResult".into(),
            format_claude_tool_use_result(questions, &answers),
        );
    }
}

fn serialize_claude_blocks(
    blocks: &[Block],
    id_map: &HashMap<String, String>,
    question_tools: &HashMap<&str, &[QuestionItem]>,
) -> Vec<Value> {
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            Block::Text { text } => {
                out.push(json!({
                    "type": "text",
                    "text": text,
                }));
            }
            Block::Thinking { text } => {
                out.push(json!({
                    "type": "thinking",
                    "thinking": text,
                    "signature": "",
                }));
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
                obj.insert("content".into(), Value::String(text));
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

#[allow(clippy::too_many_lines)]
fn extract_meta(records: &[ClaudeRecord]) -> Meta {
    let mut id = String::new();
    let mut cwd = None;
    let mut git_branch = None;
    let mut cli_version = None;
    let mut model = None;
    let mut earliest_ts: Option<DateTime<Utc>> = None;

    let mut custom_title = None;
    let mut agent_name = None;
    let mut ai_title = None;
    let mut summary_title = None;
    let mut first_user_prompt = None;

    for rec in records {
        if id.is_empty()
            && let Some(sid) = &rec.session_id
            && !sid.is_empty()
        {
            id.clone_from(sid);
        }
        if cwd.is_none() && rec.cwd.is_some() {
            cwd.clone_from(&rec.cwd);
        }
        if git_branch.is_none() && rec.git_branch.is_some() {
            git_branch.clone_from(&rec.git_branch);
        }
        if cli_version.is_none() && rec.version.is_some() {
            cli_version.clone_from(&rec.version);
        }
        if let Some(ts) = rec.timestamp {
            earliest_ts = Some(earliest_ts.map_or(ts, |prev| prev.min(ts)));
        }
        if model.is_none()
            && rec.record_type == "assistant"
            && let Some(m) = rec
                .raw
                .get("message")
                .and_then(|m| m.get("model"))
                .and_then(Value::as_str)
        {
            model = Some(m.to_string());
        }

        if first_user_prompt.is_none() && rec.record_type == "user" && rec.is_conversational() {
            let blocks =
                parse_claude_content(rec.raw.get("message").and_then(|m| m.get("content")));
            for block in blocks {
                if let Block::Text { text } = block
                    && let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty())
                {
                    let mut preview = String::new();
                    for (idx, ch) in line.chars().enumerate() {
                        if idx >= 72 {
                            preview.push('…');
                            break;
                        }
                        preview.push(ch);
                    }
                    first_user_prompt = Some(preview);
                    break;
                }
            }
        }

        match rec.record_type.as_str() {
            "custom-title" => {
                if let Some(t) = rec.raw.get("customTitle").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    custom_title = Some(t.trim().to_string());
                }
            }
            "agent-name" => {
                if let Some(t) = rec.raw.get("agentName").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    agent_name = Some(t.trim().to_string());
                }
            }
            "ai-title" => {
                if let Some(t) = rec
                    .raw
                    .get("aiTitle")
                    .or_else(|| rec.raw.get("title"))
                    .and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    ai_title = Some(t.trim().to_string());
                }
            }
            "summary" if summary_title.is_none() => {
                if let Some(t) = rec.raw.get("summary").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    summary_title = Some(t.trim().to_string());
                }
            }
            _ => {}
        }
    }

    let title = custom_title
        .or(agent_name)
        .or(ai_title)
        .or(summary_title)
        .or(first_user_prompt);

    Meta {
        id,
        source_harness: Some(HarnessId::ClaudeCode),
        timestamp: earliest_ts.unwrap_or(DateTime::UNIX_EPOCH),
        cwd,
        git_branch,
        title,
        model,
        cli_version,
    }
}

fn parse_claude_content(content: Option<&Value>) -> Vec<Block> {
    let Some(content) = content else {
        return Vec::new();
    };
    if let Some(text) = content.as_str() {
        if is_local_command_boilerplate(text) || text.trim().is_empty() {
            return Vec::new();
        }
        return vec![Block::Text {
            text: text.to_string(),
        }];
    }
    let Some(arr) = content.as_array() else {
        return Vec::new();
    };

    let mut blocks = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(block_type) = item.get("type").and_then(Value::as_str) else {
            continue;
        };
        match block_type {
            "text" => {
                if let Some(text) = item.get("text").and_then(Value::as_str)
                    && !is_local_command_boilerplate(text)
                    && !text.trim().is_empty()
                {
                    blocks.push(Block::Text {
                        text: text.to_string(),
                    });
                }
            }
            "thinking" => {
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
            "tool_use" => {
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let input = item.get("input").cloned().unwrap_or(Value::Null);
                blocks.push(Block::ToolUse {
                    id,
                    tool: normalize_tool(name, input),
                });
            }
            "tool_result" => {
                let tool_use_id = item
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let is_error = item
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let output = parse_tool_result_content(item.get("content"));
                blocks.push(Block::ToolResult {
                    tool_use_id,
                    content: output,
                    is_error,
                });
            }
            "image" => {
                if let Some(source) = item.get("source")
                    && let (Some(media_type), Some(data)) = (
                        source.get("media_type").and_then(Value::as_str),
                        source.get("data").and_then(Value::as_str),
                    )
                {
                    blocks.push(Block::Image {
                        media_type: media_type.to_string(),
                        data: data.to_string(),
                    });
                }
            }
            _ => {}
        }
    }
    blocks
}

fn parse_tool_result_content(content: Option<&Value>) -> ToolOutput {
    let Some(val) = content else {
        return ToolOutput::Text(String::new());
    };
    if let Some(s) = val.as_str() {
        return ToolOutput::Text(s.to_string());
    }
    if let Some(arr) = val.as_array() {
        let mut parts = Vec::new();
        for elem in arr {
            if let Some(text) = elem.get("text").and_then(Value::as_str) {
                parts.push(text);
            }
        }
        if !parts.is_empty() {
            return ToolOutput::Text(parts.join("\n"));
        }
    }
    ToolOutput::Json(val.clone())
}

fn is_local_command_boilerplate(text: &str) -> bool {
    let t = text.trim();
    t.starts_with("<local-command-caveat>")
        || (t.starts_with("<command-name>") && t.ends_with("</command-args>"))
        || (t.starts_with("<command-name>") && t.ends_with("</command-name>"))
        || (t.starts_with("<local-command-stdout>") && t.ends_with("</local-command-stdout>"))
}

fn parse_stop_reason(s: &str) -> StopReason {
    match s {
        "end_turn" | "stop" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "aborted" | "cancelled" => StopReason::Aborted,
        "error" => StopReason::Error,
        other => StopReason::Other(other.to_string()),
    }
}

fn stop_reason_str(sr: &StopReason) -> &str {
    match sr {
        StopReason::EndTurn => "end_turn",
        StopReason::ToolUse => "tool_use",
        StopReason::MaxTokens => "max_tokens",
        StopReason::Aborted => "aborted",
        StopReason::Error => "error",
        StopReason::Other(s) => s.as_str(),
    }
}

/// Local store for Claude Code sessions (`~/.claude/projects`).
#[derive(Debug, Clone)]
pub struct ClaudeStore {
    projects_dir: PathBuf,
}

impl ClaudeStore {
    /// Loads only the last `max_records` conversational records of the active
    /// branch.
    ///
    /// The file is streamed once to index record headers (message bodies are
    /// skipped), the active branch is resolved exactly like [`ClaudeCode::to_common`],
    /// and only the selected tail lines are then read and parsed in full. Memory
    /// stays proportional to the tail instead of the file size.
    pub fn load_tail_common(&self, path: &Path, max_records: usize) -> Result<TailLoad> {
        let io_err = |source| Error::Io {
            path: path.to_path_buf(),
            source,
        };
        let mut reader = BufReader::new(File::open(path).map_err(io_err)?);
        let mut index = Vec::new();
        let mut line = Vec::new();
        let mut offset = 0u64;
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line).map_err(io_err)?;
            if read == 0 {
                break;
            }
            if let Ok(header) = serde_json::from_slice::<RecordHeader>(line.trim_ascii())
                && let Some(rec) = IndexedRecord::from_header(header, offset, read)
            {
                index.push(rec);
            }
            offset += read as u64;
        }
        if index.is_empty() {
            return Err(Error::Parse {
                harness: ClaudeCode::NAME,
                message: "no valid Claude Code JSONL records found".into(),
            });
        }

        let nodes: Vec<TreeNode<'_>> = index
            .iter()
            .enumerate()
            .map(|(i, rec)| TreeNode {
                index: i,
                id: rec.uuid.as_deref(),
                parent_id: rec.parent_uuid.as_deref(),
                timestamp: rec.timestamp,
                is_conversational: rec.is_conversational,
            })
            .collect();
        let conversational: Vec<usize> = active_branch_indices(&nodes)
            .into_iter()
            .filter(|&i| index[i].is_conversational)
            .collect();
        let total = conversational.len();
        let tail = &conversational[total.saturating_sub(max_records)..];

        let mut file = reader.into_inner();
        let mut records = Vec::with_capacity(tail.len());
        for &i in tail {
            let rec = &index[i];
            let mut buf = vec![0u8; rec.len];
            file.seek(SeekFrom::Start(rec.offset)).map_err(io_err)?;
            file.read_exact(&mut buf).map_err(io_err)?;
            if let Ok(value) = serde_json::from_slice::<Value>(buf.trim_ascii())
                && let Some(parsed) = ClaudeRecord::from_value(value)
            {
                records.push(parsed);
            }
        }

        let mut meta = extract_meta(&records);
        if meta.id.is_empty()
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            meta.id = stem.to_string();
        }
        let messages = messages_from_records(&records, meta.timestamp);
        Ok(TailLoad {
            transcript: Transcript::new(meta, messages),
            records_read: tail.len(),
            records_total: total,
        })
    }

    #[must_use]
    pub fn new(projects_dir: impl Into<PathBuf>) -> Self {
        Self {
            projects_dir: projects_dir.into(),
        }
    }

    /// Resolves `$CLAUDE_CONFIG_DIR/projects` or falls back to `~/.claude/projects`.
    #[must_use]
    pub fn default_root() -> Option<Self> {
        if let Some(cfg) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) {
            return Some(Self::new(PathBuf::from(cfg).join("projects")));
        }
        home_dir().map(|h| Self::new(h.join(".claude").join("projects")))
    }

    #[must_use]
    pub fn projects_dir(&self) -> &Path {
        &self.projects_dir
    }

    fn scan_meta(path: &Path) -> Option<Meta> {
        const SCAN_LINES: usize = 64;
        let file = File::open(path).ok()?;
        let reader = BufReader::new(file);
        let mut records = Vec::new();
        let mut lines_read = 0_usize;
        for line in reader.lines().take(SCAN_LINES).flatten() {
            lines_read += 1;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if let Some(rec) = ClaudeRecord::from_value(val) {
                records.push(rec);
            }
        }
        if records.is_empty() {
            return None;
        }
        // Claude Code creates the transcript file before the first prompt. When the
        // whole file fit in the scan window and holds no conversation turn, the
        // session is empty and not worth listing.
        let has_turn = records
            .iter()
            .any(|r| matches!(r.record_type.as_str(), "user" | "assistant"));
        if !has_turn && lines_read < SCAN_LINES {
            return None;
        }
        let mut meta = extract_meta(&records);
        if meta.id.is_empty()
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            meta.id = stem.to_string();
        }
        Some(meta)
    }

    /// Removes the session `.jsonl` file and its sibling subagents directory if present.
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
        let sub_dir = path.with_extension("");
        if sub_dir.is_dir() {
            let _ = std::fs::remove_dir_all(&sub_dir);
        }
        Ok(())
    }
}

impl SessionReader for ClaudeStore {
    type H = ClaudeCode;
    type Ref = PathBuf;

    fn discover(&self) -> Result<Vec<Discovered<Self::Ref>>> {
        if !self.projects_dir.exists() {
            return Ok(Vec::new());
        }
        let mut files = Vec::new();
        walk_files(
            &self.projects_dir,
            &[
                "subagents",
                "tool-results",
                "workflows",
                "memory",
                "artifacts",
            ],
            &mut files,
        );

        let mut out = Vec::new();
        for path in files {
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if let Some(meta) = Self::scan_meta(&path) {
                out.push(Discovered {
                    harness: HarnessId::ClaudeCode,
                    meta,
                    updated_at: file_mtime(&path),
                    reference: path,
                });
            }
        }
        Ok(out)
    }

    fn load(&self, reference: &Self::Ref) -> Result<Transcript<ClaudeCode>> {
        let text = std::fs::read_to_string(reference).map_err(|source| Error::Io {
            path: reference.clone(),
            source,
        })?;
        let mut transcript = ClaudeCode::from_text(&text)?;
        if transcript.meta.id.is_empty()
            && let Some(stem) = reference.file_stem().and_then(|s| s.to_str())
        {
            transcript.meta.id = stem.to_string();
        }
        Ok(transcript)
    }
}

impl SessionWriter for ClaudeStore {
    type H = ClaudeCode;
    type Ref = PathBuf;

    fn save(&self, transcript: &Transcript<ClaudeCode>) -> Result<Saved<Self::Ref>> {
        let id = if Uuid::parse_str(&transcript.meta.id).is_ok() {
            transcript.meta.id.clone()
        } else {
            Uuid::new_v4().to_string()
        };

        let slug = encode_project_slug(transcript.meta.cwd.as_deref().unwrap_or_default());
        let path = self.projects_dir.join(slug).join(format!("{id}.jsonl"));
        let text = ClaudeCode::to_text(transcript)?;
        atomic_write(&path, text.as_bytes())?;

        Ok(Saved {
            id,
            reference: path,
        })
    }

    fn save_common(&self, common: &Transcript<Common>) -> Result<Saved<Self::Ref>> {
        // Always mint a brand-new UUID so existing sessions are never overwritten.
        let mut fresh = common.clone();
        fresh.meta.id = Uuid::new_v4().to_string();
        let native = ClaudeCode::from_common(&fresh)?;
        self.save(&native)
    }
}
