#![allow(clippy::unwrap_used, clippy::too_many_lines)]

use std::io::Write;

use rusqlite::Connection;
use tempfile::tempdir;
use x_code_core::harness::claude_code::{ClaudeCode, ClaudeStore};
use x_code_core::harness::codex::{Codex, CodexStore, parse_apply_patch};
use x_code_core::harness::command_code::{CommandCode, CommandCodeStore};
use x_code_core::harness::opencode::{OpenCode, OpenCodeStore};
use x_code_core::{
    Block, HandoffPolicy, HarnessId, Role, SessionReader, SessionWriter as _, Tool,
    parse_for_handoff, parse_to_common,
};

#[test]
fn claude_code_parses_active_branch_and_applies_clean_handoff() {
    let jsonl = r#"
{"type":"summary","summary":"Old summary","leafUuid":"u5"}
{"type":"custom-title","customTitle":"Fix Auth Middleware"}
{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:00Z","cwd":"/repo/app","gitBranch":"main","version":"2.1.0","message":{"role":"user","content":"Fix login timeout bug"}}
{"type":"assistant","uuid":"u2","parentUuid":"u1","sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:05Z","message":{"role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"thinking","thinking":"Let me inspect linear first"},{"type":"tool_use","id":"toolu_mcp","name":"mcp__linear__get_issue","input":{"id":"ENG-9"}}],"stop_reason":"tool_use"}}
{"type":"user","uuid":"u3","parentUuid":"u2","sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:06Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_mcp","content":"Issue: timeout is 5s"}]}}
{"type":"assistant","uuid":"u_abandoned","parentUuid":"u3","sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:10Z","message":{"role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"ABANDONED BRANCH REPLY"}]}}
{"type":"assistant","uuid":"u4","parentUuid":"u3","sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:20Z","message":{"role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"Increasing timeout to 30s."},{"type":"tool_use","id":"toolu_edit","name":"Edit","input":{"file_path":"/repo/app/auth.rs","old_string":"5","new_string":"30"}}],"stop_reason":"tool_use"}}
{"type":"user","uuid":"u5","parentUuid":"u4","sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:22Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_edit","content":"Edited /repo/app/auth.rs"}]}}
{"type":"user","uuid":"u_compact","parentUuid":"u5","sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:25Z","isCompactSummary":true,"message":{"role":"user","content":"Compact summary should be skipped"}}
"#;

    let raw = parse_to_common::<ClaudeCode>(jsonl).unwrap();
    assert_eq!(raw.meta.id, "ses-claude-1");
    assert_eq!(raw.meta.source_harness, Some(HarnessId::ClaudeCode));
    assert_eq!(raw.meta.title.as_deref(), Some("Fix Auth Middleware"));
    assert_eq!(raw.meta.cwd.as_deref(), Some("/repo/app"));
    assert_eq!(raw.meta.git_branch.as_deref(), Some("main"));
    assert_eq!(raw.meta.model.as_deref(), Some("claude-sonnet-4-6"));

    // Abandoned rewind branch & compact summary must NOT appear in raw common messages.
    let all_text: String = raw
        .body
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!all_text.contains("ABANDONED BRANCH REPLY"));
    assert!(!all_text.contains("Compact summary should be skipped"));

    // Clean Handoff drops thinking & MCP tool pair, keeps user prompt + assistant reply + Edit pair.
    let clean = parse_for_handoff::<ClaudeCode>(jsonl, &HandoffPolicy::clean_handoff()).unwrap();
    assert_eq!(clean.body.len(), 3);
    assert_eq!(clean.body[0].role, Role::User);
    assert_eq!(clean.body[1].role, Role::Assistant);
    assert_eq!(clean.body[2].role, Role::User);

    assert!(
        clean
            .body
            .iter()
            .flat_map(|m| &m.content)
            .all(|b| !matches!(b, Block::Thinking { .. }))
    );
    assert!(
        clean
            .body
            .iter()
            .flat_map(|m| &m.content)
            .all(|b| !matches!(
                b,
                Block::ToolUse {
                    tool: Tool::Other { .. },
                    ..
                }
            ))
    );
    assert!(matches!(
        &clean.body[1].content[1],
        Block::ToolUse { id, tool: Tool::Edit { file_path, .. } }
            if id == "toolu_edit" && file_path == "/repo/app/auth.rs"
    ));

    // Store discovery skips subagents/ and tool-results/.
    let dir = tempdir().unwrap();
    let proj = dir.path().join("-repo-app");
    std::fs::create_dir_all(proj.join("ses-claude-1").join("subagents")).unwrap();
    std::fs::write(proj.join("ses-claude-1.jsonl"), jsonl).unwrap();
    std::fs::write(
        proj.join("ses-claude-1")
            .join("subagents")
            .join("sub.jsonl"),
        jsonl,
    )
    .unwrap();

    let store = ClaudeStore::new(dir.path());
    let discovered = store.discover().unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].meta.id, "ses-claude-1");
    let loaded = store.load_common(&discovered[0].reference).unwrap();
    assert_eq!(loaded.meta.id, "ses-claude-1");
}

