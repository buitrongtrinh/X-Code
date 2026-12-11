# Định dạng Session — Command Code

> Đối chiếu từ `crates/supercode-core/src/harness/command_code.rs` và `crates/supercode-core/tests/parsers.rs`.
> Phiên bản hỗ trợ: `>= 1.93.5` (verified: `1.94.0`).

---

## 1. Vị trí lưu trữ & Sidecar Metadata

- **File transcript**: `~/.commandcode/projects/<slug>/<session-id>.jsonl`
- **File sidecar metadata**: `~/.commandcode/projects/<slug>/<session-id>.meta.json`
- **Lệnh resume gốc**: `cmd --session <path>`

### Cấu trúc `<session-id>.meta.json` (`CommandCodeSidecarMeta`)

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
*(Trường `title` hỗ trợ alias `name`; `gitBranch` hỗ trợ alias `git_branch` khi đọc.)*

---

## 2. Cấu trúc JSONL (V3, Pi-style & V2)

`CommandCode` đọc được cả **V3**, **Pi-style**, và **V2**, nhưng khi ghi (`FromCommon`) luôn xuất định dạng **V3** sạch.

### 2.1. Format V3 (hiện tại)
- **Dòng 1 (header)**: `{"type": "session", "version": 3, "id": "...", "timestamp": "...", "cwd": "..."}`
- **Các dòng entry (cây DAG qua `id` / `parentId`)**:
  - `type`: `"message"` (hoặc `"user"` / `"assistant"`, cùng các node bookkeeping như `"model_change"` vẫn giữ `id`/`parentId` để không gãy chuỗi cây).
  - `id`: chuỗi ID node (khi `FromCommon` ghi ra 8 ký tự hex lấy từ `det_uuid`).
  - `parentId`: ID của node cha (`null` ở root).
  - `timestamp`, `model` (tùy chọn).
  - `message`: `{"role": "user" | "assistant" | "toolResult", "content": [...]}`.
    - Với `Block::ToolResult`, V3 serialize `content` dạng mảng: `[{"type": "text", "text": "..."}]`.
    - Hỗ trợ đọc cả block kiểu Anthropic (`tool_use` / `tool_result`) lẫn Pi-style (`toolCall` với `arguments`, `role: "toolResult"` với `toolCallId` và `isError`).

### 2.2. Format V2 (legacy Vercel AI SDK — chỉ đọc)
- Không có trường top-level `type`, thay bằng top-level `role: "user" | "assistant" | "tool"` và `content` (`tool-call` / `tool-result`).

---

## 3. Ví dụ JSONL (V3 / Pi-style)

```jsonl
{"type":"session","version":3,"id":"cmd-01hx","timestamp":"2026-08-10T14:00:00Z","cwd":"/repo/app"}
{"type":"message","id":"n1","parentId":null,"timestamp":"2026-08-10T14:00:01Z","message":{"role":"user","content":"Add healthcheck endpoint"}}
{"type":"model_change","id":"n_mc","parentId":"n1","timestamp":"2026-08-10T14:00:10Z","modelId":"qwen3-coder"}
{"type":"message","id":"n2","parentId":"n_mc","timestamp":"2026-08-10T14:00:11Z","message":{"role":"assistant","model":"qwen3-coder","stopReason":"toolUse","content":[{"type":"thinking","thinking":"internal reasoning"},{"type":"toolCall","id":"tc_write","name":"write","arguments":{"path":"/repo/app/health.rs","content":"pub fn ok() -> bool { true }"}}]}}
{"type":"message","id":"n3","parentId":"n2","timestamp":"2026-08-10T14:00:13Z","message":{"role":"toolResult","toolCallId":"tc_write","content":"wrote health.rs","isError":false}}
{"type":"message","id":"n4","parentId":"n3","timestamp":"2026-08-10T14:00:15Z","message":{"role":"assistant","model":"qwen3-coder","stopReason":"stop","content":[{"type":"text","text":"Added healthcheck in health.rs."}]}}
```

---

## 4. Quy tắc chuyển đổi (`ToCommon` & `FromCommon`)

- **`ToCommon`**:
  - Dùng `tree::active_branch_indices` (chung với Claude Code) để lần từ conversational leaf mới nhất qua `parentId` (đi xuyên qua các node bookkeeping như `model_change`) về gốc, loại bỏ nhánh bị `/rewind`.
  - Các entry `role: "toolResult" | "tool_result" | "tool"` được chuẩn hóa thành `Message { role: Role::User, content: [Block::ToolResult { ... }] }`.
- **`FromCommon`**:
  - Luôn sinh header `version: 3`, các entry `type: "message"` nối chuỗi tuyến tính bằng `id` (8-hex) và `parentId`, kèm sidecar `.meta.json`.
  - Khi chuyển chéo từ agent khác (`!same_harness`), xóa `model` và `cli_version` về `None`.
