//! Native codec and local store for **`OpenAI` Codex CLI** (`~/.codex/sessions/`).
//!
//! Codex stores each session as a JSONL rollout under
//! `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl` (and compresses
//! rollouts older than 7 days to `.jsonl.zst`). Session titles live in the
//! companion `$CODEX_HOME/session_index.jsonl` index file.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::harness::{
    HarnessId, atomic_write, det_uuid, file_mtime, home_dir, parse_data_url, parse_timestamp,
    walk_files,
};
use crate::ir::{
    Block, EditOp, Message, Meta, Role, Tool, ToolOutput, collect_question_tools,
    effective_question_header, effective_question_id, format_codex_question_result, normalize_tool,
    parse_question_answers,
};
use crate::traits::{
    Common, Discovered, FromCommon, Harness, Saved, SessionReader, SessionWriter, TextParser,
    TextSerializer, ToCommon, Transcript,
};

/// Marker type for Codex CLI sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Codex;

impl Harness for Codex {
    const NAME: &'static str = "codex";
    type Body = Vec<RolloutLine>;
}

/// One parsed line from a Codex rollout JSONL file.
#[derive(Debug, Clone, PartialEq)]
pub struct RolloutLine {
    pub timestamp: Option<DateTime<Utc>>,
    pub item_type: String,
    pub payload: Value,
}

impl RolloutLine {
    fn from_value(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let item_type = obj.get("type")?.as_str()?.to_string();
        let timestamp = obj.get("timestamp").and_then(parse_timestamp);
        let payload = obj.get("payload").cloned().unwrap_or(Value::Null);
        Some(Self {
            timestamp,
            item_type,
            payload,
        })
    }

    fn to_value(&self) -> Value {
        let ts = self
            .timestamp
            .unwrap_or(DateTime::UNIX_EPOCH)
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        json!({
            "timestamp": ts,
            "type": self.item_type,
            "payload": self.payload,
        })
    }
}

impl TextParser for Codex {
    fn from_text(text: &str) -> Result<Transcript<Self>> {
        let mut lines = Vec::new();
        for raw_line in text.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if let Some(line) = RolloutLine::from_value(&value) {
                lines.push(line);
            }
        }

        if lines.is_empty() {
            return Err(Error::Parse {
                harness: Self::NAME,
                message: "no valid Codex rollout JSONL records found".into(),
            });
        }

        let meta = extract_meta(&lines);
        Ok(Transcript::new(meta, lines))
    }
}

impl TextSerializer for Codex {
    fn to_text(transcript: &Transcript<Self>) -> Result<String> {
        let mut out = String::new();
        for line in &transcript.body {
            let encoded =
                serde_json::to_string(&line.to_value()).map_err(|err| Error::Serialize {
                    harness: Self::NAME,
                    message: err.to_string(),
                })?;
            out.push_str(&encoded);
            out.push('\n');
        }
        Ok(out)
    }
}