#[test]
fn codex_parses_rollout_dedups_exec_parses_apply_patch_and_reads_zst() {
    let rollout = r#"
{"timestamp":"2026-08-10T13:00:00.000Z","type":"session_meta","payload":{"id":"codex-uuid-1","timestamp":"2026-08-10T13:00:00.000Z","cwd":"/repo/app","cli_version":"0.149.0","git":{"branch":"feat/resume"}}}
{"timestamp":"2026-08-10T13:00:01.000Z","type":"turn_context","payload":{"model":"gpt-5.4"}}
{"timestamp":"2026-08-10T13:00:02.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>ignored</environment_context>"}]}}
{"timestamp":"2026-08-10T13:00:03.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Run tests and update lib.rs"}]}}
{"timestamp":"2026-08-10T13:00:04.000Z","type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"private chain of thought"}]}}
{"timestamp":"2026-08-10T13:00:05.000Z","type":"response_item","payload":{"type":"function_call","name":"mcp__docs__search","arguments":"{\"q\":\"test\"}","call_id":"call_mcp"}}
{"timestamp":"2026-08-10T13:00:06.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_mcp","output":"doc hits"}}
{"timestamp":"2026-08-10T13:00:07.000Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":[\"bash\",\"-lc\",\"cargo test\"]}","call_id":"call_bash"}}
{"timestamp":"2026-08-10T13:00:08.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_bash","output":"mirror output"}}
{"timestamp":"2026-08-10T13:00:08.100Z","type":"event_msg","payload":{"type":"exec_command_end","call_id":"call_bash","aggregated_output":"1 failed","exit_code":1}}
{"timestamp":"2026-08-10T13:00:10.000Z","type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"call_patch","input":"*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-let x = 1;\n+let x = 2;\n*** End Patch"}}
{"timestamp":"2026-08-10T13:00:11.000Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call_patch","output":"{\"output\":\"Success\",\"metadata\":{\"exit_code\":0}}"}}
{"timestamp":"2026-08-10T13:00:12.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Updated x to 2."}]}}
"#;

    let clean = parse_for_handoff::<Codex>(rollout, &HandoffPolicy::clean_handoff()).unwrap();
    assert_eq!(clean.meta.id, "codex-uuid-1");
    assert_eq!(clean.meta.git_branch.as_deref(), Some("feat/resume"));
    assert_eq!(clean.meta.model.as_deref(), Some("gpt-5.4"));

    // Verify scaffolding, reasoning, and MCP call are stripped; Bash + Edit survive with deduplicated result.
    let bash_results: Vec<_> = clean
        .body
        .iter()
        .flat_map(|m| &m.content)
        .filter(
            |b| matches!(b, Block::ToolResult { tool_use_id, .. } if tool_use_id == "call_bash"),
        )
        .collect();
    assert_eq!(bash_results.len(), 1);
    assert!(matches!(
        bash_results[0],
        Block::ToolResult { is_error: true, .. }
    ));

    let has_edit = clean.body.iter().flat_map(|m| &m.content).any(|b| {
        matches!(
            b,
            Block::ToolUse {
                tool: Tool::Edit { file_path, old_string, new_string, .. },
                ..
            } if file_path == "src/lib.rs" && old_string == "let x = 1;" && new_string == "let x = 2;"
        )
    });
    assert!(has_edit);

    // Multi-file patch becomes Tool::Patch (still a core edit tool).
    let multi = parse_apply_patch(
        "*** Begin Patch\n*** Add File: a.rs\n+fn a() {}\n*** Delete File: b.rs\n*** End Patch",
    );
    assert!(multi.is_core_edit_or_exec());
    assert!(matches!(multi, Tool::Patch { files, .. } if files == vec!["a.rs", "b.rs"]));

    // Store reads compressed `.jsonl.zst` rollouts too.
    let dir = tempdir().unwrap();
    let day = dir.path().join("2026").join("08").join("10");
    std::fs::create_dir_all(&day).unwrap();
    let zst_path = day.join("rollout-2026-08-10T13-00-00-codex-uuid-1.jsonl.zst");
    let mut encoder =
        zstd::stream::write::Encoder::new(std::fs::File::create(&zst_path).unwrap(), 3).unwrap();
    encoder.write_all(rollout.as_bytes()).unwrap();
    encoder.finish().unwrap();

    let store = CodexStore::new(dir.path());
    let discovered = store.discover().unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].meta.id, "codex-uuid-1");
    let loaded = store.load_common(&discovered[0].reference).unwrap();
    assert_eq!(loaded.meta.id, "codex-uuid-1");
}

