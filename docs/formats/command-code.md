# Session Format — Command Code

> Cross-checked against `crates/x-code-core/src/harness/command_code.rs` and `crates/x-code-core/tests/parsers.rs`.
> Supported versions: `>= 1.93.5` (verified: `1.96.1`).

---

## 1. Storage Location & Sidecar Metadata

- **Transcript file**: `~/.commandcode/projects/<slug>/<session-id>.jsonl`
- **Sidecar metadata file**: `~/.commandcode/projects/<slug>/<session-id>.meta.json`
- **Native resume command**: `cmd --session <path>`

### `<session-id>.meta.json` Structure (`CommandCodeSidecarMeta`)

```json
{
  "id": "cmd-01hx",
  "title": "Add healthcheck endpoint",
  "model": "qwen3-coder",
  "cwd": "/repo/app",
  "gitBranch": "main",
  "createdAt": "2026-08-10T14:00:00.000Z"
}
```
*(On read, `title` also accepts the alias `name`, and `gitBranch` accepts `git_branch`.)*

---

## 2. JSONL Structure (V3, Pi-style & V2)

`CommandCode` reads **V3**, **Pi-style**, and **V2**, but always writes clean **V3** (`FromCommon`).

### 2.1. V3 Format (current)
- **Line 1 (header)**: `{"type": "session", "version": 3, "id": "...", "timestamp": "...", "cwd": "..."}`
- **Entry lines (DAG via `id` / `parentId`)**:
  - `type`: `"message"` (or `"user"` / `"assistant"`; bookkeeping nodes such as `"model_change"` also carry `id`/`parentId` so the tree chain stays intact).
  - `id`: node ID string (`FromCommon` writes 8 hex characters derived from `det_uuid`).
  - `parentId`: parent node ID (`null` at the root).
  - `timestamp`, `model` (optional).
  - `message`: `{"role": "user" | "assistant" | "toolResult", "content": [...]}`.
    - For `Block::ToolResult`, V3 serializes `content` as an array: `[{"type": "text", "text": "..."}]`.
    - Both Anthropic-style blocks (`tool_use` / `tool_result`) and Pi-style blocks (`toolCall` with `arguments`, `role: "toolResult"` with `toolCallId` and `isError`) are supported on read.

### 2.2. V2 Format (legacy Vercel AI SDK — read only)
- No top-level `type` field; instead a top-level `role: "user" | "assistant" | "tool"` and `content` (`tool-call` / `tool-result`).

---

## 3. JSONL Example (V3 / Pi-style)

```jsonl
{"type":"session","version":3,"id":"cmd-01hx","timestamp":"2026-08-10T14:00:00Z","cwd":"/repo/app"}
{"type":"message","id":"n1","parentId":null,"timestamp":"2026-08-10T14:00:01Z","message":{"role":"user","content":"Add healthcheck endpoint"}}
{"type":"model_change","id":"n_mc","parentId":"n1","timestamp":"2026-08-10T14:00:10Z","modelId":"qwen3-coder"}
{"type":"message","id":"n2","parentId":"n_mc","timestamp":"2026-08-10T14:00:11Z","message":{"role":"assistant","model":"qwen3-coder","stopReason":"toolUse","content":[{"type":"thinking","thinking":"internal reasoning"},{"type":"toolCall","id":"tc_write","name":"write","arguments":{"path":"/repo/app/health.rs","content":"pub fn ok() -> bool { true }"}}]}}
{"type":"message","id":"n3","parentId":"n2","timestamp":"2026-08-10T14:00:13Z","message":{"role":"toolResult","toolCallId":"tc_write","content":"wrote health.rs","isError":false}}
{"type":"message","id":"n4","parentId":"n3","timestamp":"2026-08-10T14:00:15Z","message":{"role":"assistant","model":"qwen3-coder","stopReason":"stop","content":[{"type":"text","text":"Added healthcheck in health.rs."}]}}
```

---

## 4. Conversion Rules (`ToCommon` & `FromCommon`)

- **`ToCommon`**:
  - Uses `tree::active_branch_indices` (shared with Claude Code) to walk from the newest conversational leaf through `parentId` (passing through bookkeeping nodes such as `model_change`) back to the root, dropping branches abandoned via `/rewind`.
  - Entries with `role: "toolResult" | "tool_result" | "tool"` are normalized into `Message { role: Role::User, content: [Block::ToolResult { ... }] }`.
- **`FromCommon`**:
  - Always writes a `version: 3` header and `type: "message"` entries chained linearly by `id` (8-hex) and `parentId`, plus a `.meta.json` sidecar.
  - When converting from another agent (`!same_harness`), reset `model` and `cli_version` to `None`.
