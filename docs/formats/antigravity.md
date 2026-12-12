# Định dạng Session — Antigravity CLI (`agy`)

> Đối chiếu từ `crates/x-code-core/src/harness/antigravity.rs`.
> Phiên bản hỗ trợ: `>= 1.5.0` (verified: `1.5.27`).

---

## 1. Vị trí lưu trữ & Phát hiện (Discovery)

- **Thư mục gốc**: `~/.gemini/antigravity-cli/` (có thể override bằng biến môi trường `$ANTIGRAVITY_CLI_DIR`).
- **Các thành phần lưu trữ**:
  - **Index tổng hợp**: `<root>/conversation_summaries.db` (SQLite) — dùng để quét danh sách session nhanh.
  - **State native dạng protobuf**: `<root>/conversations/<cascade-id>.db` — lưu trạng thái step native.
  - **Transcript JSONL**: `<root>/brain/<cascade-id>/.system_generated/logs/transcript.jsonl` — lưu lịch sử step dạng JSONL.
  - **Ảnh đính kèm của user**: `<root>/brain/<cascade-id>/.user_uploaded/uploaded_media_<ts>_<seq>.<ext>` — lưu file ảnh gốc, được tham chiếu qua `media[].uri` trong JSONL và nhúng byte trong protobuf `f9` của `conversations/<cascade-id>.db`.
- **Lệnh resume gốc**: `agy --resume <id>`

---

## 2. Cấu trúc JSONL (`transcript.jsonl`) & Các loại Step (`AntigravityStep`)

Mỗi dòng trong `transcript.jsonl` là một JSON object (`AntigravityStep`). Các step được đánh chỉ mục tuần tự theo `step_index`.

### 2.1. Các trường chính của `AntigravityStep`

| Trường | Mô tả |
| :--- | :--- |
| `step_index` | Chỉ số thứ tự step (`0, 1, 2, ...`) |
| `source` | Nguồn phát sinh (`"USER_EXPLICIT"` hoặc `"MODEL"`) |
| `type` (`step_type`) | Loại step (`"USER_INPUT"`, `"PLANNER_RESPONSE"`, `"GENERIC"`) |
| `status` | Trạng thái thực thi (ví dụ `"DONE"`) |
| `created_at` | ISO-8601 timestamp |
| `model` | Tên model (trên `PLANNER_RESPONSE`) |
| `content` | Nội dung văn bản hoặc kết quả tool |
| `thinking` | Nội dung suy nghĩ/reasoning nội bộ (trên `PLANNER_RESPONSE`) |
| `tool_calls` | Mảng các lời gọi tool `[{ "name": "...", "args": { ... } }]` |
| `media` | Mảng ảnh đính kèm `[{ "mime_type": "image/png", "uri": "/.../uploaded_media_....png" }]` (trên `USER_INPUT`) |
| `cwd`, `session_id`, `title` | Metadata session (thường gắn ở step đầu tiên khi export) |

### 2.2. 3 loại Step chính

1. **User Prompt**: `source: "USER_EXPLICIT"`, `type: "USER_INPUT"`
   - Nội dung prompt nằm trong `content`, được bọc bởi thẻ `<USER_REQUEST>...</USER_REQUEST>`.
2. **Assistant Turn**: `source: "MODEL"`, `type: "PLANNER_RESPONSE"`
   - Chứa `thinking` (tùy chọn), `content` (tùy chọn), `tool_calls` (tùy chọn) và `model`.
3. **Tool Output**: `source: "MODEL"`, `type: "GENERIC"`
   - Chứa kết quả trả về của tool trong `content`.
   - Không mang `tool_use_id` tường minh, mà được ghép theo thứ tự **FIFO** với các `tool_calls` đã phát ra trước đó.

### 2.3. Mapping Tool trong `tool_calls`

> **Lưu ý về encoding**: Các giá trị chuỗi bên trong `args` của Antigravity thường được JSON-encode lồng (double-encoded string) qua `encode_agy_str` / `decode_agy_arg_str`.

