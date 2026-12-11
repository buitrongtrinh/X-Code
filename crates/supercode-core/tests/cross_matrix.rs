#![allow(clippy::unwrap_used, clippy::too_many_lines)]

use serde_json::json;
use supercode_core::harness::antigravity::{Antigravity, AntigravityStore};
use supercode_core::harness::claude_code::{ClaudeCode, ClaudeStore};
use supercode_core::harness::codex::{Codex, CodexStore};
use supercode_core::harness::command_code::{CommandCode, CommandCodeStore};
use supercode_core::harness::opencode::{OpenCode, OpenCodeStore};
use supercode_core::{
    Block, Common, FromCommon, HandoffPolicy, HarnessId, Message, Meta, Role, SessionReader,
    SessionWriter, StopReason, TextSerializer, Tool, ToolOutput, Transcript, parse_for_handoff,
};
use tempfile::tempdir;

fn rich_source_transcript() -> Transcript<Common> {
    let ts = chrono::DateTime::parse_from_rfc3339("2026-09-01T10:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);

    Transcript::new(
        Meta {
            id: "01955b2a-1111-7822-a9fb-123456789abc".into(),
            source_harness: Some(HarnessId::ClaudeCode),
            timestamp: ts,
            cwd: Some("/repo/superresume".into()),
            git_branch: Some("main".into()),
            title: Some("Cross-agent auth refactor".into()),
            model: Some("claude-sonnet-4-6".into()),
            cli_version: Some("1.0.0".into()),
        },
        vec![
            Message {
                role: Role::User,
                content: vec![Block::Text {
                    text: "Refactor token validator and run cargo test".into(),
                }],
                timestamp: ts,
                model: None,
                stop_reason: None,
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    Block::Thinking {
                        text: "private thinking must not leak".into(),
                    },
                    Block::ToolUse {
                        id: "call_mcp_1".into(),
                        tool: Tool::Other {
                            name: "mcp__sentry__fetch_event".into(),
                            input: json!({"event_id": "999"}),
                        },
                    },
                ],
                timestamp: ts,
                model: Some("claude-sonnet-4-6".into()),
                stop_reason: Some(StopReason::ToolUse),
            },
            Message {
                role: Role::User,
                content: vec![Block::ToolResult {
                    tool_use_id: "call_mcp_1".into(),
                    content: ToolOutput::Text("sentry payload".into()),
                    is_error: false,
                }],
                timestamp: ts,
                model: None,
                stop_reason: None,
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    Block::Text {
                        text: "Updating validator and running tests.".into(),
                    },
                    Block::ToolUse {
                        id: "call_write_1".into(),
                        tool: Tool::Write {
                            file_path: "src/token.rs".into(),
                            content: "pub fn valid() -> bool {\n    true\n}".into(),
                        },
                    },
                    Block::ToolUse {
                        id: "call_edit_1".into(),
                        tool: Tool::Edit {
                            file_path: "src/lib.rs".into(),
                            old_string: "mod old;".into(),
                            new_string: "pub mod token;".into(),
                            replace_all: false,
                        },
                    },
                    Block::ToolUse {
                        id: "call_bash_1".into(),
                        tool: Tool::Bash {
                            command: "cargo test".into(),
                            workdir: Some("/repo/superresume".into()),
                        },
                    },
                ],
                timestamp: ts,
                model: Some("claude-sonnet-4-6".into()),
                stop_reason: Some(StopReason::ToolUse),
            },
            Message {
                role: Role::User,
                content: vec![
                    Block::ToolResult {
                        tool_use_id: "call_write_1".into(),
                        content: ToolOutput::Text("wrote src/token.rs".into()),
                        is_error: false,
                    },
                    Block::ToolResult {
                        tool_use_id: "call_edit_1".into(),
                        content: ToolOutput::Text("edited src/lib.rs".into()),
                        is_error: false,
                    },
                    Block::ToolResult {
                        tool_use_id: "call_bash_1".into(),
                        content: ToolOutput::Text("test result: ok. 12 passed".into()),
                        is_error: false,
                    },
                ],
                timestamp: ts,
                model: None,
                stop_reason: None,
            },
            Message {
                role: Role::Assistant,
                content: vec![Block::Text {
                    text: "All 12 tests pass.".into(),
                }],
                timestamp: ts,
                model: Some("claude-sonnet-4-6".into()),
                stop_reason: Some(StopReason::EndTurn),
            },
        ],
    )
}