impl ToCommon for Codex {
    #[allow(clippy::too_many_lines)]
    fn to_common(transcript: &Transcript<Self>) -> Result<Transcript<Common>> {
        let mut canonical_exec_ids: HashSet<String> = HashSet::new();
        for line in &transcript.body {
            if line.item_type == "event_msg"
                && line.payload.get("type").and_then(Value::as_str) == Some("exec_command_end")
                && let Some(call_id) = line.payload.get("call_id").and_then(Value::as_str)
            {
                canonical_exec_ids.insert(call_id.to_string());
            }
        }

        let mut messages: Vec<Message> = Vec::new();
        let mut current_model = transcript.meta.model.clone();

        for line in &transcript.body {
            let ts = line.timestamp.unwrap_or(transcript.meta.timestamp);
            match line.item_type.as_str() {
                "turn_context" => {
                    if let Some(m) = line.payload.get("model").and_then(Value::as_str) {
                        current_model = Some(m.to_string());
                    }
                }
                "response_item" => {
                    let Some(kind) = line.payload.get("type").and_then(Value::as_str) else {
                        continue;
                    };
                    match kind {
                        "message" => {
                            if let Some(msg) =
                                parse_codex_message(&line.payload, ts, current_model.as_deref())
                            {
                                messages.push(msg);
                            }
                        }
                        "reasoning" => {
                            if let Some(thinking) = parse_codex_reasoning(&line.payload) {
                                messages.push(Message {
                                    role: Role::Assistant,
                                    content: vec![Block::Thinking { text: thinking }],
                                    timestamp: ts,
                                    model: current_model.clone(),
                                    stop_reason: None,
                                });
                            }
                        }
                        "function_call" => {
                            let call_id = line
                                .payload
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let name = line
                                .payload
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown");
                            let args_val = parse_function_arguments(line.payload.get("arguments"));
                            let tool = normalize_tool(name, args_val);
                            messages.push(Message {
                                role: Role::Assistant,
                                content: vec![Block::ToolUse { id: call_id, tool }],
                                timestamp: ts,
                                model: current_model.clone(),
                                stop_reason: None,
                            });
                        }
                        "function_call_output" => {
                            let call_id = line
                                .payload
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            if canonical_exec_ids.contains(&call_id) {
                                continue;
                            }
                            let output = extract_codex_output(line.payload.get("output"));
                            messages.push(Message {
                                role: Role::User,
                                content: vec![Block::ToolResult {
                                    tool_use_id: call_id,
                                    content: output,
                                    is_error: false,
                                }],
                                timestamp: ts,
                                model: None,
                                stop_reason: None,
                            });
                        }
                        "custom_tool_call" => {
                            let call_id = line
                                .payload
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let name = line
                                .payload
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown");
                            let input_val =
                                line.payload.get("input").cloned().unwrap_or(Value::Null);
                            let tool = if name == "apply_patch" {
                                input_val.as_str().map_or_else(
                                    || Tool::Other {
                                        name: name.to_string(),
                                        input: input_val.clone(),
                                    },
                                    parse_apply_patch,
                                )
                            } else if name == "exec" {
                                input_val.as_str().map_or_else(
                                    || Tool::Other {
                                        name: name.to_string(),
                                        input: input_val.clone(),
                                    },
                                    parse_codex_exec_js,
                                )
                            } else {
                                normalize_tool(name, input_val)
                            };
                            messages.push(Message {
                                role: Role::Assistant,
                                content: vec![Block::ToolUse { id: call_id, tool }],
                                timestamp: ts,
                                model: current_model.clone(),
                                stop_reason: None,
                            });
                        }
                        "custom_tool_call_output" => {
                            let call_id = line
                                .payload
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let (output, is_error) =
                                parse_custom_tool_output(line.payload.get("output"));
                            messages.push(Message {
                                role: Role::User,
                                content: vec![Block::ToolResult {
                                    tool_use_id: call_id,
                                    content: output,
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
                "event_msg"
                    if line.payload.get("type").and_then(Value::as_str)
                        == Some("exec_command_end") =>
                {
                    let call_id = line
                        .payload
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let text = line
                        .payload
                        .get("aggregated_output")
                        .or_else(|| line.payload.get("stdout"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let exit_code = line
                        .payload
                        .get("exit_code")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    messages.push(Message {
                        role: Role::User,
                        content: vec![Block::ToolResult {
                            tool_use_id: call_id,
                            content: ToolOutput::Text(text),
                            is_error: exit_code != 0,
                        }],
                        timestamp: ts,
                        model: None,
                        stop_reason: None,
                    });
                }
                _ => {}
            }
        }

        infer_codex_multi_select(&mut messages);

        let mut meta = transcript.meta.clone();
        if meta.title.is_none() {
            meta.title = meta.effective_title(&messages);
        }
        Ok(Transcript::new(meta, messages))
    }
}

impl FromCommon for Codex {
    #[allow(clippy::too_many_lines)]
    fn from_common(transcript: &Transcript<Common>) -> Result<Transcript<Self>> {
        let session_id = if Uuid::parse_str(&transcript.meta.id).is_ok() {
            transcript.meta.id.clone()
        } else {
            Uuid::new_v4().to_string()
        };

        let same_harness = transcript.meta.source_harness == Some(HarnessId::Codex);
        let mut meta = transcript.meta.clone();
        meta.id.clone_from(&session_id);
        meta.source_harness = Some(HarnessId::Codex);
        if !same_harness {
            meta.model = None;
            meta.cli_version = None;
        }
        if meta.title.is_none() {
            meta.title = meta.effective_title(&transcript.body);
        }

        let mut lines: Vec<RolloutLine> = Vec::new();

        // `session_meta` requires `"model_provider": "openai"` and `"base_instructions": null`.
        let mut sm_payload = json!({
            "id": session_id,
            "timestamp": meta.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true),
            "cwd": meta.cwd.clone().unwrap_or_default(),
            "originator": "codex_cli_rs",
            "cli_version": meta.cli_version.clone().unwrap_or_default(),
            "source": "cli",
            "model_provider": "openai",
            "base_instructions": Value::Null,
        });
        if let Some(branch) = meta.git_branch.as_deref()
            && let Value::Object(obj) = &mut sm_payload
        {
            obj.insert("git".into(), json!({ "branch": branch }));
        }
        lines.push(RolloutLine {
            timestamp: Some(meta.timestamp),
            item_type: "session_meta".into(),
            payload: sm_payload,
        });

        let id_map = build_call_id_map(&session_id, &transcript.body);
        let question_tools = collect_question_tools(&transcript.body);
        let mut pending_patch_ids: HashSet<String> = HashSet::new();

        for (turn_idx, msg) in transcript.body.iter().enumerate() {
            let ts = Some(msg.timestamp);
            if msg.role == Role::Assistant {
                let mut tc = json!({ "turn_id": format!("turn-{turn_idx}") });
                if same_harness
                    && let Some(m) = msg.model.as_deref().or(meta.model.as_deref())
                    && let Value::Object(obj) = &mut tc
                {
                    obj.insert("model".into(), Value::String(m.to_string()));
                }
                lines.push(RolloutLine {
                    timestamp: ts,
                    item_type: "turn_context".into(),
                    payload: tc,
                });
            }

            let role_str = match msg.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            let mut content_buf: Vec<Value> = Vec::new();
            let mut text_buf: Vec<String> = Vec::new();

            for block in &msg.content {
                match block {
                    Block::Text { text } => {
                        let part_type = match msg.role {
                            Role::User => "input_text",
                            Role::Assistant => "output_text",
                        };
                        content_buf.push(json!({ "type": part_type, "text": text }));
                        text_buf.push(text.clone());
                    }
                    Block::Image { media_type, data } => {
                        content_buf.push(json!({
                            "type": "input_image",
                            "image_url": format!("data:{media_type};base64,{data}"),
                        }));
                    }
                    Block::Thinking { text } => {
                        flush_codex_message(
                            &mut lines,
                            &mut content_buf,
                            &mut text_buf,
                            msg.role,
                            role_str,
                            ts,
                        );
                        lines.push(RolloutLine {
                            timestamp: ts,
                            item_type: "response_item".into(),
                            payload: json!({
                                "type": "reasoning",
                                "summary": [{ "type": "summary_text", "text": text }],
                                "encrypted_content": Value::Null,
                            }),
                        });
                    }
                    Block::ToolUse { id, tool } => {
                        flush_codex_message(
                            &mut lines,
                            &mut content_buf,
                            &mut text_buf,
                            msg.role,
                            role_str,
                            ts,
                        );
                        let call_id = id_map.get(id).cloned().unwrap_or_else(|| id.clone());
                        if is_patch_tool(tool) {
                            pending_patch_ids.insert(call_id.clone());
                        } else {
                            pending_patch_ids.remove(&call_id);
                        }
                        emit_codex_tool_use(&mut lines, ts, &call_id, tool);
                    }
                    Block::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } => {
                        flush_codex_message(
                            &mut lines,
                            &mut content_buf,
                            &mut text_buf,
                            msg.role,
                            role_str,
                            ts,
                        );
                        let call_id = id_map
                            .get(tool_use_id)
                            .cloned()
                            .unwrap_or_else(|| tool_use_id.clone());
                        if pending_patch_ids.remove(&call_id) {
                            let wrapped = json!({
                                "output": content.as_text(),
                                "metadata": {
                                    "exit_code": i64::from(*is_error),
                                    "duration_seconds": 0.0,
                                }
                            })
                            .to_string();
                            lines.push(RolloutLine {
                                timestamp: ts,
                                item_type: "response_item".into(),
                                payload: json!({
                                    "type": "custom_tool_call_output",
                                    "call_id": call_id,
                                    "output": wrapped,
                                }),
                            });
                        } else {
                            let output_text = if !*is_error
                                && let Some(questions) = question_tools.get(tool_use_id.as_str())
                                && let Some(answers) = parse_question_answers(questions, content)
                            {
                                format_codex_question_result(questions, &answers)
                            } else {
                                content.as_text()
                            };
                            lines.push(RolloutLine {
                                timestamp: ts,
                                item_type: "response_item".into(),
                                payload: json!({
                                    "type": "function_call_output",
                                    "call_id": call_id.clone(),
                                    "output": output_text,
                                }),
                            });
                            if *is_error {
                                lines.push(RolloutLine {
                                    timestamp: ts,
                                    item_type: "event_msg".into(),
                                    payload: json!({
                                        "type": "exec_command_end",
                                        "call_id": call_id,
                                        "aggregated_output": content.as_text(),
                                        "exit_code": 1,
                                    }),
                                });
                            }
                        }
                    }
                }
            }

            flush_codex_message(
                &mut lines,
                &mut content_buf,
                &mut text_buf,
                msg.role,
                role_str,
                ts,
            );
        }

        Ok(Transcript::new(meta, lines))
    }
}

fn infer_codex_multi_select(messages: &mut [Message]) {
    let results: HashMap<String, ToolOutput> = messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            Block::ToolResult {
                tool_use_id,
                content,
                is_error: false,
            } if !tool_use_id.is_empty() => Some((tool_use_id.clone(), content.clone())),
            _ => None,
        })
        .collect();

    for msg in messages {
        for block in &mut msg.content {
            if let Block::ToolUse {
                id,
                tool: Tool::Question { questions },
            } = block
                && let Some(out) = results.get(id)
                && let Some(ans_vecs) = parse_question_answers(questions, out)
            {
                for (q, ans) in questions.iter_mut().zip(ans_vecs) {
                    if ans.len() > 1 {
                        q.multi_select = true;
                    }
                }
            }
        }
    }
}

fn build_call_id_map(session_id: &str, messages: &[Message]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut counter = 0usize;
    for msg in messages {
        for block in &msg.content {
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
                let call_id = if cleaned.is_empty() {
                    format!(
                        "call_{}",
                        det_uuid(session_id, "codex-call", counter).simple()
                    )
                } else {
                    cleaned
                };
                counter += 1;
                map.insert(id.clone(), call_id);
            }
        }
    }
    map
}

fn flush_codex_message(
    lines: &mut Vec<RolloutLine>,
    content_buf: &mut Vec<Value>,
    text_buf: &mut Vec<String>,
    role: Role,
    role_str: &str,
    timestamp: Option<DateTime<Utc>>,
) {
    if content_buf.is_empty() {
        return;
    }
    lines.push(RolloutLine {
        timestamp,
        item_type: "response_item".into(),
        payload: json!({
            "type": "message",
            "role": role_str,
            "content": std::mem::take(content_buf),
        }),
    });
    if !text_buf.is_empty() {
        let joined = std::mem::take(text_buf).join("\n\n");
        let ev = match role {
            Role::User => json!({ "type": "user_message", "message": joined, "kind": "plain" }),
            Role::Assistant => json!({ "type": "agent_message", "message": joined }),
        };
        lines.push(RolloutLine {
            timestamp,
            item_type: "event_msg".into(),
            payload: ev,
        });
    }
}

fn is_patch_tool(tool: &Tool) -> bool {
    matches!(
        tool,
        Tool::Write { .. } | Tool::Edit { .. } | Tool::MultiEdit { .. } | Tool::Patch { .. }
    )
}

fn emit_codex_tool_use(
    lines: &mut Vec<RolloutLine>,
    timestamp: Option<DateTime<Utc>>,
    call_id: &str,
    tool: &Tool,
) {
    match tool {
        Tool::Bash { command, workdir } => {
            let mut args = Map::new();
            args.insert("cmd".into(), Value::String(command.clone()));
            if let Some(w) = workdir {
                args.insert("workdir".into(), Value::String(w.clone()));
            }
            lines.push(RolloutLine {
                timestamp,
                item_type: "response_item".into(),
                payload: json!({
                    "type": "function_call",
                    "name": "exec_command",
                    "arguments": Value::Object(args).to_string(),
                    "call_id": call_id,
                }),
            });
        }
        Tool::Write { file_path, content } => {
            let patch = build_add_patch(file_path, content);
            push_patch_call(lines, timestamp, call_id, &patch);
        }
        Tool::Edit {
            file_path,
            old_string,
            new_string,
            ..
        } => {
            let patch = build_update_patch(
                file_path,
                &[EditOp {
                    old_string: old_string.clone(),
                    new_string: new_string.clone(),
                    replace_all: false,
                }],
            );
            push_patch_call(lines, timestamp, call_id, &patch);
        }
        Tool::MultiEdit { file_path, edits } => {
            let patch = build_update_patch(file_path, edits);
            push_patch_call(lines, timestamp, call_id, &patch);
        }
        Tool::Patch { patch, .. } => {
            push_patch_call(lines, timestamp, call_id, patch);
        }
        Tool::Question { questions } => {
            let args_json = json!({ "questions": encode_codex_questions(questions) }).to_string();
            lines.push(RolloutLine {
                timestamp,
                item_type: "response_item".into(),
                payload: json!({
                    "type": "function_call",
                    "name": "request_user_input",
                    "arguments": args_json,
                    "call_id": call_id,
                }),
            });
        }
        Tool::Read { .. }
        | Tool::WebSearch { .. }
        | Tool::WebFetch { .. }
        | Tool::Todo { .. }
        | Tool::Other { .. } => {
            let (name, input) = tool.to_claude_shape();
            lines.push(RolloutLine {
                timestamp,
                item_type: "response_item".into(),
                payload: json!({
                    "type": "function_call",
                    "name": sanitize_openai_tool_name(&name),
                    "arguments": input.to_string(),
                    "call_id": call_id,
                }),
            });
        }
    }
}

fn encode_codex_questions(questions: &[crate::ir::QuestionItem]) -> Vec<Value> {
    questions
        .iter()
        .enumerate()
        .map(|(idx, q)| {
            let mut obj = Map::new();
            obj.insert("id".into(), Value::String(effective_question_id(q, idx)));
            obj.insert(
                "header".into(),
                Value::String(effective_question_header(q, idx)),
            );
            obj.insert("question".into(), Value::String(q.question.clone()));
            obj.insert("isOther".into(), Value::Bool(true));
            obj.insert("isSecret".into(), Value::Bool(false));
            if !q.options.is_empty() {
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
                obj.insert("options".into(), Value::Array(opts));
            }
            Value::Object(obj)
        })
        .collect()
}

fn push_patch_call(
    lines: &mut Vec<RolloutLine>,
    timestamp: Option<DateTime<Utc>>,
    call_id: &str,
    patch: &str,
) {
    lines.push(RolloutLine {
        timestamp,
        item_type: "response_item".into(),
        payload: json!({
            "type": "custom_tool_call",
            "status": "completed",
            "call_id": call_id,
            "name": "apply_patch",
            "input": patch,
        }),
    });
}

fn build_add_patch(file_path: &str, content: &str) -> String {
    let mut out = vec![
        "*** Begin Patch".to_string(),
        format!("*** Add File: {file_path}"),
    ];
    out.extend(content.lines().map(|l| format!("+{l}")));
    out.push("*** End Patch".to_string());
    out.join("\n")
}

fn build_update_patch(file_path: &str, edits: &[EditOp]) -> String {
    let mut out = vec![
        "*** Begin Patch".to_string(),
        format!("*** Update File: {file_path}"),
    ];
    for op in edits {
        out.push("@@".to_string());
        out.extend(op.old_string.lines().map(|l| format!("-{l}")));
        out.extend(op.new_string.lines().map(|l| format!("+{l}")));
    }
    out.push("*** End Patch".to_string());
    out.join("\n")
}

fn sanitize_openai_tool_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        "tool".to_string()
    } else {
        safe
    }
}

fn extract_meta(lines: &[RolloutLine]) -> Meta {
    let mut id = String::new();
    let mut cwd = None;
    let mut git_branch = None;
    let mut cli_version = None;
    let mut model = None;
    let mut timestamp = None;
    let mut first_user_prompt = None;

    for line in lines {
        if timestamp.is_none() && line.timestamp.is_some() {
            timestamp = line.timestamp;
        }
        match line.item_type.as_str() {
            "session_meta" => {
                if id.is_empty()
                    && let Some(s) = line.payload.get("id").and_then(Value::as_str)
                {
                    id = s.to_string();
                }
                if let Some(ts) = line.payload.get("timestamp").and_then(parse_timestamp) {
                    timestamp = Some(ts);
                }
                if cwd.is_none() {
                    cwd = line
                        .payload
                        .get("cwd")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
                if cli_version.is_none() {
                    cli_version = line
                        .payload
                        .get("cli_version")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
                if git_branch.is_none() {
                    git_branch = line
                        .payload
                        .get("git")
                        .and_then(|g| g.get("branch"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
            }
            "turn_context" if model.is_none() => {
                model = line
                    .payload
                    .get("model")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
            "response_item" if first_user_prompt.is_none() => {
                if line.payload.get("type").and_then(Value::as_str) == Some("message")
                    && line.payload.get("role").and_then(Value::as_str) == Some("user")
                    && let Some(msg) =
                        parse_codex_message(&line.payload, DateTime::UNIX_EPOCH, None)
                {
                    for block in msg.content {
                        if let Block::Text { text } = block {
                            first_user_prompt = text
                                .lines()
                                .map(str::trim)
                                .find(|l| !l.is_empty())
                                .map(|l| l.chars().take(72).collect::<String>());
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    Meta {
        id,
        source_harness: Some(HarnessId::Codex),
        timestamp: timestamp.unwrap_or(DateTime::UNIX_EPOCH),
        cwd,
        git_branch,
        title: first_user_prompt,
        model,
        cli_version,
    }
}

fn parse_codex_message(
    payload: &Value,
    timestamp: DateTime<Utc>,
    model: Option<&str>,
) -> Option<Message> {
    let role = match payload.get("role").and_then(Value::as_str)? {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        _ => return None,
    };

    let mut blocks = Vec::new();
    if let Some(arr) = payload.get("content").and_then(Value::as_array) {
        for item in arr {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
            match kind {
                "input_text" | "output_text" | "text" => {
                    if let Some(text) = item.get("text").and_then(Value::as_str)
                        && !is_codex_scaffolding(text)
                        && !text.trim().is_empty()
                    {
                        blocks.push(Block::Text {
                            text: text.to_string(),
                        });
                    }
                }
                "input_image" => {
                    if let Some(url) = item.get("image_url").and_then(Value::as_str)
                        && let Some((media_type, data)) = parse_data_url(url)
                    {
                        blocks.push(Block::Image { media_type, data });
                    }
                }
                _ => {}
            }
        }
    }

    if blocks.is_empty() {
        return None;
    }

    Some(Message {
        role,
        content: blocks,
        timestamp,
        model: (role == Role::Assistant)
            .then(|| model.map(ToOwned::to_owned))
            .flatten(),
        stop_reason: None,
    })
}

fn is_codex_scaffolding(text: &str) -> bool {
    let t = text.trim();
    t.starts_with("<environment_context>")
        || t.starts_with("<permissions instructions>")
        || t.starts_with("<INSTRUCTIONS>")
        || t.starts_with("# AGENTS.md instructions")
}

fn parse_codex_reasoning(payload: &Value) -> Option<String> {
    let summary = payload.get("summary").and_then(Value::as_array)?;
    let parts: Vec<&str> = summary
        .iter()
        .filter_map(|s| s.get("text").and_then(Value::as_str))
        .filter(|t| !t.trim().is_empty())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn parse_function_arguments(args: Option<&Value>) -> Value {
    let Some(val) = args else {
        return Value::Null;
    };
    if let Some(s) = val.as_str() {
        serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::String(s.to_string()))
    } else {
        val.clone()
    }
}

fn extract_codex_output(output: Option<&Value>) -> ToolOutput {
    let Some(val) = output else {
        return ToolOutput::Text(String::new());
    };
    if let Some(s) = val.as_str() {
        return ToolOutput::Text(s.to_string());
    }
    if let Some(arr) = val.as_array()
        && let Some(joined) = join_codex_text_parts(arr)
    {
        return ToolOutput::Text(joined);
    }
    ToolOutput::Json(val.clone())
}

fn parse_custom_tool_output(output: Option<&Value>) -> (ToolOutput, bool) {
    let Some(val) = output else {
        return (ToolOutput::Text(String::new()), false);
    };
    if let Some(s) = val.as_str() {
        if let Ok(parsed) = serde_json::from_str::<Value>(s) {
            let exit_code = parsed
                .get("metadata")
                .and_then(|m| m.get("exit_code"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let out_text = parsed
                .get("output")
                .and_then(Value::as_str)
                .map_or_else(|| s.to_string(), ToOwned::to_owned);
            return (ToolOutput::Text(out_text), exit_code != 0);
        }
        return (ToolOutput::Text(s.to_string()), false);
    }
    if let Some(arr) = val.as_array()
        && let Some(joined) = join_codex_text_parts(arr)
    {
        let trimmed = joined.trim_start();
        let is_error = trimmed.starts_with("Script failed") || trimmed.starts_with("Error:");
        return (ToolOutput::Text(joined), is_error);
    }
    (ToolOutput::Json(val.clone()), false)
}

fn join_codex_text_parts(arr: &[Value]) -> Option<String> {
    let mut joined = String::new();
    let mut any = false;
    for item in arr {
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            if any && !joined.ends_with('\n') {
                joined.push('\n');
            }
            joined.push_str(text);
            any = true;
        }
    }
    any.then_some(joined)
}

/// Parses Codex JS code-mode `custom_tool_call` (`name == "exec"`) snippets.
#[must_use]
pub fn parse_codex_exec_js(script: &str) -> Tool {
    let calls = extract_js_tool_invocations(script);
    if calls.len() == 1 {
        let (tool_name, paren_idx) = calls[0];
        let rest = &script[paren_idx + 1..];
        if tool_name == "exec_command"
            && let Some(obj_slice) = extract_balanced_json_object(rest)
            && let Ok(val) = serde_json::from_str::<Value>(obj_slice)
        {
            return normalize_tool("exec_command", val);
        }
        if tool_name == "apply_patch"
            && let Some(patch) = extract_js_string_arg(rest)
            && patch.contains("*** Begin Patch")
            && patch.contains("*** End Patch")
        {
            return parse_apply_patch(&patch);
        }
    }

    if calls.iter().any(|(name, _)| is_core_exec_tool(name)) {
        return Tool::Bash {
            command: script.to_string(),
            workdir: None,
        };
    }

    Tool::Other {
        name: "exec".to_string(),
        input: Value::String(script.to_string()),
    }
}

fn is_core_exec_tool(name: &str) -> bool {
    matches!(name, "exec_command" | "apply_patch" | "write_stdin")
}

fn extract_js_tool_invocations(script: &str) -> Vec<(&str, usize)> {
    const PREFIX: &str = "tools.";
    let mut out = Vec::new();
    let mut search_from = 0usize;

    while let Some(rel) = script[search_from..].find(PREFIX) {
        let start = search_from + rel;
        let prev_ok = start == 0
            || script[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');

        let name_start = start + PREFIX.len();
        let mut name_end = name_start;
        for (off, ch) in script[name_start..].char_indices() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                name_end = name_start + off + ch.len_utf8();
            } else {
                break;
            }
        }

        if prev_ok && name_end > name_start {
            let after_name = &script[name_end..];
            let ws_len = after_name
                .char_indices()
                .find(|(_, c)| !c.is_ascii_whitespace())
                .map_or(after_name.len(), |(off, _)| off);
            let paren_idx = name_end + ws_len;
            if script[paren_idx..].starts_with('(') {
                out.push((&script[name_start..name_end], paren_idx));
            }
        }

        search_from = name_end.max(start + PREFIX.len());
    }

    out
}

fn extract_balanced_json_object(input: &str) -> Option<&str> {
    let start_rel = input.find('{')?;
    let slice = &input[start_rel..];
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;

    for (idx, ch) in slice.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&slice[..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_js_string_arg(input: &str) -> Option<String> {
    let trimmed = input.trim_start();
    let quote = trimmed.chars().next()?;
    match quote {
        '"' => {
            let mut escape = false;
            let mut end_idx = None;
            for (idx, ch) in trimmed.char_indices().skip(1) {
                if escape {
                    escape = false;
                } else if ch == '\\' {
                    escape = true;
                } else if ch == '"' {
                    end_idx = Some(idx);
                    break;
                }
            }
            let end = end_idx?;
            serde_json::from_str::<String>(&trimmed[..=end]).ok()
        }
        '`' => {
            let mut out = String::new();
            let mut escape = false;
            for ch in trimmed[1..].chars() {
                if escape {
                    match ch {
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        other => out.push(other),
                    }
                    escape = false;
                } else if ch == '\\' {
                    escape = true;
                } else if ch == '`' {
                    return Some(out);
                } else {
                    out.push(ch);
                }
            }
            None
        }
        _ => None,
    }
}

/// Parses Codex's `apply_patch` freeform patch payload into a core edit [`Tool`].
#[must_use]
pub fn parse_apply_patch(patch: &str) -> Tool {
    let mut files = Vec::new();
    let mut add_count = 0usize;
    let mut update_count = 0usize;
    let mut delete_count = 0usize;

    for line in patch.lines() {
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            add_count += 1;
            files.push(path.trim().to_string());
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            update_count += 1;
            files.push(path.trim().to_string());
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            delete_count += 1;
            files.push(path.trim().to_string());
        }
    }

    if add_count == 1 && update_count == 0 && delete_count == 0 {
        let mut content_lines = Vec::new();
        let mut in_body = false;
        for line in patch.lines() {
            if line.starts_with("*** Add File: ") {
                in_body = true;
                continue;
            }
            if line.starts_with("*** End Patch") {
                break;
            }
            if in_body && let Some(stripped) = line.strip_prefix('+') {
                content_lines.push(stripped);
            }
        }
        if let Some(file_path) = files.first().cloned() {
            return Tool::Write {
                file_path,
                content: content_lines.join("\n"),
            };
        }
    }

    if update_count == 1 && add_count == 0 && delete_count == 0 {
        let hunk_headers = patch.lines().filter(|l| l.starts_with("@@")).count();
        if hunk_headers <= 1 {
            let mut old_lines = Vec::new();
            let mut new_lines = Vec::new();
            let mut in_body = false;
            for line in patch.lines() {
                if line.starts_with("*** Update File: ") {
                    in_body = true;
                    continue;
                }
                if line.starts_with("*** End Patch") || line.starts_with("*** Move to:") {
                    break;
                }
                if !in_body || line.starts_with("@@") {
                    continue;
                }
                if let Some(rest) = line.strip_prefix('-') {
                    old_lines.push(rest);
                } else if let Some(rest) = line.strip_prefix('+') {
                    new_lines.push(rest);
                } else if let Some(rest) = line.strip_prefix(' ') {
                    old_lines.push(rest);
                    new_lines.push(rest);
                }
            }
            if let Some(file_path) = files.first().cloned()
                && (!old_lines.is_empty() || !new_lines.is_empty())
            {
                return Tool::Edit {
                    file_path,
                    old_string: old_lines.join("\n"),
                    new_string: new_lines.join("\n"),
                    replace_all: false,
                };
            }
        }
    }

    Tool::Patch {
        patch: patch.to_string(),
        files,
    }
}

/// Local store for Codex CLI rollouts (`~/.codex/sessions`).
#[derive(Debug, Clone)]
pub struct CodexStore {
    sessions_dir: PathBuf,
    archived_dir: Option<PathBuf>,
    session_index_path: Option<PathBuf>,
    state_db_path: Option<PathBuf>,
}

impl CodexStore {
    #[must_use]
    pub fn new(sessions_dir: impl Into<PathBuf>) -> Self {
        Self {
            sessions_dir: sessions_dir.into(),
            archived_dir: None,
            session_index_path: None,
            state_db_path: None,
        }
    }

    #[must_use]
    pub fn with_archived_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.archived_dir = Some(dir.into());
        self
    }

    #[must_use]
    pub fn with_session_index(mut self, index_path: impl Into<PathBuf>) -> Self {
        self.session_index_path = Some(index_path.into());
        self
    }

    #[must_use]
    pub fn with_state_db(mut self, db_path: impl Into<PathBuf>) -> Self {
        self.state_db_path = Some(db_path.into());
        self
    }

    /// Resolves `$CODEX_HOME/sessions` or `~/.codex/sessions`, plus sibling
    /// `archived_sessions`, `session_index.jsonl`, and `state_5.sqlite`.
    #[must_use]
    pub fn default_root() -> Option<Self> {
        let base = if let Some(home) = std::env::var_os("CODEX_HOME").filter(|s| !s.is_empty()) {
            PathBuf::from(home)
        } else {
            home_dir()?.join(".codex")
        };
        Some(
            Self::new(base.join("sessions"))
                .with_archived_dir(base.join("archived_sessions"))
                .with_session_index(base.join("session_index.jsonl"))
                .with_state_db(base.join("state_5.sqlite")),
        )
    }

    fn read_title_index(&self) -> HashMap<String, String> {
        let mut map = HashMap::new();
        if let Some(index_path) = &self.session_index_path
            && let Ok(file) = File::open(index_path)
        {
            for line in BufReader::new(file)
                .lines()
                .map_while(std::result::Result::ok)
            {
                let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                if let (Some(id), Some(name)) = (
                    val.get("id").and_then(Value::as_str),
                    val.get("thread_name").and_then(Value::as_str),
                ) && !name.trim().is_empty()
                {
                    map.insert(id.to_string(), name.trim().to_string());
                }
            }
        }

        if let Some(db_path) = &self.state_db_path
            && db_path.exists()
            && let Ok(conn) = Connection::open_with_flags(
                db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
        {
            let _ = conn.busy_timeout(Duration::from_secs(2));
            if let Ok(mut stmt) = conn
                .prepare("SELECT id, title FROM threads WHERE title IS NOT NULL AND title != ''")
                && let Ok(rows) = stmt.query_map([], |row| {
                    let id: String = row.get(0)?;
                    let title: String = row.get(1)?;
                    Ok((id, title))
                })
            {
                for row in rows.flatten() {
                    let trimmed = row.1.trim();
                    if !trimmed.is_empty() {
                        map.entry(row.0).or_insert_with(|| trimmed.to_string());
                    }
                }
            }
        }
        map
    }

    fn register_in_state_db(&self, id: &str, path: &Path, meta: &Meta) {
        let Some(db_path) = &self.state_db_path else {
            return;
        };
        if !db_path.exists() {
            return;
        }
        let Ok(conn) = Connection::open(db_path) else {
            return;
        };
        let _ = conn.busy_timeout(Duration::from_secs(5));

        let Ok(mut pragma_stmt) = conn.prepare("PRAGMA table_info(threads)") else {
            return;
        };
        let Ok(col_rows) = pragma_stmt.query_map([], |row| row.get::<_, String>(1)) else {
            return;
        };
        let cols: HashSet<String> = col_rows.flatten().collect();
        if !cols.contains("id") || !cols.contains("rollout_path") {
            return;
        }

        let cwd = meta.cwd.as_deref().unwrap_or("");
        let sandbox_policy = (!cwd.is_empty())
            .then(|| {
                conn.query_row(
                    "SELECT sandbox_policy FROM threads WHERE cwd = ?1 AND sandbox_policy != '' ORDER BY updated_at DESC LIMIT 1",
                    [cwd],
                    |row| row.get::<_, String>(0),
                )
                .ok()
            })
            .flatten()
            .unwrap_or_else(|| default_codex_sandbox_policy(cwd));

        let (col_names, vals) = build_state_db_row(&cols, id, path, meta, sandbox_policy);
        let placeholders: Vec<String> = (1..=col_names.len()).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "INSERT OR IGNORE INTO threads ({}) VALUES ({})",
            col_names.join(", "),
            placeholders.join(", ")
        );
        let _ = conn.execute(&sql, rusqlite::params_from_iter(vals));
    }

    /// Removes the Codex rollout file and deletes any matching `threads` row in `state_5.sqlite`.
    pub fn delete_session(path: &Path, id: &str) -> Result<()> {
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
        if let Some(store) = Self::default_root()
            && let Some(db_path) = &store.state_db_path
            && db_path.exists()
            && let Ok(conn) = Connection::open(db_path)
        {
            let _ = conn.busy_timeout(Duration::from_secs(5));
            let _ = conn.execute("DELETE FROM threads WHERE id = ?1", [id]);
        }
        Ok(())
    }

    fn append_title_index(&self, id: &str, title: Option<&str>) {
        let (Some(index_path), Some(thread_name)) = (
            &self.session_index_path,
            title.filter(|t| !t.trim().is_empty()),
        ) else {
            return;
        };
        let entry = json!({
            "id": id,
            "thread_name": thread_name,
            "updated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true),
        });
        if let Ok(line) = serde_json::to_string(&entry)
            && let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(index_path)
        {
            let _ = writeln!(file, "{line}");
        }
    }

    fn read_text(path: &Path) -> Result<String> {
        if is_zst_rollout(path) {
            let file = File::open(path).map_err(|source| Error::Io {
                path: path.to_path_buf(),
                source,
            })?;
            let mut decoder =
                zstd::stream::read::Decoder::new(file).map_err(|source| Error::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            let mut out = String::new();
            decoder
                .read_to_string(&mut out)
                .map_err(|source| Error::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            Ok(out)
        } else {
            std::fs::read_to_string(path).map_err(|source| Error::Io {
                path: path.to_path_buf(),
                source,
            })
        }
    }

    fn scan_meta(path: &Path, titles: &HashMap<String, String>) -> Option<Meta> {
        const SCAN_LINES: usize = 24;
        let file = File::open(path).ok()?;
        let lines: Vec<String> = if is_zst_rollout(path) {
            let decoder = zstd::stream::read::Decoder::new(file).ok()?;
            BufReader::new(decoder)
                .lines()
                .take(SCAN_LINES)
                .flatten()
                .collect()
        } else {
            BufReader::new(file)
                .lines()
                .take(SCAN_LINES)
                .flatten()
                .collect()
        };
        let lines_read = lines.len();

        let mut parsed = Vec::new();
        for line in lines {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if let Some(rec) = RolloutLine::from_value(&val) {
                parsed.push(rec);
            }
        }
        // A rollout that ends after `session_meta` / `turn_context` was never used.
        let has_turn = parsed
            .iter()
            .any(|r| matches!(r.item_type.as_str(), "response_item" | "event_msg"));
        if !has_turn && lines_read < SCAN_LINES {
            return None;
        }
        let mut meta = extract_meta(&parsed);
        if meta.id.is_empty() {
            return None;
        }
        if let Some(indexed_title) = titles.get(&meta.id) {
            meta.title = Some(indexed_title.clone());
        }
        Some(meta)
    }
}

fn is_rollout_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let is_plain = Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"));
    name.starts_with("rollout-") && (is_plain || name.ends_with(".jsonl.zst"))
}

fn is_zst_rollout(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".jsonl.zst"))
}

impl SessionReader for CodexStore {
    type H = Codex;
    type Ref = PathBuf;

    fn discover(&self) -> Result<Vec<Discovered<Self::Ref>>> {
        let mut files = Vec::new();
        if self.sessions_dir.exists() {
            walk_files(&self.sessions_dir, &[], &mut files);
        }
        if let Some(archived) = &self.archived_dir
            && archived.exists()
        {
            walk_files(archived, &[], &mut files);
        }

        let plain_set: HashSet<PathBuf> = files
            .iter()
            .filter(|p| is_rollout_file(p) && !is_zst_rollout(p))
            .cloned()
            .collect();

        let titles = self.read_title_index();
        let mut out = Vec::new();
        for path in files {
            if !is_rollout_file(&path) {
                continue;
            }
            if is_zst_rollout(&path) {
                let plain_sibling = path.with_extension("");
                if plain_set.contains(&plain_sibling) {
                    continue;
                }
            }
            if let Some(meta) = Self::scan_meta(&path, &titles) {
                out.push(Discovered {
                    harness: HarnessId::Codex,
                    meta,
                    updated_at: file_mtime(&path),
                    reference: path,
                });
            }
        }
        Ok(out)
    }

    fn load(&self, reference: &Self::Ref) -> Result<Transcript<Codex>> {
        let text = Self::read_text(reference)?;
        let mut transcript = Codex::from_text(&text)?;
        let titles = self.read_title_index();
        if let Some(indexed_title) = titles.get(&transcript.meta.id) {
            transcript.meta.title = Some(indexed_title.clone());
        }
        Ok(transcript)
    }
}

impl SessionWriter for CodexStore {
    type H = Codex;
    type Ref = PathBuf;

    fn save(&self, transcript: &Transcript<Codex>) -> Result<Saved<Self::Ref>> {
        let id = if Uuid::parse_str(&transcript.meta.id).is_ok() {
            transcript.meta.id.clone()
        } else {
            Uuid::new_v4().to_string()
        };

        let ts = Utc::now();
        let dated_dir = self
            .sessions_dir
            .join(format!("{:04}", ts.year()))
            .join(format!("{:02}", ts.month()))
            .join(format!("{:02}", ts.day()));
        let compact_ts = ts.format("%Y-%m-%dT%H-%M-%S");
        let path = dated_dir.join(format!("rollout-{compact_ts}-{id}.jsonl"));

        let text = Codex::to_text(transcript)?;
        atomic_write(&path, text.as_bytes())?;
        self.append_title_index(&id, transcript.meta.title.as_deref());
        self.register_in_state_db(&id, &path, &transcript.meta);

        Ok(Saved {
            id,
            reference: path,
        })
    }

    fn save_common(&self, common: &Transcript<Common>) -> Result<Saved<Self::Ref>> {
        let mut fresh = common.clone();
        fresh.meta.id = Uuid::new_v4().to_string();
        let native = Codex::from_common(&fresh)?;
        self.save(&native)
    }
}

fn build_state_db_row(
    cols: &HashSet<String>,
    id: &str,
    path: &Path,
    meta: &Meta,
    sandbox_policy: String,
) -> (Vec<&'static str>, Vec<rusqlite::types::Value>) {
    let cwd = meta.cwd.as_deref().unwrap_or("");
    let title = meta.title.as_deref().unwrap_or("");
    let now = Utc::now();
    let now_secs = now.timestamp();
    let now_millis = now.timestamp_millis();
    let created_secs = meta.timestamp.timestamp();
    let created_millis = meta.timestamp.timestamp_millis();

    let mut col_names: Vec<&'static str> = Vec::new();
    let mut vals: Vec<rusqlite::types::Value> = Vec::new();

    push_col(cols, &mut col_names, &mut vals, "id", id.to_string());
    push_col(
        cols,
        &mut col_names,
        &mut vals,
        "rollout_path",
        path.to_string_lossy().into_owned(),
    );
    push_col(cols, &mut col_names, &mut vals, "created_at", created_secs);
    push_col(cols, &mut col_names, &mut vals, "updated_at", now_secs);
    push_col(
        cols,
        &mut col_names,
        &mut vals,
        "created_at_ms",
        created_millis,
    );
    push_col(cols, &mut col_names, &mut vals, "updated_at_ms", now_millis);
    push_col(cols, &mut col_names, &mut vals, "recency_at", now_secs);
    push_col(cols, &mut col_names, &mut vals, "recency_at_ms", now_millis);
    push_col(cols, &mut col_names, &mut vals, "source", "cli".to_string());
    push_col(
        cols,
        &mut col_names,
        &mut vals,
        "model_provider",
        "openai".to_string(),
    );
    push_col(cols, &mut col_names, &mut vals, "cwd", cwd.to_string());
    push_col(cols, &mut col_names, &mut vals, "title", title.to_string());
    push_col(
        cols,
        &mut col_names,
        &mut vals,
        "first_user_message",
        title.to_string(),
    );
    push_col(
        cols,
        &mut col_names,
        &mut vals,
        "sandbox_policy",
        sandbox_policy,
    );
    push_col(
        cols,
        &mut col_names,
        &mut vals,
        "approval_mode",
        "on-request".to_string(),
    );
    push_col(
        cols,
        &mut col_names,
        &mut vals,
        "history_mode",
        "legacy".to_string(),
    );
    push_col(cols, &mut col_names, &mut vals, "has_user_event", 1i64);
    push_col(
        cols,
        &mut col_names,
        &mut vals,
        "originator",
        "codex_cli_rs".to_string(),
    );
    push_col(
        cols,
        &mut col_names,
        &mut vals,
        "cli_version",
        meta.cli_version.as_deref().unwrap_or("").to_string(),
    );
    if let Some(branch) = &meta.git_branch {
        push_col(
            cols,
            &mut col_names,
            &mut vals,
            "git_branch",
            branch.clone(),
        );
    }
    if let Some(model) = &meta.model {
        push_col(cols, &mut col_names, &mut vals, "model", model.clone());
    }

    (col_names, vals)
}

fn push_col<V: Into<rusqlite::types::Value>>(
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

fn default_codex_sandbox_policy(cwd: &str) -> String {
    if cwd.is_empty() {
        return json!({ "type": "disabled" }).to_string();
    }
    json!({
        "type": "managed",
        "file_system": {
            "type": "restricted",
            "entries": [
                { "path": { "type": "special", "value": { "kind": "root" } }, "access": "read" },
                { "path": { "type": "path", "path": cwd }, "access": "write" },
                { "path": { "type": "special", "value": { "kind": "slash_tmp" } }, "access": "write" },
                { "path": { "type": "special", "value": { "kind": "tmpdir" } }, "access": "write" },
            ]
        },
        "network": "restricted"
    })
    .to_string()
}