| Antigravity Tool (`name`) | Tham số (`args`) | Canonical IR (`Tool`) |
| :--- | :--- | :--- |
| `run_command` | `CommandLine` | `Tool::Bash { command, workdir: None }` |
| `read_file` | `Path` | `Tool::Read { file_path, offset: None, limit: None }` |
| `write_file` | `Path`, `Content` | `Tool::Write { file_path, content }` |
| `edit_file` (1 edit) | `Path`, `Target`, `Replacement` | `Tool::Edit { file_path, old_string, new_string, replace_all: false }` |
| `edit_file` (nhiều edit) | `Path`, `Edits` (`[{"Target", "Replacement"}]`) | `Tool::MultiEdit { file_path, edits }` |
| `apply_patch` | `patch`, `files` | `Tool::Patch { patch, files }` |
| Khác (`*`) | `args` | `Tool::Other { name, input }` |

---

## 3. Ví dụ JSONL

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-08-10T12:00:00Z","content":"<USER_REQUEST>\nFix login timeout bug\n</USER_REQUEST>","cwd":"/repo/app","session_id":"agy-ses-1","title":"Fix Auth Middleware"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-08-10T12:00:20Z","model":"gemini-2.5-pro","thinking":"Checking auth.rs timeout config.","content":"Increasing timeout to 30s.","tool_calls":[{"name":"edit_file","args":{"Path":"\"/repo/app/auth.rs\"","Target":"\"5\"","Replacement":"\"30\""}}]}
{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-08-10T12:00:22Z","content":"Edited /repo/app/auth.rs"}
{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-08-10T12:00:25Z","model":"gemini-2.5-pro","content":"Updated timeout to 30s."}
```

---

## 4. Quy tắc chuyển đổi (`ToCommon` & `FromCommon`)

- **`ToCommon`**:
  - `USER_INPUT`: Trích xuất phần text nằm giữa `<USER_REQUEST>` và `</USER_REQUEST>` (nếu không có cặp thẻ thì lấy nguyên nội dung đã trim). Nếu có `media`, đọc file ảnh từ `uri` (hoặc dùng `data` inline nếu có) và mã hóa base64 thành `Block::Image`.
  - `PLANNER_RESPONSE`: Chuyển `thinking` → `Block::Thinking`, `content` → `Block::Text`, mỗi phần tử trong `tool_calls` → `Block::ToolUse` với `id` sinh dạng `agy-call-<step_index>-<call_idx>` và đẩy vào hàng đợi `pending_calls`. `stop_reason` là `ToolUse` nếu có `tool_calls`, ngược lại là `EndTurn`.
  - `GENERIC`: Lấy `tool_use_id` từ đầu hàng đợi `pending_calls` (FIFO); nếu hàng đợi rỗng thì sinh fallback `agy-orphan-<seq>`. Tự nhận diện `is_error` qua `detect_generic_error()` (chuỗi bắt đầu bằng `"Error"` hoặc chứa `"Command exited with code N"` với `N != 0`).
- **`FromCommon`**:
  - Turn `Role::User`: mỗi `Block::ToolResult` tạo 1 step `MODEL` / `GENERIC`; các `Block::Text` (không rỗng) và `Block::Image` được gộp thành step `USER_EXPLICIT` / `USER_INPUT` (text bọc trong `<USER_REQUEST>...\n</USER_REQUEST>`, ảnh lưu xuống `.user_uploaded/` và ghi đồng thời vào `media` trong `transcript.jsonl` + field `f9` trong protobuf `conversations/<cascade-id>.db`).
  - Turn `Role::Assistant`: gom `Block::Thinking`, `Block::Text`, `Block::ToolUse` thành 1 step `MODEL` / `PLANNER_RESPONSE`.
  - Gắn `session_id`, `cwd`, và `title` vào step đầu tiên trong `steps`.
