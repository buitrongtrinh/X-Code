# Định dạng Session — Claude Code

> Đối chiếu từ `crates/supercode-core/src/harness/claude_code.rs` và `crates/supercode-core/tests/parsers.rs`.
> Phiên bản hỗ trợ: `>= 2.1.0` (verified: `2.1.335`).

---

## 1. Vị trí lưu trữ & Phát hiện (Discovery)

- **Thư mục gốc**: `~/.claude/projects/<encoded-cwd>/<uuid>.jsonl` (có thể override bằng biến môi trường `$CLAUDE_CONFIG_DIR/projects`).
- **Lệnh resume gốc**: `claude --resume <id>`
- **Quy tắc quét (`ClaudeStore::discover`)**:
  - Quét các file `.jsonl` dưới thư mục project.
  - Bỏ qua các thư mục phụ `subagents/` và `tool-results/`.

---

## 2. Cấu trúc JSONL & Các loại Record

Mỗi dòng trong file là một JSON object (`ClaudeRecord`). Các record hội thoại liên kết với nhau thành cây DAG thông qua `uuid` và `parentUuid` (khi người dùng `/rewind`, Claude Code append nhánh mới trỏ `parentUuid` về một node cũ).

### 2.1. Record Metadata / Header
- **`summary`**: `{"type": "summary", "summary": "<title>", "leafUuid": "<uuid>"}` — đặt ở dòng đầu khi SuperCode xuất session mới để `claude --resume` hiển thị đúng tiêu đề và xác định nhánh active.
- **`custom-title` / `ai-title` / `agent-name`**: Tiêu đề tùy chỉnh (`customTitle`), tiêu đề AI tự sinh (`aiTitle`/`title`), hoặc tên agent (`agentName`).
- **`system` (`subtype: "compact_boundary"`, ...)**: Các record hệ thống đánh dấu ranh giới nén ngữ cảnh (`/compact`) hoặc thông tin hook/turn (`turn_duration`, `stop_hook_summary`, `away_summary`).

### 2.2. Record Hội thoại (`type`: `"user"` | `"assistant"`)

| Trường | Mô tả |
| :--- | :--- |
| `type` | `"user"` hoặc `"assistant"` |
| `uuid` | ID của record |
| `parentUuid` | ID của record cha (`null` ở root) |
| `sessionId` | Session ID |
| `timestamp` | ISO-8601 timestamp |
| `cwd`, `gitBranch`, `version` | Metadata môi trường làm việc |
| `isCompactSummary`, `isSidechain`, `isMeta`, `isVisibleInTranscriptOnly` | Các cờ boolean đánh dấu bản tóm tắt nén, nhánh phụ, message hệ thống tự inject (`isMeta`), hoặc chỉ hiển thị trong transcript; record có bất kỳ cờ nào trong 4 cờ này `true` sẽ bị bỏ qua khi lấy hội thoại và `title` |
| `message` | Payload chứa `role`, `model` (assistant), `stop_reason` (assistant), và `content` |

### 2.3. Các dạng Block trong `message.content`
`message.content` có thể là `String` (với user prompt đơn giản) hoặc mảng các block:
- `{"type": "text", "text": "..."}`
- `{"type": "thinking", "thinking": "...", "signature": "..."}`
- `{"type": "tool_use", "id": "...", "name": "Write|Edit|MultiEdit|ApplyPatch|Bash|Read|...", "input": {...}}`
- `{"type": "tool_result", "tool_use_id": "...", "content": "...", "is_error": true}`
- `{"type": "image", "source": {"type": "base64", "media_type": "...", "data": "..."}}`

---

## 3. Ví dụ JSONL

```jsonl
{"type":"summary","summary":"Fix Auth Middleware","leafUuid":"u5"}
{"type":"custom-title","customTitle":"Fix Auth Middleware"}
{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:00Z","cwd":"/repo/app","gitBranch":"main","version":"2.1.0","message":{"role":"user","content":"Fix login timeout bug"}}
{"type":"assistant","uuid":"u2","parentUuid":"u1","sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:20Z","message":{"role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"Increasing timeout to 30s."},{"type":"tool_use","id":"toolu_edit","name":"Edit","input":{"file_path":"/repo/app/auth.rs","old_string":"5","new_string":"30"}}],"stop_reason":"tool_use"}}
{"type":"user","uuid":"u5","parentUuid":"u2","sessionId":"ses-claude-1","timestamp":"2026-08-10T12:00:22Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_edit","content":"Edited /repo/app/auth.rs"}]}}
```

---

## 4. Quy tắc chuyển đổi (`ToCommon` & `FromCommon`)

- **`ToCommon`**:
  - Lọc bỏ record có `isCompactSummary == true`, `isSidechain == true`, `isMeta == true`, hoặc `isVisibleInTranscriptOnly == true` (nhưng vẫn giữ nguyên các node này trong đồ thị `tree::active_branch_indices` để không làm đứt chuỗi `parentUuid`).
  - Gọi `tree::active_branch_indices` để chọn conversational leaf có timestamp mới nhất và lần ngược `parentUuid` về gốc, loại bỏ các nhánh đã bị `/rewind`. *(Lưu ý: `system` `compact_boundary` hiện được bỏ qua như node phi hội thoại nên chuỗi vẫn nối xuyên qua về gốc.)*
- **`FromCommon`**:
  - Nếu `meta.id` không phải UUID hợp lệ thì sinh `Uuid::new_v4()`.
  - Sinh `uuid` xác định cho từng turn bằng `det_uuid(&session_id, "claude-turn", idx)`.
  - Chuẩn hóa `tool_use.id` qua `sanitize_tool_id` (chỉ giữ ký tự ASCII alphanumeric, `_`, `-`; nếu rỗng sinh `toolu_<hex>`).
  - Khi chuyển chéo từ agent khác (`!same_harness`), xóa `model` và `cli_version` về `None`.
  - Nếu có `meta.title`, chèn thêm record `{"type": "summary", ...}` ở đầu file trỏ `leafUuid` tới turn cuối cùng.
