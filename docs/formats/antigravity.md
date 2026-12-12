# Session Format — Antigravity CLI (`agy`)

> Cross-checked against `crates/x-code-core/src/harness/antigravity.rs`.
> Supported versions: `>= 1.5.0` (verified: `1.5.30`).

---

## 1. Storage Location & Discovery

- **Root directory**: `~/.gemini/antigravity-cli/` (overridable via the `$ANTIGRAVITY_CLI_DIR` environment variable).
- **Storage components**:
  - **Summary index**: `<root>/conversation_summaries.db` (SQLite) — used for fast session listing.
  - **Native protobuf state**: `<root>/conversations/<cascade-id>.db` — stores native step state.
  - **JSONL transcript**: `<root>/brain/<cascade-id>/.system_generated/logs/transcript.jsonl` — stores step history as JSONL.
  - **User-attached images**: `<root>/brain/<cascade-id>/.user_uploaded/uploaded_media_<ts>_<seq>.<ext>` — stores the original image files, referenced via `media[].uri` in the JSONL and embedded as bytes in protobuf field `f9` of `conversations/<cascade-id>.db`.
- **Native resume command**: `agy --resume <id>`

---

## 2. JSONL Structure (`transcript.jsonl`) & Step Types (`AntigravityStep`)

Each line of `transcript.jsonl` is a JSON object (`AntigravityStep`). Steps are indexed sequentially by `step_index`.

### 2.1. Main `AntigravityStep` Fields

| Field | Description |
| :--- | :--- |
| `step_index` | Step sequence number (`0, 1, 2, ...`) |
| `source` | Origin (`"USER_EXPLICIT"` or `"MODEL"`) |
| `type` (`step_type`) | Step type (`"USER_INPUT"`, `"PLANNER_RESPONSE"`, `"GENERIC"`) |
| `status` | Execution status (e.g. `"DONE"`) |
| `created_at` | ISO-8601 timestamp |
| `model` | Model name (on `PLANNER_RESPONSE`) |
| `content` | Text content or tool result |
| `thinking` | Internal thinking/reasoning (on `PLANNER_RESPONSE`) |
| `tool_calls` | Array of tool calls `[{ "name": "...", "args": { ... } }]` |
| `media` | Array of attached images `[{ "mime_type": "image/png", "uri": "/.../uploaded_media_....png" }]` (on `USER_INPUT`) |
| `cwd`, `session_id`, `title` | Session metadata (usually attached to the first step on export) |

### 2.2. The 3 Main Step Types

1. **User Prompt**: `source: "USER_EXPLICIT"`, `type: "USER_INPUT"`
   - The prompt text lives in `content`, wrapped in `<USER_REQUEST>...</USER_REQUEST>` tags.
2. **Assistant Turn**: `source: "MODEL"`, `type: "PLANNER_RESPONSE"`
   - Contains `thinking` (optional), `content` (optional), `tool_calls` (optional), and `model`.
3. **Tool Output**: `source: "MODEL"`, `type: "GENERIC"`
   - Contains the tool's result in `content`.
   - Carries no explicit `tool_use_id`; it is paired **FIFO** with the `tool_calls` emitted earlier.

### 2.3. Tool Mapping in `tool_calls`

> **Encoding note**: String values inside Antigravity `args` are usually nested JSON-encoded (double-encoded strings), handled by `encode_agy_str` / `decode_agy_arg_str`.

| Antigravity Tool (`name`) | Arguments (`args`) | Canonical IR (`Tool`) |
| :--- | :--- | :--- |
| `run_command` | `CommandLine` | `Tool::Bash { command, workdir: None }` |
| `read_file` | `Path` | `Tool::Read { file_path, offset: None, limit: None }` |
| `write_file` | `Path`, `Content` | `Tool::Write { file_path, content }` |
| `edit_file` (single edit) | `Path`, `Target`, `Replacement` | `Tool::Edit { file_path, old_string, new_string, replace_all: false }` |
| `edit_file` (multiple edits) | `Path`, `Edits` (`[{"Target", "Replacement"}]`) | `Tool::MultiEdit { file_path, edits }` |
| `apply_patch` | `patch`, `files` | `Tool::Patch { patch, files }` |
| Other (`*`) | `args` | `Tool::Other { name, input }` |

---

## 3. JSONL Example

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-08-10T12:00:00Z","content":"<USER_REQUEST>\nFix login timeout bug\n</USER_REQUEST>","cwd":"/repo/app","session_id":"agy-ses-1","title":"Fix Auth Middleware"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-08-10T12:00:20Z","model":"gemini-2.5-pro","thinking":"Checking auth.rs timeout config.","content":"Increasing timeout to 30s.","tool_calls":[{"name":"edit_file","args":{"Path":"\"/repo/app/auth.rs\"","Target":"\"5\"","Replacement":"\"30\""}}]}
{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-08-10T12:00:22Z","content":"Edited /repo/app/auth.rs"}
{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-08-10T12:00:25Z","model":"gemini-2.5-pro","content":"Updated timeout to 30s."}
```

---

## 4. Conversion Rules (`ToCommon` & `FromCommon`)

- **`ToCommon`**:
  - `USER_INPUT`: Extract the text between `<USER_REQUEST>` and `</USER_REQUEST>` (if the tags are absent, use the whole trimmed content). If `media` is present, read the image file from `uri` (or use inline `data` if available) and base64-encode it into `Block::Image`.
  - `PLANNER_RESPONSE`: Convert `thinking` → `Block::Thinking`, `content` → `Block::Text`, and each `tool_calls` entry → `Block::ToolUse` with a generated `id` of the form `agy-call-<step_index>-<call_idx>`, pushed onto the `pending_calls` queue. `stop_reason` is `ToolUse` if there are `tool_calls`, otherwise `EndTurn`.
  - `GENERIC`: Take the `tool_use_id` from the head of the `pending_calls` queue (FIFO); if the queue is empty, generate a fallback `agy-orphan-<seq>`. `is_error` is detected via `detect_generic_error()` (the string starts with `"Error"` or contains `"Command exited with code N"` with `N != 0`).
- **`FromCommon`**:
  - `Role::User` turn: each `Block::ToolResult` becomes a `MODEL` / `GENERIC` step; non-empty `Block::Text` and `Block::Image` blocks are merged into a `USER_EXPLICIT` / `USER_INPUT` step (text wrapped in `<USER_REQUEST>...\n</USER_REQUEST>`, images saved to `.user_uploaded/` and recorded both in `media` in `transcript.jsonl` and in field `f9` of the `conversations/<cascade-id>.db` protobuf).
  - `Role::Assistant` turn: `Block::Thinking`, `Block::Text`, and `Block::ToolUse` are combined into a single `MODEL` / `PLANNER_RESPONSE` step.
  - `session_id`, `cwd`, and `title` are attached to the first step in `steps`.
