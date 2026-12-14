# X-Code — Canonical IR Specification (`Transcript<Common>`)

> This document describes the normalized intermediate representation (**Canonical IR**) and the **Clean Handoff Sanitizer** layer exactly as implemented in `crates/x-code-core/src/ir.rs`, `traits.rs`, `handoff.rs`, and `tree.rs`.

---

## 1. Conversion Flow through the Canonical IR

Every cross-agent conversion `A -> B` goes through `Transcript<Common>` via `convert::<A, B>(transcript, policy)` in `traits.rs`:

```text
Transcript<A> ──(A::to_common)──▶ Transcript<Common> ──(handoff::apply)──▶ Transcript<Common> ──(B::from_common)──▶ Transcript<B>
```

`Transcript<H>` is parameterized by the `Harness` marker trait:

```rust
pub struct Transcript<H: Harness = Common> {
    pub meta: Meta,
    pub body: H::Body, // For Common, H::Body = Vec<Message>
}
```

---

## 2. `Transcript<Common>` Data Structures (`ir.rs`)

### 2.1. `Meta` — Session-level Metadata

| Field | Type | Notes |
| :--- | :--- | :--- |
| `id` | `String` | Session ID from the source harness (or a new UUID when written to another harness) |
| `source_harness` | `Option<HarnessId>` | `claude_code` \| `codex` \| `opencode` \| `command_code` \| `antigravity` |
| `timestamp` | `DateTime<Utc>` | Session start time |
| `cwd` | `Option<String>` | Session working directory |
| `git_branch` | `Option<String>` | Active Git branch (if any) |
| `title` | `Option<String>` | Title/summary; `effective_title()` returns `title` or the first line of the first user prompt (max 72 characters) |
| `model` | `Option<String>` | Primary model recorded |
| `cli_version` | `Option<String>` | Version of the CLI that created the session |

### 2.2. `Message`, `Role`, `StopReason`

- **`Message`**:
  - `role: Role` (`user` | `assistant`) — Following the Anthropic Messages convention, `Block::ToolResult` always sits on a `Role::User` turn.
  - `content: Vec<Block>`
  - `timestamp: DateTime<Utc>`
  - `model: Option<String>`
  - `stop_reason: Option<StopReason>`
- **`StopReason`** (`#[serde(rename_all = "snake_case")]`):
  - `EndTurn` (`"end_turn"`)
  - `ToolUse` (`"tool_use"`)
  - `MaxTokens` (`"max_tokens"`)
  - `Aborted` (`"aborted"`)
  - `Error` (`"error"`)
  - `Other(String)`

### 2.3. `Block` — the 5 Content Units of a `Message`

Serialized with tag `"type"` (`snake_case`):

1. **`Text`**: `{ "type": "text", "text": "..." }` — A user prompt or assistant reply text.
2. **`Thinking`**: `{ "type": "thinking", "text": "..." }` — Internal thinking/reasoning (filtered out by default in Clean Handoff).
3. **`ToolUse`**: `{ "type": "tool_use", "id": "...", "tool": <Tool> }` — A tool call on a `Role::Assistant` turn.
4. **`ToolResult`**: `{ "type": "tool_result", "tool_use_id": "...", "content": <ToolOutput>, "is_error": bool }` — A tool result on a `Role::User` turn. `ToolOutput` is either `Text(String)` or `Json(Value)` (`#[serde(untagged)]`).
5. **`Image`**: `{ "type": "image", "media_type": "image/png", "data": "<base64>" }` — Inline base64 image.

### 2.4. `Tool` — 11 Normalized Variants

Serialized with tag `"kind"` (`snake_case`):

