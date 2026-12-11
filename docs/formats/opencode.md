# Định dạng Session — OpenCode

> Đối chiếu từ `crates/supercode-core/src/harness/opencode.rs` và `crates/supercode-core/tests/parsers.rs`.
> Phiên bản hỗ trợ: `>= 2.0.0` (verified: `2.4.4`).

---

## 1. Vị trí lưu trữ & Lệnh Resume

- **Cơ sở dữ liệu SQLite**: `~/.local/share/opencode/opencode.db` (ưu tiên lần lượt `$OPENCODE_DB`, `$OPENCODE_DATA/opencode.db`, `$XDG_DATA_HOME/opencode/opencode.db`, rồi mặc định `~/.local/share/opencode/opencode.db`).
- **Định dạng trao đổi JSON (`TextParser`/`TextSerializer`)**: `OpenCodeExport { info, messages }` (tương thích `opencode session export` / `import`).
- **Lệnh resume gốc**: `opencode -s <id>`

---

## 2. Hai Schema SQLite được hỗ trợ

`OpenCodeStore` tự động nhận diện cả 2 thế hệ schema trong `opencode.db`. Khi `discover`, tự động bỏ qua các session đã archive (`time_archived IS NOT NULL`) và các session con của sub-agent (`parent_id IS NOT NULL` khi cột `parent_id` tồn tại):

1. **Schema v1**:
   - `session` (`id`, `directory`, `title`, `version`, `time_created`, `time_updated`, `time_archived`, `model`, `revert`)
   - `message` (`id`, `session_id`, `time_created`, `[time_updated]`, `data` JSON) — sắp xếp `ORDER BY time_created ASC, id ASC`
   - `part` (`id`, `message_id`, `session_id`, `[time_created]`, `[time_updated]`, `data` JSON) — sắp xếp `ORDER BY id ASC`
2. **Schema v2**:
   - `session_v2`
   - `session_message` (`id`, `type`, `data` JSON) — sắp xếp `ORDER BY seq ASC, time_created ASC`
   - `session_part` (`message_id`, `data` JSON) — sắp xếp `ORDER BY ordinal ASC`

---

## 3. Cấu trúc `OpenCodeExport` (`info` + `messages`)

### 3.1. `info` (`OpenCodeSessionInfo`)
- `id` (dạng `ses_...`), `slug`, `directory` (hoặc `location.directory`), `title`, `version`, `model` (`{ id, modelID, providerID }`), `revert` (chứa `messageID` mốc undo), `time: { created, updated }` (epoch milliseconds).

### 3.2. `messages` (`OpenCodeMessageEntry`)
- **V1**: `{"info": { "id", "sessionID", "role", "modelID", "providerID", "finish", "time": {...} }, "parts": [...]}`
- **V2**: object phẳng `{ "id", "type"|"role", "text", "files", "content", "time": {...} }`

### 3.3. Các loại `part` trong mỗi message
- `"text"`: bỏ qua nếu `synthetic: true`; còn lại map sang `Block::Text`.
- `"file"`: nếu `mime` bắt đầu bằng `"image/"` và `url` dạng `data:<mime>;base64,...` → `Block::Image`.
- `"reasoning"`: map sang `Block::Thinking`.
- `"step-start"`: marker đầu lượt assistant (tự thêm khi `FromCommon`).
- `"tool"`:
  - **v1** dùng `tool`, `callID`, `state.output`; **v2** dùng `name` (vd `shell`, `edit`, `read`, `write`), `id`, `state.content`, với input dùng key `path` / `command` / `oldString` / `newString`.
  - `state` chứa `status` (`"completed"` | `"error"`), `input`, `output`/`content`/`error`, `title`, `metadata`, `time`.

---

## 4. Ví dụ JSON `OpenCodeExport` (V1)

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

## 5. Quy tắc chuyển đổi (`ToCommon` & `FromCommon`)

- **`ToCommon`**:
  - **Xử lý `revert`**: trích `messageID` từ `info.revert`; khi duyệt `messages`, gặp đúng `entry.id() == cutoff` thì `break` (loại bỏ các message từ mốc revert trở đi).
  - **Tách part `"tool"`**: mỗi part `"tool"` có `state.status` là `"completed"` hoặc `"error"` được tách thành **2 turn**: `Role::Assistant` (`Block::ToolUse`) nối tiếp ngay bằng `Role::User` (`Block::ToolResult`).
- **`FromCommon` & `OpenCodeStore::save`**:
  - Tìm `Block::ToolResult` ở các turn kế tiếp khớp `id` của `ToolUse` (`find_following_tool_result`) để gộp vào `state` (`completed`/`output` hoặc `error`) của part `"tool"` trong turn `Assistant`.
  - Dùng tên tool viết thường (`bash`, `write`, `edit`, `multiedit`, `patch`, `read`) và key `camelCase` (`filePath`, `oldString`, `newString`, `replaceAll`).
  - Khi ghi vào SQLite, ưu tiên `opencode session import` CLI; nếu fallback sang ghi SQLite trực tiếp (`save_sqlite_direct`), tự động phân nhánh ghi đúng vào schema v2 (`project` + `session_v2` + `session_message` + `session_part`) hoặc v1 (`session` + `message` + `part`) tùy layout của DB.
