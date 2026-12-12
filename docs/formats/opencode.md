# Session Format — OpenCode

> Cross-checked against `crates/x-code-core/src/harness/opencode.rs` and `crates/x-code-core/tests/parsers.rs`.
> Supported versions: `>= 2.0.0` (verified: `2.5.1`).

---

## 1. Storage Location & Resume Command

- **SQLite database**: `~/.local/share/opencode/opencode.db` (resolved in order from `$OPENCODE_DB`, `$OPENCODE_DATA/opencode.db`, `$XDG_DATA_HOME/opencode/opencode.db`, then the default `~/.local/share/opencode/opencode.db`).
- **JSON interchange format (`TextParser`/`TextSerializer`)**: `OpenCodeExport { info, messages }` (compatible with `opencode session export` / `import`).
- **Native resume command**: `opencode -s <id>`

---

## 2. The Two Supported SQLite Schemas

`OpenCodeStore` auto-detects both schema generations in `opencode.db`. During `discover`, it skips archived sessions (`time_archived IS NOT NULL`) and sub-agent child sessions (`parent_id IS NOT NULL` when the `parent_id` column exists):

1. **Schema v1**:
   - `session` (`id`, `directory`, `title`, `version`, `time_created`, `time_updated`, `time_archived`, `model`, `revert`)
   - `message` (`id`, `session_id`, `time_created`, `[time_updated]`, `data` JSON) — ordered by `ORDER BY time_created ASC, id ASC`
   - `part` (`id`, `message_id`, `session_id`, `[time_created]`, `[time_updated]`, `data` JSON) — ordered by `ORDER BY id ASC`
2. **Schema v2**:
   - `session_v2`
   - `session_message` (`id`, `type`, `data` JSON) — ordered by `ORDER BY seq ASC, time_created ASC`
   - `session_part` (`message_id`, `data` JSON) — ordered by `ORDER BY ordinal ASC`

---

## 3. `OpenCodeExport` Structure (`info` + `messages`)

### 3.1. `info` (`OpenCodeSessionInfo`)
- `id` (`ses_...`), `slug`, `directory` (or `location.directory`), `title`, `version`, `model` (`{ id, modelID, providerID }`), `revert` (holds the undo-point `messageID`), `time: { created, updated }` (epoch milliseconds).

### 3.2. `messages` (`OpenCodeMessageEntry`)
- **V1**: `{"info": { "id", "sessionID", "role", "modelID", "providerID", "finish", "time": {...} }, "parts": [...]}`
- **V2**: flat object `{ "id", "type"|"role", "text", "files", "content", "time": {...} }`

### 3.3. `part` Types in Each Message
- `"text"`: skipped if `synthetic: true`; otherwise mapped to `Block::Text`.
- `"file"`: if `mime` starts with `"image/"` and `url` is a `data:<mime>;base64,...` URL → `Block::Image`.
- `"reasoning"`: mapped to `Block::Thinking`.
- `"step-start"`: marker at the start of an assistant step (added automatically by `FromCommon`).
- `"tool"`:
  - **v1** uses `tool`, `callID`, `state.output`; **v2** uses `name` (e.g. `shell`, `edit`, `read`, `write`), `id`, `state.content`, with input keys `path` / `command` / `oldString` / `newString`.
  - `state` contains `status` (`"completed"` | `"error"`), `input`, `output`/`content`/`error`, `title`, `metadata`, `time`.

---

## 4. `OpenCodeExport` JSON Example (V1)

```json
{
  "info": {
    "id": "ses_oc_1",
    "slug": "superresume-1a2b3c4d",
    "directory": "/repo/app",
    "title": "Refactor parser",
    "version": "0.9.0",
    "revert": { "messageID": "msg_3" },
    "time": { "created": 1778834700000, "updated": 1778834705000 }
  },
  "messages": [
    {
      "info": { "id": "msg_1", "sessionID": "ses_oc_1", "role": "user", "time": { "created": 1778834701000 } },
      "parts": [
        { "id": "p_1", "type": "text", "text": "Rename foo to bar" }
      ]
    },
    {
      "info": { "id": "msg_2", "sessionID": "ses_oc_1", "role": "assistant", "modelID": "claude-sonnet-4-6", "finish": "stop", "time": { "created": 1778834702000 } },
      "parts": [
        { "id": "p_step", "type": "step-start" },
        {
          "id": "p_5",
          "type": "tool",
          "tool": "edit",
          "callID": "c_edit",
          "state": {
            "status": "completed",
            "input": { "filePath": "/repo/app/a.rs", "oldString": "foo", "newString": "bar" },
            "output": "ok"
          }
        },
        { "id": "p_6", "type": "text", "text": "Renamed foo to bar in a.rs." }
      ]
    }
  ]
}
```

---

## 5. Conversion Rules (`ToCommon` & `FromCommon`)

- **`ToCommon`**:
  - **`revert` handling**: extract `messageID` from `info.revert`; while iterating `messages`, `break` as soon as `entry.id() == cutoff` (dropping every message from the revert point onward).
  - **Splitting `"tool"` parts**: each `"tool"` part whose `state.status` is `"completed"` or `"error"` is split into **2 turns**: `Role::Assistant` (`Block::ToolUse`) immediately followed by `Role::User` (`Block::ToolResult`).
- **`FromCommon` & `OpenCodeStore::save`**:
  - Find the `Block::ToolResult` in following turns that matches the `ToolUse` `id` (`find_following_tool_result`) and merge it into the `state` (`completed`/`output` or `error`) of the `"tool"` part on the `Assistant` turn.
  - Use lowercase tool names (`bash`, `write`, `edit`, `multiedit`, `patch`, `read`) and `camelCase` keys (`filePath`, `oldString`, `newString`, `replaceAll`).
  - When writing to SQLite, prefer the `opencode session import` CLI; when falling back to direct SQLite writes (`save_sqlite_direct`), automatically write to the matching schema — v2 (`project` + `session_v2` + `session_message` + `session_part`) or v1 (`session` + `message` + `part`) — depending on the DB layout.
