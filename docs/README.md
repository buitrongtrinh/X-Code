# X-Code — Tài liệu Kỹ thuật

Thư mục `docs/` chứa đặc tả kiến trúc, mô hình **Canonical IR (`Transcript<Common>`)**, và cấu trúc lưu trữ session native của 5 coding agent được hỗ trợ trong `x-code-core`.

---

## Danh mục tài liệu

| Tài liệu | Nội dung chính |
| :--- | :--- |
| [DESIGN.md](./DESIGN.md) | Kiến trúc tổng thể Hub-and-Spoke, 4 nhóm trait cốt lõi, Clean Handoff, trải nghiệm CLI/TUI/PTY Hot-Switch (`Ctrl+]`), `/superresume` và cấu trúc workspace. |
| [CANONICAL_IR.md](./CANONICAL_IR.md) | Đặc tả chi tiết Canonical IR (`Meta`, `Message`, `Block`, `Tool`), cơ chế `HandoffPolicy` / `handoff::apply()`, và bảng mapping đầy đủ cho 5 agent. |
| [IMPLEMENTATION_PLAN.md](./IMPLEMENTATION_PLAN.md) | Lộ trình triển khai theo từng Phase, tiêu chí hoàn thành (DoD) và chiến lược kiểm thử / phòng tránh rủi ro. |

### Định dạng Session Native theo từng Agent

| Agent | CLI Alias | Version yêu cầu (Verified) | Lưu trữ Local | Định dạng | Mô hình Rewind / Branch | Lệnh Resume gốc | Chi tiết |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Claude Code** | `claude` | `>=2.1.0` (`2.1.335`) | `~/.claude/projects/<encoded-cwd>/<uuid>.jsonl` | Append-only JSONL | Cây DAG trong 1 file (`uuid` / `parentUuid`) | `claude --resume <id>` | [claude-code.md](./formats/claude-code.md) |
| **Codex CLI** | `codex` | `>=0.149.0` (`0.173.0`) | `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-*.jsonl` *(+ `.jsonl.zst`)* | JSONL (Responses API) + `session_index.jsonl` | Mạch thẳng | `codex resume <id>` | [codex.md](./formats/codex.md) |
| **Command Code** | `cmd` | `>=1.93.5` (`1.94.0`) | `~/.commandcode/projects/<slug>/<id>.jsonl` *(+ `.meta.json`)* | Append-only JSONL (V3/V2) + sidecar JSON | Cây DAG trong 1 file (`id` / `parentId`) | `cmd --session <path>` | [command-code.md](./formats/command-code.md) |
| **OpenCode** | `opencode` | `>=2.0.0` (`2.4.4`) | `~/.local/share/opencode/opencode.db` | SQLite (v1 & v2) + JSON Export/Import | Theo thứ tự + mốc `revert` | `opencode -s <id>` | [opencode.md](./formats/opencode.md) |
| **Antigravity** | `agy` | `>=1.5.0` (`1.5.27`) | `~/.gemini/antigravity-cli/` | SQLite + Protobuf + JSONL | Mạch thẳng | `agy --resume <id>` | [antigravity.md](./formats/antigravity.md) |
