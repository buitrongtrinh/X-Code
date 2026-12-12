# Session Format — Codex CLI

> Cross-checked against `crates/x-code-core/src/harness/codex.rs` and `crates/x-code-core/tests/parsers.rs`.
> Supported versions: `>= 0.149.0` (verified: `0.177.3`).

---

## 1. Storage Location & Discovery

- **Rollout directory**: `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl` (defaults to `~/.codex/sessions/...`).
- **Old & archived rollouts**: Files older than 7 days are compressed to `.jsonl.zst` (X-Code decompresses them with `zstd` on read); `$CODEX_HOME/archived_sessions/` is scanned as well.
- **Title index & SQLite state**:
  - `$CODEX_HOME/session_index.jsonl` stores session titles.
  - `$CODEX_HOME/state_5.sqlite` (table `threads`) stores the metadata index (`id`, `rollout_path`, `cwd`, `title`, `history_mode`, `sandbox_policy`, `model_provider`, ...).
- **Native resume command**: `codex resume <id>`

---

## 2. JSONL Structure (`RolloutLine`)

Codex CLI stores sessions linearly (not as a DAG). Each line is a `RolloutLine`:

```json
{
  "timestamp": "2026-08-10T13:00:00.000Z",
  "type": "<item_type>",
  "payload": { }
}
```

### 2.1. Main `item_type`s

1. **`session_meta`**:
   - Contains `id`, `timestamp`, `cwd`, `originator` (`"codex_cli_rs"`), `cli_version`, `source` (`"cli"`), `model_provider` (`"openai"`), `base_instructions: null`, and `git: { "branch": "..." }`.
2. **`turn_context`**:
   - Contains `turn_id` and `model`, used to update the current model for subsequent `Assistant` turns.
3. **`response_item`** (classified by `payload.type`):
   - `"message"`: `role` (`user` | `assistant`), with `content` made of `{"type": "input_text", "text": "..."}`, `{"type": "output_text", "text": "..."}`, or `{"type": "input_image", "image_url": "data:<mime>;base64,<data>"}`.
   - `"reasoning"`: `{"type": "reasoning", "summary": [{"type": "summary_text", "text": "..."}], "encrypted_content": null}` → mapped to `Block::Thinking`.
   - `"function_call"`: `{"type": "function_call", "name": "...", "arguments": "<json-string>", "call_id": "..."}`.
   - `"function_call_output"`: `{"type": "function_call_output", "call_id": "...", "output": "..."}`.
   - `"custom_tool_call"`:
     - `name: "apply_patch"` (`input: "*** Begin Patch\n..."`, `call_id`).
     - `name: "exec"` (JS code-mode in newer Codex releases; `input` is a JavaScript snippet calling `tools.exec_command(...)`, `tools.apply_patch(...)`, `tools.write_stdin(...)`, or MCP/web tools such as `tools.mcp__*`, `tools.web__run`, ...).
   - `"custom_tool_call_output"`: `call_id` and `output`, either as a JSON string `{"output": "...", "metadata": {"exit_code": 0, "duration_seconds": 0.0}}` **or** as a block array `[{"type": "input_text", "text": "Script completed\n..."}, ...]` (treated as an error when it starts with `"Script failed"` or `"Error:"`).
4. **`event_msg`**:
   - When `payload.type == "exec_command_end"`, it carries `call_id`, `aggregated_output` (or `stdout`), and `exit_code`.

---

## 3. JSONL Example

```jsonl
{"timestamp":"2026-08-10T13:00:00.000Z","type":"session_meta","payload":{"id":"codex-uuid-1","timestamp":"2026-08-10T13:00:00.000Z","cwd":"/repo/app","cli_version":"0.149.0","git":{"branch":"feat/resume"}}}
{"timestamp":"2026-08-10T13:00:01.000Z","type":"turn_context","payload":{"model":"gpt-5.4"}}
{"timestamp":"2026-08-10T13:00:03.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Run tests and update lib.rs"}]}}
{"timestamp":"2026-08-10T13:00:07.000Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":[\"bash\",\"-lc\",\"cargo test\"]}","call_id":"call_bash"}}
{"timestamp":"2026-08-10T13:00:08.100Z","type":"event_msg","payload":{"type":"exec_command_end","call_id":"call_bash","aggregated_output":"1 failed","exit_code":1}}
{"timestamp":"2026-08-10T13:00:10.000Z","type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"call_patch","input":"*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-let x = 1;\n+let x = 2;\n*** End Patch"}}
{"timestamp":"2026-08-10T13:00:11.000Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call_patch","output":"{\"output\":\"Success\",\"metadata\":{\"exit_code\":0}}"}}
{"timestamp":"2026-08-10T13:00:12.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Updated x to 2."}]}}
```

---

## 4. Conversion Rules (`ToCommon` & `FromCommon`)

- **`ToCommon`**:
  - Skip system-injected user text containing `<environment_context>...</environment_context>`.
  - De-duplicate shell command output: if a `call_id` has an `event_msg` (`exec_command_end`), X-Code uses that result and ignores the `function_call_output` with the same `call_id`.
  - `custom_tool_call` with `name == "apply_patch"` is parsed via `parse_apply_patch` into `Tool::Patch` / `Write` / `Edit`.
  - `custom_tool_call` with `name == "exec"` is parsed via `parse_codex_exec_js`:
    - A single `tools.exec_command({...})` call → normalized into `Tool::Bash` (or the matching core tool).
    - A single `tools.apply_patch("...")` call → parsed via `parse_apply_patch`.
    - A multi-command script containing core tools (`exec_command`, `apply_patch`, `write_stdin`) → kept as `Tool::Bash` so Clean Handoff does not drop it.
    - A script that only calls MCP/web/auxiliary tools (`tools.mcp__*`, `tools.web__run`, `tools.view_image`, ...) → returned as `Tool::Other` so Clean Handoff filters it out.
- **`FromCommon` & `CodexStore::save`**:
  - `Tool::Bash` → `function_call` with `name: "exec_command"` (`{"cmd": "...", "workdir": "..."}`).
  - `Tool::Write` / `Edit` / `MultiEdit` / `Patch` → `custom_tool_call` with `name: "apply_patch"` (building a `*** Begin Patch ... *** End Patch` patch), with the matching result written as `custom_tool_call_output`.
  - `Tool::Read` / `Tool::Other` → `function_call` (tool name sanitized to the OpenAI convention).
  - If `$CODEX_HOME/state_5.sqlite` already exists, `CodexStore::save` best-effort syncs a row into the `threads` table with `history_mode = "legacy"` so Codex reads directly from the rollout JSONL file.