fn serialize_for(harness: HarnessId, common: &Transcript<Common>) -> String {
    match harness {
        HarnessId::ClaudeCode => {
            let native = ClaudeCode::from_common(common).unwrap();
            ClaudeCode::to_text(&native).unwrap()
        }
        HarnessId::Codex => {
            let native = Codex::from_common(common).unwrap();
            Codex::to_text(&native).unwrap()
        }
        HarnessId::OpenCode => {
            let native = OpenCode::from_common(common).unwrap();
            OpenCode::to_text(&native).unwrap()
        }
        HarnessId::CommandCode => {
            let native = CommandCode::from_common(common).unwrap();
            CommandCode::to_text(&native).unwrap()
        }
        HarnessId::Antigravity => {
            let native = Antigravity::from_common(common).unwrap();
            Antigravity::to_text(&native).unwrap()
        }
    }
}

fn parse_handoff_from(harness: HarnessId, text: &str) -> Transcript<Common> {
    let policy = HandoffPolicy::clean_handoff();
    match harness {
        HarnessId::ClaudeCode => parse_for_handoff::<ClaudeCode>(text, &policy).unwrap(),
        HarnessId::Codex => parse_for_handoff::<Codex>(text, &policy).unwrap(),
        HarnessId::OpenCode => parse_for_handoff::<OpenCode>(text, &policy).unwrap(),
        HarnessId::CommandCode => parse_for_handoff::<CommandCode>(text, &policy).unwrap(),
        HarnessId::Antigravity => parse_for_handoff::<Antigravity>(text, &policy).unwrap(),
    }
}

fn assert_clean_semantics(t: &Transcript<Common>, pair_label: &str) {
    let json_dump = serde_json::to_string(&t.body).unwrap();
    assert!(
        !json_dump.contains("private thinking must not leak"),
        "{pair_label}: thinking leaked"
    );
    assert!(
        !json_dump.contains("mcp__sentry__fetch_event"),
        "{pair_label}: MCP tool leaked"
    );
    assert!(
        json_dump.contains("Refactor token validator and run cargo test"),
        "{pair_label}: user prompt missing"
    );
    assert!(
        json_dump.contains("All 12 tests pass."),
        "{pair_label}: final assistant reply missing"
    );

    let mut saw_write = false;
    let mut saw_edit = false;
    let mut saw_bash = false;

    for msg in &t.body {
        for block in &msg.content {
            if let Block::ToolUse { tool, .. } = block {
                match tool {
                    Tool::Write { file_path, .. } if file_path == "src/token.rs" => {
                        saw_write = true;
                    }
                    Tool::Edit { file_path, .. } if file_path == "src/lib.rs" => {
                        saw_edit = true;
                    }
                    Tool::Bash { command, .. } if command == "cargo test" => {
                        saw_bash = true;
                    }
                    _ => {}
                }
            }
        }
    }

    assert!(saw_write, "{pair_label}: Write tool lost");
    assert!(saw_edit, "{pair_label}: Edit tool lost");
    assert!(saw_bash, "{pair_label}: Bash tool lost");

    // Roles must strictly alternate User -> Assistant -> ...
    for window in t.body.windows(2) {
        assert_ne!(
            window[0].role, window[1].role,
            "{pair_label}: adjacent turns share role {:?}",
            window[0].role
        );
    }
}

#[test]
fn full_4x4_cross_agent_conversion_matrix_preserves_clean_handoff() {
    let raw_source = rich_source_transcript();

    // Seed each of the 4 harnesses with the raw source (including thinking + MCP),
    // then convert every source -> every target (16 pairs) via Clean Handoff!
    for src in HarnessId::ALL {
        let src_wire = serialize_for(src, &raw_source);
        let handoff_ir = parse_handoff_from(src, &src_wire);

        for dst in HarnessId::ALL {
            let label = format!("{src} -> {dst}");
            let dst_wire = serialize_for(dst, &handoff_ir);
            let reloaded = parse_handoff_from(dst, &dst_wire);
            assert_clean_semantics(&reloaded, &label);
        }
    }
}

