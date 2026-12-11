# Định dạng Session — Codex CLI

> Đối chiếu từ `crates/supercode-core/src/harness/codex.rs` và `crates/supercode-core/tests/parsers.rs`.
> Phiên bản hỗ trợ: `>= 0.149.0` (verified: `0.173.0`).

---

## 1. Vị trí lưu trữ & Phát hiện (Discovery)

- **Thư mục rollout**: `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl` (mặc định `~/.codex/sessions/...`).
- **Rollout cũ & Archived**: File cũ hơn 7 ngày được nén thành `.jsonl.zst` (SuperCode tự giải nén qua `zstd` khi đọc), đồng thời quét thêm `$CODEX_HOME/archived_sessions/`.
- **Index tiêu đề & SQLite state**:
  - `$CODEX_HOME/session_index.jsonl` lưu tiêu đề của các session.
  - `$CODEX_HOME/state_5.sqlite` (bảng `threads`) lưu index metadata (`id`, `rollout_path`, `cwd`, `title`, `history_mode`, `sandbox_policy`, `model_provider`, ...).
- **Lệnh resume gốc**: `codex resume <id>`

---

## 2. Cấu trúc JSONL (`RolloutLine`)

Codex CLI lưu session theo mạch thẳng (không phải cây DAG). Mỗi dòng là một `RolloutLine`:

```json
{
  "timestamp": "2026-08-10T13:00:00.000Z",
  "type": "<item_type>",
  "payload": { }
}
```

### 2.1. Các `item_type` chính

1. **`session_meta`**:
   - Chứa `id`, `timestamp`, `cwd`, `originator` (`"codex_cli_rs"`), `cli_version`, `source` (`"cli"`), `model_provider` (`"openai"`), `base_instructions: null`, và `git: { "branch": "..." }`.
2. **`turn_context`**:
   - Chứa `turn_id` và `model`, dùng để cập nhật model hiện hành cho các turn `Assistant` phía sau.
3. **`response_item`** (phân loại theo `payload.type`):
   - `"message"`: `role` (`user` | `assistant`), `content` gồm `{"type": "input_text", "text": "..."}`, `{"type": "output_text", "text": "..."}`, hoặc `{"type": "input_image", "image_url": "data:<mime>;base64,<data>"}`.
   - `"reasoning"`: `{"type": "reasoning", "summary": [{"type": "summary_text", "text": "..."}], "encrypted_content": null}` → map sang `Block::Thinking`.
   - `"function_call"`: `{"type": "function_call", "name": "...", "arguments": "<json-string>", "call_id": "..."}`.
   - `"function_call_output"`: `{"type": "function_call_output", "call_id": "...", "output": "..."}`.
   - `"custom_tool_call"`:
     - `name: "apply_patch"` (`input: "*** Begin Patch\n..."`, `call_id`).
     - `name: "exec"` (JS code-mode trên Codex bản mới, `input` là đoạn script JavaScript gọi `tools.exec_command(...)`, `tools.apply_patch(...)`, `tools.write_stdin(...)`, hoặc MCP/web tool `tools.mcp__*`, `tools.web__run`, ...).
   - `"custom_tool_call_output"`: `call_id` và `output` dạng JSON string `{"output": "...", "metadata": {"exit_code": 0, "duration_seconds": 0.0}}` **hoặc** mảng block `[{"type": "input_text", "text": "Script completed\n..."}, ...]` (báo lỗi khi bắt đầu bằng `"Script failed"` hoặc `"Error:"`).
4. **`event_msg`**:
   - Khi `payload.type == "exec_command_end"`, mang `call_id`, `aggregated_output` (hoặc `stdout`), và `exit_code`.

---

## 3. Ví dụ JSONL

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

## 4. Quy tắc chuyển đổi (`ToCommon` & `FromCommon`)

- **`ToCommon`**:
  - Bỏ qua các user text chứa `<environment_context>...</environment_context>` hệ thống chèn sẵn.
  - Chống trùng output lệnh shell: nếu một `call_id` có `event_msg` (`exec_command_end`), SuperCode dùng kết quả đó và bỏ qua `function_call_output` trùng `call_id`.
  - `custom_tool_call` với `name == "apply_patch"` được parse qua `parse_apply_patch` thành `Tool::Patch` / `Write` / `Edit`.
  - `custom_tool_call` với `name == "exec"` được parse qua `parse_codex_exec_js`:
    - Lời gọi đơn lẻ `tools.exec_command({...})` → chuẩn hóa thành `Tool::Bash` (hoặc core tool tương ứng).
    - Lời gọi đơn lẻ `tools.apply_patch("...")` → parse qua `parse_apply_patch`.
    - Script nhiều lệnh có chứa core tool (`exec_command`, `apply_patch`, `write_stdin`) → giữ lại dưới dạng `Tool::Bash` để không bị Clean Handoff xóa mất.
    - Script chỉ gọi MCP/web/tool phụ (`tools.mcp__*`, `tools.web__run`, `tools.view_image`, ...) → trả về `Tool::Other` để Clean Handoff lọc bỏ.
- **`FromCommon` & `CodexStore::save`**:
  - `Tool::Bash` → `function_call` với `name: "exec_command"` (`{"cmd": "...", "workdir": "..."}`).
  - `Tool::Write` / `Edit` / `MultiEdit` / `Patch` → `custom_tool_call` với `name: "apply_patch"` (tự dựng patch `*** Begin Patch ... *** End Patch`) và kết quả tương ứng dùng `custom_tool_call_output`.
  - `Tool::Read` / `Tool::Other` → `function_call` (tên tool được sanitize theo chuẩn OpenAI).
  - Nếu `$CODEX_HOME/state_5.sqlite` đã tồn tại, `CodexStore::save` tự đồng bộ best-effort một dòng vào bảng `threads` với `history_mode = "legacy"` để Codex đọc trực tiếp từ file rollout JSONL.