| Variant | Fields | Group |
| :--- | :--- | :--- |
| `Write` | `file_path: String`, `content: String` | Core edit/exec |
| `Edit` | `file_path: String`, `old_string: String`, `new_string: String`, `replace_all: bool` | Core edit/exec |
| `MultiEdit` | `file_path: String`, `edits: Vec<EditOp>` (`EditOp { old_string, new_string, replace_all }`) | Core edit/exec |
| `Patch` | `patch: String`, `files: Vec<String>` | Core edit/exec |
| `Bash` | `command: String`, `workdir: Option<String>` | Core edit/exec |
| `Read` | `file_path: String`, `offset: Option<u64>`, `limit: Option<u64>` | Core read |
| `WebSearch` | `query: String` | Core web |
| `WebFetch` | `url: String`, `prompt: Option<String>` | Core web |
| `Todo` | `items: Vec<TodoItem>` (`TodoItem { content, status }`) | Core plan/todo |
| `Question` | `questions: Vec<QuestionItem>` (`id`, `header`, `question`, `options`, `multi_select`) | Core interactive Q&A |
| `Other` | `name: String`, `input: Value` | Non-core (MCP/custom/subagent) |

- **`normalize_tool(name, input)`**: Normalizes tool names and input keys regardless of `snake_case` or `camelCase` (`file_path`/`filePath`/`path`, `old_string`/`oldString`/`old_text`, `cmd`/`command`, shell arrays `["bash", "-lc", "..."]`, ...).
- **`Tool::to_claude_shape(&self)`**: Returns `(name, json_object_input)` in the Anthropic/Claude `snake_case` convention (`Write`, `Edit`, `MultiEdit`, `ApplyPatch`, `Bash`, `Read`).

### 2.5. `Transcript<Common>` JSON Example

```json
{
  "meta": {
    "id": "ses-claude-1",
    "source_harness": "claude_code",
    "timestamp": "2026-08-10T12:00:00Z",
    "cwd": "/repo/app",
    "git_branch": "main",
    "title": "Fix Auth Middleware",
    "model": "claude-sonnet-4-6"
  },
  "body": [
    {
      "role": "user",
      "content": [{ "type": "text", "text": "Fix login timeout bug" }],
      "timestamp": "2026-08-10T12:00:00Z"
    },
    {
      "role": "assistant",
      "content": [
        { "type": "text", "text": "Increasing timeout to 30s." },
        {
          "type": "tool_use",
          "id": "toolu_edit",
          "tool": {
            "kind": "edit",
            "file_path": "/repo/app/auth.rs",
            "old_string": "5",
            "new_string": "30"
          }
        }
      ],
      "timestamp": "2026-08-10T12:00:20Z",
      "model": "claude-sonnet-4-6",
      "stop_reason": "tool_use"
    },
    {
      "role": "user",
      "content": [
        {
          "type": "tool_result",
          "tool_use_id": "toolu_edit",
          "content": "Edited /repo/app/auth.rs"
        }
      ],
      "timestamp": "2026-08-10T12:00:22Z"
    }
  ]
}
```

---

## 3. Clean Handoff Sanitizer (`handoff.rs`)

### 3.1. `HandoffPolicy` (defaults from `clean_handoff()`)

| Field | Default | Meaning |
| :--- | :--- | :--- |
| `keep_thinking` | `false` | Keep or drop `Block::Thinking` (`--keep-thinking`) |
| `keep_non_core_tools` | `false` | Keep or drop `Tool::Other` (`--keep-non-core-tools`) |
| `keep_read_tools` | `true` | Keep or drop `Tool::Read` (disable with `--edits-only`) |
| `keep_web_tools` | `true` | Keep or drop `Tool::WebSearch` and `Tool::WebFetch` (disable with `--no-web-tools`) |
| `keep_todo_tools` | `true` | Keep or drop `Tool::Todo` (disable with `--no-todo-tools`) |
| `keep_question_tools` | `true` | Keep or drop `Tool::Question` (disable with `--no-question-tools`) |
| `repair_orphan_tool_uses` | `true` | Insert `ToolResult { is_error: true, content: "[interrupted]" }` when a `ToolUse` was interrupted |
| `merge_adjacent_roles` | `true` | Merge adjacent `Message`s with the same `Role` after filtering |

### 3.2. The `handoff::apply(transcript, policy)` Pipeline

