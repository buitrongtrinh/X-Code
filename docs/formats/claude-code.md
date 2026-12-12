# Session Format — Claude Code

> Cross-checked against `crates/x-code-core/src/harness/claude_code.rs` and `crates/x-code-core/tests/parsers.rs`.
> Supported versions: `>= 2.1.0` (verified: `2.1.346`).

---

## 1. Storage Location & Discovery

- **Root directory**: `~/.claude/projects/<encoded-cwd>/<uuid>.jsonl` (overridable via the `$CLAUDE_CONFIG_DIR/projects` environment variable).
- **Native resume command**: `claude --resume <id>`
- **Scan rules (`ClaudeStore::discover`)**:
  - Scan `.jsonl` files under each project directory.
  - Skip the `subagents/` and `tool-results/` subdirectories.

---

## 2. JSONL Structure & Record Types

Each line of the file is a JSON object (`ClaudeRecord`). Conversation records are linked into a DAG via `uuid` and `parentUuid` (when the user runs `/rewind`, Claude Code appends a new branch whose `parentUuid` points back to an older node).

### 2.1. Metadata / Header Records
- **`summary`**: `{"type": "summary", "summary": "<title>", "leafUuid": "<uuid>"}` — placed on the first line when X-Code exports a new session, so `claude --resume` shows the right title and identifies the active branch.
- **`custom-title` / `ai-title` / `agent-name`**: Custom title (`customTitle`), AI-generated title (`aiTitle`/`title`), or agent name (`agentName`).
- **`system` (`subtype: "compact_boundary"`, ...)**: System records marking context-compaction boundaries (`/compact`) or hook/turn information (`turn_duration`, `stop_hook_summary`, `away_summary`).

### 2.2. Conversation Records (`type`: `"user"` | `"assistant"`)

| Field | Description |
| :--- | :--- |
| `type` | `"user"` or `"assistant"` |
| `uuid` | Record ID |
| `parentUuid` | Parent record ID (`null` at the root) |
| `sessionId` | Session ID |
| `timestamp` | ISO-8601 timestamp |
| `cwd`, `gitBranch`, `version` | Working environment metadata |
| `isCompactSummary`, `isSidechain`, `isMeta`, `isVisibleInTranscriptOnly` | Boolean flags marking a compaction summary, a side branch, a system-injected message (`isMeta`), or a transcript-only record; records with any of these 4 flags set to `true` are skipped when extracting the conversation and `title` |
| `message` | Payload containing `role`, `model` (assistant), `stop_reason` (assistant), and `content` |

### 2.3. Block Shapes in `message.content`
`message.content` is either a `String` (for simple user prompts) or an array of blocks:
- `{"type": "text", "text": "..."}`
- `{"type": "thinking", "thinking": "...", "signature": "..."}`
- `{"type": "tool_use", "id": "...", "name": "Write|Edit|MultiEdit|ApplyPatch|Bash|Read|...", "input": {...}}`
- `{"type": "tool_result", "tool_use_id": "...", "content": "...", "is_error": true}`
- `{"type": "image", "source": {"type": "base64", "media_type": "...", "data": "..."}}`

---

## 3. JSONL Example

```jsonl
{"type":"summary","summary":"Fix Auth Middleware","leafUuid":"u5"}
{"type":"custom-title","customTitle":"Fix Auth Middleware"}
{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:00Z","cwd":"/repo/app","gitBranch":"main","version":"2.1.0","message":{"role":"user","content":"Fix login timeout bug"}}
{"type":"assistant","uuid":"u2","parentUuid":"u1","sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:20Z","message":{"role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"Increasing timeout to 30s."},{"type":"tool_use","id":"toolu_edit","name":"Edit","input":{"file_path":"/repo/app/auth.rs","old_string":"5","new_string":"30"}}],"stop_reason":"tool_use"}}
{"type":"user","uuid":"u5","parentUuid":"u2","sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:22Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_edit","content":"Edited /repo/app/auth.rs"}]}}
```

---

## 4. Conversion Rules (`ToCommon` & `FromCommon`)

- **`ToCommon`**:
  - Filter out records with `isCompactSummary == true`, `isSidechain == true`, `isMeta == true`, or `isVisibleInTranscriptOnly == true` (but keep these nodes in the `tree::active_branch_indices` graph so the `parentUuid` chain is not broken).
  - Call `tree::active_branch_indices` to pick the conversational leaf with the newest timestamp and walk `parentUuid` back to the root, dropping branches abandoned via `/rewind`. *(Note: `system` `compact_boundary` records are currently skipped as non-conversational nodes, so the chain still connects through to the root.)*
- **`FromCommon`**:
  - If `meta.id` is not a valid UUID, generate `Uuid::new_v4()`.
  - Generate a deterministic `uuid` for each turn with `det_uuid(&session_id, "claude-turn", idx)`.
  - Normalize `tool_use.id` via `sanitize_tool_id` (keep only ASCII alphanumerics, `_`, `-`; generate `toolu_<hex>` if empty).
  - When converting from another agent (`!same_harness`), reset `model` and `cli_version` to `None`.
  - If `meta.title` is set, prepend a `{"type": "summary", ...}` record whose `leafUuid` points to the last turn.