#[test]
fn opencode_reads_sqlite_respects_revert_and_applies_clean_handoff() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("opencode.db");
    let conn = Connection::open(&db_path).unwrap();

    conn.execute_batch(
        r"
        CREATE TABLE session (
            id TEXT PRIMARY KEY,
            directory TEXT,
            title TEXT,
            version TEXT,
            time_created INTEGER,
            time_updated INTEGER,
            time_archived INTEGER,
            model TEXT,
            revert TEXT
        );
        CREATE TABLE message (
            id TEXT PRIMARY KEY,
            session_id TEXT,
            time_created INTEGER,
            data TEXT
        );
        CREATE TABLE part (
            id TEXT PRIMARY KEY,
            message_id TEXT,
            session_id TEXT,
            data TEXT
        );
        ",
    )
    .unwrap();

    // Active session with revert cutting off msg_3.
    conn.execute(
        "INSERT INTO session VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8)",
        (
            "ses_oc_1",
            "/repo/app",
            "Refactor parser",
            "0.9.0",
            1_778_834_700_000_i64,
            1_778_834_705_000_i64,
            r#"{"modelID":"claude-sonnet-4-6"}"#,
            r#"{"messageID":"msg_3"}"#,
        ),
    )
    .unwrap();
    // Archived session (must be skipped by discover).
    conn.execute(
        "INSERT INTO session VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL)",
        (
            "ses_oc_archived",
            "/repo/app",
            "Old archived",
            "0.9.0",
            1_778_834_600_000_i64,
            1_778_834_600_000_i64,
            1_778_834_650_000_i64,
        ),
    )
    .unwrap();

    conn.execute(
        "INSERT INTO message VALUES ('msg_1', 'ses_oc_1', 1778834701000, ?1)",
        [r#"{"role":"user","time":{"created":1778834701000}}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p_1', 'msg_1', 'ses_oc_1', ?1)",
        [r#"{"type":"text","text":"Rename foo to bar"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p_2', 'msg_1', 'ses_oc_1', ?1)",
        [r#"{"type":"text","text":"injected system note","synthetic":true}"#],
    )
    .unwrap();

    conn.execute(
        "INSERT INTO message VALUES ('msg_2', 'ses_oc_1', 1778834702000, ?1)",
        [r#"{"role":"assistant","modelID":"claude-sonnet-4-6","finish":"stop","time":{"created":1778834702000}}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p_3', 'msg_2', 'ses_oc_1', ?1)",
        [r#"{"type":"reasoning","text":"thinking internally"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p_4', 'msg_2', 'ses_oc_1', ?1)",
        [r#"{"type":"tool","tool":"mcp_jira","callID":"c_mcp","state":{"status":"completed","input":{"k":1},"output":"jira"}}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p_5', 'msg_2', 'ses_oc_1', ?1)",
        [r#"{"type":"tool","tool":"edit","callID":"c_edit","state":{"status":"completed","input":{"filePath":"/repo/app/a.rs","oldString":"foo","newString":"bar"},"output":"ok"}}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p_6', 'msg_2', 'ses_oc_1', ?1)",
        [r#"{"type":"text","text":"Renamed foo to bar in a.rs."}"#],
    )
    .unwrap();

    // msg_3 is at the revert boundary and must be excluded.
    conn.execute(
        "INSERT INTO message VALUES ('msg_3', 'ses_oc_1', 1778834703000, ?1)",
        [r#"{"role":"user","time":{"created":1778834703000}}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p_7', 'msg_3', 'ses_oc_1', ?1)",
        [r#"{"type":"text","text":"REVERTED PROMPT"}"#],
    )
    .unwrap();
    drop(conn);

    let store = OpenCodeStore::new(&db_path);
    let discovered = store.discover().unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].meta.id, "ses_oc_1");
    assert_eq!(discovered[0].meta.title.as_deref(), Some("Refactor parser"));

    let raw = store.load_common(&"ses_oc_1".to_string()).unwrap();
    let clean = x_code_core::handoff::apply(&raw, &HandoffPolicy::clean_handoff());

    let texts: Vec<&str> = clean
        .body
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(texts.contains(&"Rename foo to bar"));
    assert!(texts.contains(&"Renamed foo to bar in a.rs."));
    assert!(!texts.contains(&"REVERTED PROMPT"));
    assert!(!texts.contains(&"injected system note"));

    // Verify TextParser works on exported JSON too.
    let native = store.load(&"ses_oc_1".to_string()).unwrap();
    let exported_json = serde_json::to_string(&native.body).unwrap();
    let reparsed =
        parse_for_handoff::<OpenCode>(&exported_json, &HandoffPolicy::clean_handoff()).unwrap();
    assert_eq!(reparsed.body, clean.body);
}

#[test]
fn command_code_parses_tree_sidecar_meta_and_applies_clean_handoff() {
    let jsonl = r#"
{"type":"session","id":"cmd-01hx","timestamp":"2026-08-10T14:00:00Z","cwd":"/repo/app","version":"1.2.0"}
{"type":"message","id":"n1","parentId":null,"timestamp":"2026-08-10T14:00:01Z","message":{"role":"user","content":"Add healthcheck endpoint"}}
{"type":"message","id":"n2_old","parentId":"n1","timestamp":"2026-08-10T14:00:05Z","message":{"role":"assistant","model":"deepseek-r1","content":[{"type":"text","text":"OLD REWOUND BRANCH"}]}}
{"type":"model_change","id":"n_mc","parentId":"n1","timestamp":"2026-08-10T14:00:10Z","modelId":"qwen3-coder"}
{"type":"message","id":"n2","parentId":"n_mc","timestamp":"2026-08-10T14:00:11Z","message":{"role":"assistant","model":"qwen3-coder","stopReason":"toolUse","content":[{"type":"thinking","thinking":"internal reasoning"},{"type":"toolCall","id":"tc_taste","name":"taste_sync","arguments":{"mode":"push"}},{"type":"toolCall","id":"tc_write","name":"write","arguments":{"path":"/repo/app/health.rs","content":"pub fn ok() -> bool { true }"}}]}}
{"type":"message","id":"n3","parentId":"n2","timestamp":"2026-08-10T14:00:12Z","message":{"role":"toolResult","toolCallId":"tc_taste","content":"synced","isError":false}}
{"type":"message","id":"n4","parentId":"n3","timestamp":"2026-08-10T14:00:13Z","message":{"role":"toolResult","toolCallId":"tc_write","content":"wrote health.rs","isError":false}}
{"type":"message","id":"n5","parentId":"n4","timestamp":"2026-08-10T14:00:15Z","message":{"role":"assistant","model":"qwen3-coder","stopReason":"stop","content":[{"type":"text","text":"Added healthcheck in health.rs."}]}}
"#;

    let clean = parse_for_handoff::<CommandCode>(jsonl, &HandoffPolicy::clean_handoff()).unwrap();
    assert_eq!(clean.meta.id, "cmd-01hx");
    assert_eq!(clean.meta.source_harness, Some(HarnessId::CommandCode));
    assert_eq!(clean.meta.model.as_deref(), Some("qwen3-coder"));

    // Abandoned branch is gone; thinking and `taste_sync` are dropped; Write survives.
    let serialized = serde_json::to_string(&clean.body).unwrap();
    assert!(!serialized.contains("OLD REWOUND BRANCH"));
    assert!(!serialized.contains("internal reasoning"));
    assert!(!serialized.contains("taste_sync"));
    assert!(serialized.contains("/repo/app/health.rs"));
    assert!(serialized.contains("Added healthcheck in health.rs."));

    // Store skips checkpoints/prompts sidecars and merges `.meta.json`.
    let dir = tempdir().unwrap();
    let proj = dir.path().join("-repo-app");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("cmd-01hx.jsonl"), jsonl).unwrap();
    std::fs::write(
        proj.join("cmd-01hx.meta.json"),
        r#"{"title":"Healthcheck Feature","model":"qwen3-coder"}"#,
    )
    .unwrap();
    std::fs::write(proj.join("cmd-01hx.checkpoints.jsonl"), "{}\n").unwrap();
    std::fs::write(proj.join("cmd-01hx.prompts.jsonl"), "{}\n").unwrap();

    let store = CommandCodeStore::new(dir.path());
    let discovered = store.discover().unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].meta.id, "cmd-01hx");
    assert_eq!(
        discovered[0].meta.title.as_deref(),
        Some("Healthcheck Feature")
    );

    let loaded = store.load(&discovered[0].reference).unwrap();
    assert_eq!(loaded.meta.title.as_deref(), Some("Healthcheck Feature"));
}

#[test]
fn opencode_v2_reads_sqlite_and_applies_clean_handoff() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("opencode.db");
    let conn = Connection::open(&db_path).unwrap();

    conn.execute_batch(
        r"
        CREATE TABLE session_v2 (
            id TEXT PRIMARY KEY,
            directory TEXT,
            title TEXT,
            version TEXT,
            time_created INTEGER,
            time_updated INTEGER,
            time_archived INTEGER,
            model TEXT,
            revert TEXT
        );
        CREATE TABLE session_message (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            type TEXT NOT NULL,
            seq INTEGER NOT NULL,
            time_created INTEGER NOT NULL,
            data TEXT NOT NULL
        );
        CREATE TABLE session_part (
            message_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            type TEXT NOT NULL,
            call_id TEXT,
            data TEXT NOT NULL
        );
        ",
    )
    .unwrap();

    conn.execute(
        "INSERT INTO session_v2 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, NULL)",
        (
            "ses_v2_test_1",
            "/repo/app",
            "Verify v2 session",
            "2.4.2",
            1_796_181_700_000_i64,
            1_796_181_710_000_i64,
            r#"{"id":"deepseek-v4","providerID":"opencode"}"#,
        ),
    )
    .unwrap();

    // User message with inline `text` field.
    conn.execute(
        "INSERT INTO session_message VALUES ('msg_u1', 'ses_v2_test_1', 'user', 1, 1796181701000, ?1)",
        [r#"{"time":{"created":1796181701000},"text":"Check workspace files","files":[],"agents":[]}"#],
    )
    .unwrap();

    // Assistant message with reasoning, MCP tool, shell tool (state.content), and text.
    conn.execute(
        "INSERT INTO session_message VALUES ('msg_a1', 'ses_v2_test_1', 'assistant', 2, 1796181702000, ?1)",
        [r#"{"time":{"created":1796181702000},"model":{"id":"deepseek-v4","providerID":"opencode"},"finish":"stop"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_part VALUES ('msg_a1', 'ses_v2_test_1', 0, 'reasoning', NULL, ?1)",
        [r#"{"type":"reasoning","text":"internal v2 thought"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_part VALUES ('msg_a1', 'ses_v2_test_1', 1, 'tool', 'call_mcp', ?1)",
        [r#"{"type":"tool","id":"call_mcp","name":"mcp_custom","executed":true,"state":{"status":"completed","input":{"k":1},"content":[{"type":"text","text":"mcp out"}]}}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_part VALUES ('msg_a1', 'ses_v2_test_1', 2, 'tool', 'call_sh', ?1)",
        [r#"{"type":"tool","id":"call_sh","name":"shell","executed":true,"state":{"status":"completed","input":{"command":"ls -la"},"content":[{"type":"text","text":"Cargo.toml"}]}}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_part VALUES ('msg_a1', 'ses_v2_test_1', 3, 'text', NULL, ?1)",
        [r#"{"type":"text","text":"Found Cargo.toml."}"#],
    )
    .unwrap();
    drop(conn);

    let store = OpenCodeStore::new(&db_path);
    let discovered = store.discover().unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].meta.id, "ses_v2_test_1");
    assert_eq!(
        discovered[0].meta.title.as_deref(),
        Some("Verify v2 session")
    );

    let raw = store.load_common(&"ses_v2_test_1".to_string()).unwrap();
    let clean = x_code_core::handoff::apply(&raw, &HandoffPolicy::clean_handoff());

    let serialized = serde_json::to_string(&clean.body).unwrap();
    assert!(!serialized.contains("internal v2 thought"));
    assert!(!serialized.contains("mcp_custom"));
    assert!(serialized.contains("Check workspace files"));
    assert!(serialized.contains("Found Cargo.toml."));

    let has_bash = clean.body.iter().flat_map(|m| &m.content).any(|b| {
        matches!(b, Block::ToolUse { id, tool: Tool::Bash { command, .. } } if id == "call_sh" && command == "ls -la")
    });
    assert!(has_bash);
    let has_bash_result = clean.body.iter().flat_map(|m| &m.content).any(|b| {
        matches!(b, Block::ToolResult { tool_use_id, content, is_error: false } if tool_use_id == "call_sh" && content.as_text() == "Cargo.toml")
    });
    assert!(has_bash_result);
}

#[test]
fn claude_code_skips_is_meta_and_transcript_only_while_preserving_parent_chain() {
    let jsonl = r#"
{"type":"user","uuid":"u_meta","parentUuid":null,"sessionId":"ses-claude-meta","timestamp":"2026-12-03T10:00:00Z","cwd":"/repo/app","isMeta":true,"message":{"role":"user","content":"<command-name>/skill</command-name> injected meta prompt"}}
{"type":"user","uuid":"u1","parentUuid":"u_meta","sessionId":"ses-claude-meta","timestamp":"2026-12-03T10:00:01Z","cwd":"/repo/app","message":{"role":"user","content":"Real user prompt"}}
{"type":"user","uuid":"u_vis","parentUuid":"u1","sessionId":"ses-claude-meta","timestamp":"2026-12-03T10:00:02Z","cwd":"/repo/app","isVisibleInTranscriptOnly":true,"message":{"role":"user","content":"Transcript-only summary"}}
{"type":"assistant","uuid":"u2","parentUuid":"u_vis","sessionId":"ses-claude-meta","timestamp":"2026-12-03T10:00:03Z","message":{"role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"Real assistant reply"}]}}
"#;

    let raw = parse_to_common::<ClaudeCode>(jsonl).unwrap();
    assert_eq!(raw.meta.title.as_deref(), Some("Real user prompt"));
    assert_eq!(raw.body.len(), 2);
    assert_eq!(raw.body[0].role, Role::User);
    assert_eq!(raw.body[1].role, Role::Assistant);

    let serialized = serde_json::to_string(&raw.body).unwrap();
    assert!(!serialized.contains("injected meta prompt"));
    assert!(!serialized.contains("Transcript-only summary"));
    assert!(serialized.contains("Real user prompt"));
    assert!(serialized.contains("Real assistant reply"));
}

#[test]
fn codex_parses_js_exec_tools_array_outputs_and_syncs_state_db() {
    let rollout = r#"
{"timestamp":"2026-12-03T10:00:00.000Z","type":"session_meta","payload":{"id":"codex-js-1","timestamp":"2026-12-03T10:00:00.000Z","cwd":"/repo/app","cli_version":"0.173.0"}}
{"timestamp":"2026-12-03T10:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Inspect repo"}]}}
{"timestamp":"2026-12-03T10:00:02.000Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"call_exec_1","input":"await tools.exec_command({\"cmd\":\"cargo check\",\"workdir\":\"/repo\"});"}}
{"timestamp":"2026-12-03T10:00:03.000Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call_exec_1","output":[{"type":"input_text","text":"Script completed\nOutput:\n"},{"type":"input_text","text":"ok"}]}}
{"timestamp":"2026-12-03T10:00:04.000Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"call_patch_1","input":"await tools.apply_patch(\"*** Begin Patch\\n*** Add File: a.rs\\n+fn main() {}\\n*** End Patch\");"}}
{"timestamp":"2026-12-03T10:00:05.000Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call_patch_1","output":[{"type":"input_text","text":"Script failed with exit 1"}]}}
{"timestamp":"2026-12-03T10:00:06.000Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"call_multi_1","input":"await Promise.allSettled([tools.exec_command({\"cmd\":\"ls\"}), tools.apply_patch(\"p\")]);"}}
{"timestamp":"2026-12-03T10:00:07.000Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call_multi_1","output":"done"}}
{"timestamp":"2026-12-03T10:00:08.000Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"call_mcp_1","input":"await tools.mcp__jira__search({\"q\":\"x\"});"}}
{"timestamp":"2026-12-03T10:00:09.000Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call_mcp_1","output":"jira hits"}}
"#;

    let clean = parse_for_handoff::<Codex>(rollout, &HandoffPolicy::clean_handoff()).unwrap();
    let serialized = serde_json::to_string(&clean.body).unwrap();
    assert!(!serialized.contains("mcp__jira__search"));
    assert!(!serialized.contains("jira hits"));

    let mut found_bash = false;
    let mut found_write = false;
    let mut found_multi = false;
    let mut found_ok_out = false;
    let mut found_err_out = false;

    for block in clean.body.iter().flat_map(|m| &m.content) {
        match block {
            Block::ToolUse {
                id,
                tool: Tool::Bash { command, workdir },
            } if id == "call_exec_1"
                && command == "cargo check"
                && workdir.as_deref() == Some("/repo") =>
            {
                found_bash = true;
            }
            Block::ToolUse {
                id,
                tool: Tool::Write { file_path, content },
            } if id == "call_patch_1" && file_path == "a.rs" && content == "fn main() {}" => {
                found_write = true;
            }
            Block::ToolUse {
                id,
                tool: Tool::Bash { command, .. },
            } if id == "call_multi_1" && command.contains("Promise.allSettled") => {
                found_multi = true;
            }
            Block::ToolResult {
                tool_use_id,
                content,
                is_error: false,
            } if tool_use_id == "call_exec_1"
                && content.as_text() == "Script completed\nOutput:\nok" =>
            {
                found_ok_out = true;
            }
            Block::ToolResult {
                tool_use_id,
                content,
                is_error: true,
            } if tool_use_id == "call_patch_1"
                && content.as_text() == "Script failed with exit 1" =>
            {
                found_err_out = true;
            }
            _ => {}
        }
    }
    assert!(found_bash);
    assert!(found_write);
    assert!(found_multi);
    assert!(found_ok_out);
    assert!(found_err_out);

    // Verify state_5.sqlite registration and title fallback.
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let db_path = dir.path().join("state_5.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        r"
        CREATE TABLE threads (
            id TEXT PRIMARY KEY,
            rollout_path TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            source TEXT NOT NULL,
            model_provider TEXT NOT NULL,
            cwd TEXT NOT NULL,
            title TEXT NOT NULL,
            sandbox_policy TEXT NOT NULL,
            approval_mode TEXT NOT NULL,
            history_mode TEXT NOT NULL DEFAULT 'legacy',
            has_user_event INTEGER NOT NULL DEFAULT 0,
            cli_version TEXT NOT NULL DEFAULT '',
            first_user_message TEXT NOT NULL DEFAULT '',
            originator TEXT
        );
        ",
    )
    .unwrap();
    drop(conn);

    let store = CodexStore::new(&sessions_dir).with_state_db(&db_path);
    let saved = store.save_common(&clean).unwrap();

    let conn = Connection::open(&db_path).unwrap();
    let (row_path, history_mode, model_provider): (String, String, String) = conn
        .query_row(
            "SELECT rollout_path, history_mode, model_provider FROM threads WHERE id = ?1",
            [&saved.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(row_path, saved.reference.to_string_lossy());
    assert_eq!(history_mode, "legacy");
    assert_eq!(model_provider, "openai");

    conn.execute(
        "UPDATE threads SET title = 'Indexed from state_5' WHERE id = ?1",
        [&saved.id],
    )
    .unwrap();
    drop(conn);

    // Strip user prompt from rollout title lookup by checking state_5 fallback title.
    let discovered = store.discover().unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(
        discovered[0].meta.title.as_deref(),
        Some("Indexed from state_5")
    );
}

#[test]
fn opencode_v2_filters_subagents_and_saves_direct_sqlite_with_fk() {
    use chrono::Utc;
    use x_code_core::{Message, Meta, Transcript};

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("opencode.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        r"
        PRAGMA foreign_keys = ON;
        CREATE TABLE project (
            id TEXT PRIMARY KEY,
            worktree TEXT NOT NULL,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            time_active INTEGER DEFAULT 0 NOT NULL,
            sandboxes TEXT NOT NULL
        );
        CREATE TABLE session_v2 (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL REFERENCES project(id) ON DELETE CASCADE,
            parent_id TEXT,
            slug TEXT NOT NULL,
            directory TEXT NOT NULL,
            path TEXT,
            title TEXT,
            version TEXT NOT NULL,
            model TEXT,
            revert TEXT,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            time_archived INTEGER
        );
        CREATE TABLE session_message (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL REFERENCES session_v2(id) ON DELETE CASCADE,
            type TEXT NOT NULL,
            seq INTEGER NOT NULL,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            data TEXT NOT NULL
        );
        CREATE TABLE session_part (
            message_id TEXT NOT NULL REFERENCES session_message(id) ON DELETE CASCADE,
            session_id TEXT NOT NULL REFERENCES session_v2(id) ON DELETE CASCADE,
            ordinal INTEGER NOT NULL,
            type TEXT NOT NULL,
            call_id TEXT,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY(message_id, ordinal)
        );
        INSERT INTO project VALUES ('proj_1', '/repo/app', 1000, 1000, 0, '[]');
        INSERT INTO session_v2 VALUES ('ses_root', 'proj_1', NULL, 'root', '/repo/app', '/repo/app', 'Root session', '2.4.4', NULL, NULL, 1000, 1000, NULL);
        INSERT INTO session_v2 VALUES ('ses_child', 'proj_1', 'ses_root', 'child', '/repo/app', '/repo/app', 'Subagent child', '2.4.4', NULL, NULL, 1001, 1001, NULL);
        INSERT INTO session_v2 VALUES ('ses_empty', 'proj_1', NULL, 'empty', '/repo/app', '/repo/app', 'Never used', '2.4.4', NULL, NULL, 1002, 1002, NULL);
        INSERT INTO session_message VALUES ('msg_root_1', 'ses_root', 'user', 1, 1000, 1000, '{}');
        ",
    )
    .unwrap();
    drop(conn);

    let store = OpenCodeStore::new(&db_path);
    // Sub-agent children and sessions without any message are hidden.
    let discovered = store.discover().unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].meta.id, "ses_root");

    // Save a new session directly into v2 SQLite tables.
    let common = Transcript::new(
        Meta {
            id: "orig".into(),
            source_harness: Some(HarnessId::ClaudeCode),
            timestamp: Utc::now(),
            cwd: Some("/repo/app".into()),
            git_branch: None,
            title: Some("V2 direct write".into()),
            model: None,
            cli_version: None,
        },
        vec![
            Message {
                role: Role::User,
                content: vec![Block::Text {
                    text: "Run tests".into(),
                }],
                timestamp: Utc::now(),
                model: None,
                stop_reason: None,
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    Block::Text {
                        text: "Running cargo test.".into(),
                    },
                    Block::ToolUse {
                        id: "c1".into(),
                        tool: Tool::Bash {
                            command: "cargo test".into(),
                            workdir: None,
                        },
                    },
                ],
                timestamp: Utc::now(),
                model: None,
                stop_reason: None,
            },
            Message {
                role: Role::User,
                content: vec![Block::ToolResult {
                    tool_use_id: "c1".into(),
                    content: x_code_core::ToolOutput::Text("all green".into()),
                    is_error: false,
                }],
                timestamp: Utc::now(),
                model: None,
                stop_reason: None,
            },
        ],
    );

    let saved = store.save_common(&common).unwrap();
    let discovered_after = store.discover().unwrap();
    assert_eq!(discovered_after.len(), 2);

    let reloaded = store.load_common(&saved.reference).unwrap();
    assert_eq!(reloaded.meta.title.as_deref(), Some("V2 direct write"));
    let text = serde_json::to_string(&reloaded.body).unwrap();
    assert!(text.contains("Run tests"));
    assert!(text.contains("Running cargo test."));
    assert!(text.contains("cargo test"));
    assert!(text.contains("all green"));
}

#[test]
fn claude_code_tail_load_matches_full_load_on_the_active_branch() {
    use std::fmt::Write as _;

    // A rewound conversation: `a_old` is abandoned, then the user continues from `u3`.
    // Bookkeeping lines (no `message`) sit between turns, as in real files.
    let mut jsonl = String::from(
        r#"{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"ses-tail","timestamp":"2026-08-10T12:00:00Z","cwd":"/repo/app","message":{"role":"user","content":"first prompt"}}
{"type":"assistant","uuid":"u2","parentUuid":"u1","sessionId":"ses-tail","timestamp":"2026-08-10T12:00:01Z","message":{"role":"assistant","model":"claude-opus-5-5","content":[{"type":"text","text":"first answer"}]}}
{"type":"file-history-snapshot","messageId":"x","snapshot":{"big":"payload"}}
{"type":"user","uuid":"u3","parentUuid":"u2","sessionId":"ses-tail","timestamp":"2026-08-10T12:00:02Z","message":{"role":"user","content":"second prompt"}}
{"type":"assistant","uuid":"a_old","parentUuid":"u3","sessionId":"ses-tail","timestamp":"2026-08-10T12:00:03Z","message":{"role":"assistant","model":"claude-opus-5-5","content":[{"type":"text","text":"ABANDONED"}]}}
"#,
    );
    let mut parent = "u3".to_string();
    for i in 0..40 {
        let (role, uuid) = if i % 2 == 0 {
            ("assistant", format!("a{i}"))
        } else {
            ("user", format!("p{i}"))
        };
        writeln!(
            jsonl,
            r#"{{"type":"{role}","uuid":"{uuid}","parentUuid":"{parent}","sessionId":"ses-tail","timestamp":"2026-08-10T12:01:{i:02}Z","message":{{"role":"{role}","model":"claude-opus-5-5","content":[{{"type":"text","text":"turn {i}"}}]}}}}"#
        )
        .unwrap();
        writeln!(
            jsonl,
            r#"{{"type":"last-prompt","lastPrompt":"ignored {i}"}}"#
        )
        .unwrap();
        parent = uuid;
    }

    let dir = tempdir().unwrap();
    let path = dir.path().join("ses-tail.jsonl");
    std::fs::write(&path, &jsonl).unwrap();
    let store = ClaudeStore::new(dir.path());
    let full = store.load_common(&path).unwrap();
    assert_eq!(full.body.len(), 43);

    for max in [1, 5, 43, 100] {
        let tail = store.load_tail_common(&path, max).unwrap();
        assert_eq!(tail.records_total, 43, "max={max}");
        assert_eq!(tail.records_read, max.min(43), "max={max}");
        let expected = &full.body[full.body.len() - max.min(43)..];
        assert_eq!(tail.transcript.body, expected, "max={max}");
        assert!(
            tail.transcript
                .body
                .iter()
                .all(|m| !matches!(&m.content[0], Block::Text { text } if text == "ABANDONED"))
        );
    }
}