#[test]
fn all_four_stores_save_non_destructively_and_rediscover_sessions() {
    let dir = tempdir().unwrap();
    let policy = HandoffPolicy::clean_handoff();
    let clean = supercode_core::handoff::apply(&rich_source_transcript(), &policy);
    let original_id = clean.meta.id.clone();

    // 1. ClaudeStore
    let claude_store = ClaudeStore::new(dir.path().join("claude"));
    let s1 = claude_store.save_common(&clean).unwrap();
    let s2 = claude_store.save_common(&clean).unwrap();
    assert_ne!(s1.id, original_id);
    assert_ne!(s1.id, s2.id, "every save must mint a distinct UUID");
    assert_eq!(claude_store.discover().unwrap().len(), 2);
    let loaded_claude = claude_store.load_common(&s1.reference).unwrap();
    assert_clean_semantics(
        &supercode_core::handoff::apply(&loaded_claude, &policy),
        "claude_store",
    );

    // 2. CodexStore (including session_index.jsonl title persistence)
    let codex_store = CodexStore::new(dir.path().join("codex/sessions"))
        .with_session_index(dir.path().join("codex/session_index.jsonl"));
    std::fs::create_dir_all(dir.path().join("codex")).unwrap();
    let c_saved = codex_store.save_common(&clean).unwrap();
    assert_ne!(c_saved.id, original_id);
    let codex_list = codex_store.discover().unwrap();
    assert_eq!(codex_list.len(), 1);
    assert_eq!(
        codex_list[0].meta.title.as_deref(),
        Some("Cross-agent auth refactor")
    );
    let loaded_codex = codex_store.load_common(&c_saved.reference).unwrap();
    assert_clean_semantics(
        &supercode_core::handoff::apply(&loaded_codex, &policy),
        "codex_store",
    );

    // 3. OpenCodeStore (hermetic SQLite write + read)
    let oc_store = OpenCodeStore::new(dir.path().join("opencode/opencode.db"));
    let oc_saved = oc_store.save_common(&clean).unwrap();
    assert!(oc_saved.id.starts_with("ses_"));
    let oc_list = oc_store.discover().unwrap();
    assert_eq!(oc_list.len(), 1);
    let loaded_oc = oc_store.load_common(&oc_saved.reference).unwrap();
    assert_clean_semantics(
        &supercode_core::handoff::apply(&loaded_oc, &policy),
        "opencode_store",
    );

    // 4. CommandCodeStore (V3 JSONL + .meta.json sidecar)
    let cmd_store = CommandCodeStore::new(dir.path().join("commandcode"));
    let cmd_saved = cmd_store.save_common(&clean).unwrap();
    assert_ne!(cmd_saved.id, original_id);
    let cmd_list = cmd_store.discover().unwrap();
    assert_eq!(cmd_list.len(), 1);
    assert_eq!(
        cmd_list[0].meta.title.as_deref(),
        Some("Cross-agent auth refactor")
    );
    let loaded_cmd = cmd_store.load_common(&cmd_saved.reference).unwrap();
    assert_clean_semantics(
        &supercode_core::handoff::apply(&loaded_cmd, &policy),
        "command_code_store",
    );

    // 5. AntigravityStore (native conversations/<id>.db + conversation_summaries.db + transcript.jsonl)
    let agy_store = AntigravityStore::new(dir.path().join("antigravity"));
    let agy_saved = agy_store.save_common(&clean).unwrap();
    assert_ne!(agy_saved.id, original_id);
    assert!(agy_saved.reference.is_file());
    assert_eq!(
        agy_saved.reference.extension().and_then(|e| e.to_str()),
        Some("db")
    );
    assert!(
        dir.path()
            .join("antigravity/conversation_summaries.db")
            .is_file()
    );
    let agy_list = agy_store.discover().unwrap();
    assert_eq!(agy_list.len(), 1);
    assert_eq!(
        agy_list[0].meta.title.as_deref(),
        Some("Cross-agent auth refactor")
    );
    let loaded_agy = agy_store.load_common(&agy_list[0].reference).unwrap();
    assert_clean_semantics(
        &supercode_core::handoff::apply(&loaded_agy, &policy),
        "antigravity_store",
    );
}

#[test]
fn command_code_parses_legacy_v2_entries_too() {
    let v2_jsonl = r#"
{"id":"e1","parentId":null,"sessionId":"v2-ses","timestamp":"2026-09-01T10:00:00Z","role":"user","content":[{"type":"text","text":"Check main.rs"}],"gitBranch":"dev","metadata":{"version":2}}
{"id":"e2","parentId":"e1","sessionId":"v2-ses","timestamp":"2026-09-01T10:00:02Z","role":"assistant","content":[{"type":"reasoning","text":"hidden"},{"type":"tool-call","toolCallId":"tc1","toolName":"Read","input":{"file_path":"src/main.rs"}}],"gitBranch":"dev","metadata":{"version":2}}
{"id":"e3","parentId":"e2","sessionId":"v2-ses","timestamp":"2026-09-01T10:00:03Z","role":"tool","content":[{"type":"tool-result","toolCallId":"tc1","toolName":"Read","output":{"type":"text","value":"fn main() {}"}}],"gitBranch":"dev","metadata":{"version":2}}
{"id":"e4","parentId":"e3","sessionId":"v2-ses","timestamp":"2026-09-01T10:00:05Z","role":"assistant","content":"Looks clean!","gitBranch":"dev","metadata":{"version":2}}
"#;

    let clean =
        parse_for_handoff::<CommandCode>(v2_jsonl, &HandoffPolicy::clean_handoff()).unwrap();
    assert_eq!(clean.meta.id, "v2-ses");
    assert_eq!(clean.meta.git_branch.as_deref(), Some("dev"));
    assert_eq!(clean.body.len(), 4);
    assert!(matches!(
        &clean.body[1].content[0],
        Block::ToolUse { tool: Tool::Read { file_path, .. }, .. } if file_path == "src/main.rs"
    ));
}