1. Compute the `kept_tool_ids` set from `policy.allows_tool(tool)`.
2. Filter each `Block` of every `Message`: keep `Text`, `Image`, `Thinking` (if `keep_thinking`), `ToolUse` (if its `id` is in `kept_tool_ids`), and `ToolResult` (only if its `tool_use_id` is in `kept_tool_ids`).
3. Drop `Message`s whose `content` became empty.
4. Repair orphaned `ToolUse` blocks (no matching `ToolResult`) with a synthetic `[interrupted]` `ToolResult` on a `Role::User` turn, and drop orphaned `ToolResult` blocks.
5. If `merge_adjacent_roles == true`, merge consecutive turns with the same `Role` to keep the conversation structure valid.

---

## 4. Block & Tool Mapping Across the 5 Agents

| Canonical IR | Claude Code | Codex CLI | Command Code (V3) | OpenCode | Antigravity |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `Block::Text` | `text` | `input_text` / `output_text` | `text` | `part.type = "text"` | `USER_INPUT` (`<USER_REQUEST>`) / `PLANNER_RESPONSE.content` |
| `Block::Thinking` | `thinking` | `response_item` (`reasoning`) | `thinking` | `part.type = "reasoning"` | `PLANNER_RESPONSE.thinking` |
| `Block::Image` | `image` (`base64`) | `input_image` (`data:` URL) | `image` (`base64`) | `part.type = "file"` (`image/*`) | `media` (`mime_type`, `uri`) + protobuf `f9` |
| `Tool::Write` | `Write` (`file_path`, `content`) | `apply_patch` (Add File) | `Write` (`file_path`, `content`) | `write` (`filePath`, `content`) | `write_file` (`Path`, `Content`) |
| `Tool::Edit` | `Edit` (`file_path`, `old_string`, `new_string`) | `apply_patch` (Update File) | `Edit` (`file_path`, `old_string`, `new_string`) | `edit` (`filePath`, `oldString`, `newString`) | `edit_file` (`Path`, `Target`, `Replacement`) |
| `Tool::MultiEdit` | `MultiEdit` (`file_path`, `edits`) | `apply_patch` (Update File) | `MultiEdit` (`file_path`, `edits`) | `multiedit` (`filePath`, `edits`) | `edit_file` (`Path`, `Edits`) |
| `Tool::Patch` | `ApplyPatch` (`patch`, `files`) | `apply_patch` | `ApplyPatch` (`patch`, `files`) | `patch` (`patch`, `files`) | `apply_patch` (`patch`, `files`) |
| `Tool::Bash` | `Bash` (`command`, `workdir`) | `exec_command` (`cmd`, `workdir`) | `Bash` (`command`, `workdir`) | `bash` (`command`, `workdir`) | `run_command` (`CommandLine`) |
| `Tool::Read` | `Read` (`file_path`, `offset`, `limit`) | `function_call` (`Read`) | `Read` (`file_path`, `offset`, `limit`) | `read` (`filePath`, `offset`, `limit`) | `read_file` (`Path`) |
| `Tool::WebSearch` | `WebSearch` (`query`) | `web_search` / `function_call` | `WebSearch` (`query`) | `websearch` (`query`) | `search_web` (`query`) |
| `Tool::WebFetch` | `WebFetch` (`url`, `prompt`) | `function_call` (`WebFetch`) | `WebFetch` (`url`, `prompt`) | `webfetch` (`url`, `prompt`) | `read_url_content` (`Url`) |
| `Tool::Todo` | `TodoWrite` (`todos`) | `update_plan` / `function_call` | `TodoWrite` (`todos`) | `todowrite` (`todos`) | `update_steps` (`steps`) |
| `Tool::Question` | `AskUserQuestion` (`questions`, `toolUseResult`) | `request_user_input` (`questions`, `answers` JSON) | `AskUserQuestion` (`questions`) | `question` (`questions`, `metadata.answers`) | `ask_question` (`questions`, `A<n>:` `GENERIC` output) |
| `Block::ToolResult` | `tool_result` (`content` string) | `function_call_output` / `custom_tool_call_output` / `exec_command_end` | `tool_result` (`content`: `[{"type":"text","text":...}]`) | Merged into `part.state` (`output`/`error`) | `GENERIC` (`source: "MODEL"`, paired FIFO with `tool_calls`) |
