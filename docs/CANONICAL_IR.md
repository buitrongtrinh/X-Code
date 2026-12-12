# X-Code — Đặc tả Canonical IR (`Transcript<Common>`)

> Tài liệu này mô tả chính xác biểu diễn trung gian chuẩn hóa (**Canonical IR**) và tầng **Clean Handoff Sanitizer** dựa trên `crates/x-code-core/src/ir.rs`, `traits.rs`, `handoff.rs` và `tree.rs`.

---

## 1. Luồng chuyển đổi qua Canonical IR

Mọi thao tác chuyển đổi chéo giữa 2 agent `A -> B` đều đi qua `Transcript<Common>` qua hàm `convert::<A, B>(transcript, policy)` trong `traits.rs`:

```text
Transcript<A> ──(A::to_common)──▶ Transcript<Common> ──(handoff::apply)──▶ Transcript<Common> ──(B::from_common)──▶ Transcript<B>
```

Cấu trúc `Transcript<H>` được tham số hóa theo marker trait `Harness`:

```rust
pub struct Transcript<H: Harness = Common> {
    pub meta: Meta,
    pub body: H::Body, // Với Common, H::Body = Vec<Message>
}
```

---

## 2. Cấu trúc dữ liệu `Transcript<Common>` (`ir.rs`)

### 2.1. `Meta` — Metadata cấp session

| Trường | Kiểu | Ghi chú |
| :--- | :--- | :--- |
| `id` | `String` | Session ID từ harness nguồn (hoặc UUID mới khi ghi sang harness khác) |
| `source_harness` | `Option<HarnessId>` | `claude_code` \| `codex` \| `opencode` \| `command_code` \| `antigravity` |
| `timestamp` | `DateTime<Utc>` | Thời điểm bắt đầu session |
| `cwd` | `Option<String>` | Thư mục làm việc của session |
| `git_branch` | `Option<String>` | Nhánh Git đang active (nếu có) |
| `title` | `Option<String>` | Tiêu đề/tóm tắt; `effective_title()` lấy `title` hoặc dòng đầu tiên của user prompt đầu tiên (tối đa 72 ký tự) |
| `model` | `Option<String>` | Model chính được ghi nhận |
| `cli_version` | `Option<String>` | Phiên bản CLI tạo session |

### 2.2. `Message`, `Role`, `StopReason`

- **`Message`**:
  - `role: Role` (`user` | `assistant`) — Theo quy ước Anthropic Messages, `Block::ToolResult` luôn nằm trên turn `Role::User`.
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

### 2.3. `Block` — 5 đơn vị nội dung trong `Message`

Serialize với tag `"type"` (`snake_case`):

1. **`Text`**: `{ "type": "text", "text": "..." }` — Prompt người dùng hoặc nội dung trả lời của assistant.
2. **`Thinking`**: `{ "type": "thinking", "text": "..." }` — Suy nghĩ/reasoning nội bộ (bị lọc mặc định trong Clean Handoff).
3. **`ToolUse`**: `{ "type": "tool_use", "id": "...", "tool": <Tool> }` — Lời gọi tool trên turn `Role::Assistant`.
4. **`ToolResult`**: `{ "type": "tool_result", "tool_use_id": "...", "content": <ToolOutput>, "is_error": bool }` — Kết quả tool trên turn `Role::User`. `ToolOutput` là `Text(String)` hoặc `Json(Value)` (`#[serde(untagged)]`).
5. **`Image`**: `{ "type": "image", "media_type": "image/png", "data": "<base64>" }` — Ảnh inline dạng base64.

### 2.4. `Tool` — 10 variant chuẩn hóa

Serialize với tag `"kind"` (`snake_case`):

| Variant | Trường dữ liệu | Nhóm |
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
| `Other` | `name: String`, `input: Value` | Non-core (MCP/custom/subagent) |

- **`normalize_tool(name, input)`**: Chuẩn hóa tên tool và key input bất kể `snake_case` hay `camelCase` (`file_path`/`filePath`/`path`, `old_string`/`oldString`/`old_text`, `cmd`/`command`, mảng shell `["bash", "-lc", "..."]`, ...).
- **`Tool::to_claude_shape(&self)`**: Trả về `(name, json_object_input)` theo chuẩn `snake_case` của Anthropic/Claude (`Write`, `Edit`, `MultiEdit`, `ApplyPatch`, `Bash`, `Read`).

### 2.5. Ví dụ JSON của `Transcript<Common>`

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

### 3.1. `HandoffPolicy` (giá trị mặc định `clean_handoff()`)

| Trường | Mặc định | Ý nghĩa |
| :--- | :--- | :--- |
| `keep_thinking` | `false` | Giữ hay bỏ `Block::Thinking` (`--keep-thinking`) |
| `keep_non_core_tools` | `false` | Giữ hay bỏ `Tool::Other` (`--keep-non-core-tools`) |
| `keep_read_tools` | `true` | Giữ hay bỏ `Tool::Read` (tắt bằng `--edits-only`) |
| `keep_web_tools` | `true` | Giữ hay bỏ `Tool::WebSearch` và `Tool::WebFetch` (tắt bằng `--no-web-tools`) |
| `keep_todo_tools` | `true` | Giữ hay bỏ `Tool::Todo` (tắt bằng `--no-todo-tools`) |
| `repair_orphan_tool_uses` | `true` | Chèn `ToolResult { is_error: true, content: "[interrupted]" }` nếu `ToolUse` bị ngắt giữa chừng |
| `merge_adjacent_roles` | `true` | Gộp các `Message` liền kề có cùng `Role` sau khi lọc |

### 3.2. Quy trình `handoff::apply(transcript, policy)`

1. Xác định tập `kept_tool_ids` dựa trên `policy.allows_tool(tool)`.
2. Lọc từng `Block` trong mỗi `Message`: giữ `Text`, `Image`, `Thinking` (nếu `keep_thinking`), `ToolUse` (nếu `id` thuộc `kept_tool_ids`), `ToolResult` (chỉ khi `tool_use_id` thuộc `kept_tool_ids`).
3. Loại bỏ `Message` bị rỗng `content`.
4. Vá `ToolUse` mồ côi (chưa có `ToolResult` tương ứng) bằng `ToolResult` tổng hợp `[interrupted]` trên turn `Role::User`, đồng thời loại bỏ `ToolResult` mồ côi.
5. Nếu `merge_adjacent_roles == true`, gộp các turn liên tiếp cùng `Role` để đảm bảo cấu trúc hội thoại hợp lệ.

---

## 4. Bảng tổng hợp Mapping Block & Tool giữa 5 Agent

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
| `Block::ToolResult` | `tool_result` (`content` string) | `function_call_output` / `custom_tool_call_output` / `exec_command_end` | `tool_result` (`content`: `[{"type":"text","text":...}]`) | Gộp trong `part.state` (`output`/`error`) | `GENERIC` (`source: "MODEL"`, ghép FIFO theo `tool_calls`) |
