# SuperCode — Kế hoạch Triển khai (Implementation Plan)

> Tài liệu này chi tiết hóa lộ trình thực thi cho thiết kế tại [DESIGN.md](./DESIGN.md): các mốc triển khai, danh sách module/file cần xây dựng, tiêu chí hoàn thành (Definition of Done) và chiến lược kiểm thử cho bản v1 (**4 coding agents: Claude Code, Codex CLI, OpenCode, Command Code**).

---

## 0. Điều kiện tiên quyết & Cổng quyết định (Pre-flight)

Trước khi viết code Phase 0, cần hoàn tất 3 việc chuẩn bị:

1. **Môi trường Rust:** Đã sẵn sàng trên máy (`rustc 1.100.1`, `cargo 1.100.1`, `clippy`, `rustfmt`, `rustup`).
2. **Chốt chiến lược Core (`supercode-core`):**
   - **Hướng A (Kế thừa `txcript`):** Khai báo `txcript` (Apache-2.0) làm dependency cho Claude Code, Codex, OpenCode (3/4 agent đã có sẵn); chỉ viết mới adapter cho **Command Code**, rút ngắn >60% thời gian Phase 1–2.
   - **Hướng B (Tự viết mới 100%):** Tự xây cả 4 adapter trong `crates/supercode-core` theo đúng 4 trait của [DESIGN.md](./DESIGN.md) để kiểm soát hoàn toàn mã nguồn và tối giản dependency.
3. **Thu thập Golden Fixtures:** Tạo tối thiểu 1–2 mẫu session thực tế (đã ẩn danh nội dung nhạy cảm) cho mỗi agent trong bộ 4, đặt tại `tests/fixtures/<agent>/`, bao gồm các ca khó:
   - Session có `/rewind` tạo nhiều nhánh (Claude Code, Command Code).
   - Session có `thinking` / `reasoning` kèm `signature` / `encrypted_content`.
   - Session có `tool_use` bị ngắt giữa chừng (orphan tool call).
   - Session có MCP tool lạ và ảnh inline.

---

## Phase 0 — Nền tảng Workspace & Core Engine

**Mục tiêu:** Dựng khung Rust workspace sạch, định nghĩa xong Canonical IR (`Transcript<Common>`), 4 core traits và tầng `IR Sanitizer`.

### Công việc chi tiết
- [x] Khởi tạo Rust workspace tại gốc repo:
  - `Cargo.toml` (workspace members: `crates/supercode-core`, `crates/supercode-cli`).
  - Cấu hình lints chặt: `unsafe_code = "forbid"`, clippy pedantic, cấm `unwrap_used` / `expect_used` / `panic` trong code production.
- [x] Xây dựng `crates/supercode-core/src/error.rs` (`thiserror` cho parse/IO/sanitize/crop errors).
- [x] Xây dựng `crates/supercode-core/src/ir.rs` (`Meta`, `Message`, `Role`, `StopReason`, `Block`, `Tool`).
- [x] Xây dựng `crates/supercode-core/src/traits.rs` (`Transcript`, `Common`, `Harness`, `TextParser`, `TextSerializer`, `ToCommon`, `FromCommon`, `SessionReader`, `SessionWriter`, `convert`).
- [x] Xây dựng `crates/supercode-core/src/tree.rs` & `handoff.rs` (Clean Handoff Policy: bỏ thinking & MCP/custom tools, giữ core edits, vá orphan `ToolUse`, gộp turn cùng role).

### Tiêu chí hoàn thành (DoD)
- `cargo test -p supercode-core` pass 100% unit tests cho `Tool::from_canonical` / `to_canonical`, `crop`, và toàn bộ rule của `sanitize.rs`.
- `cargo clippy --workspace --all-targets -- -D warnings` sạch cảnh báo.

---

## Phase 1 — MVP 2 chiều (`Claude Code <-> Codex CLI`) & CLI cơ bản

**Mục tiêu:** Chạy thông end-to-end luồng thực tế đầu tiên: liệt kê session, chuyển đổi 2 chiều giữa Claude Code và Codex CLI, và mở thẳng agent đích tiếp tục chat mà không lỗi API.

### Công việc chi tiết
- [ ] Viết tài liệu schema kèm ngày xác minh:
  - `docs/formats/claude-code.md`
  - `docs/formats/codex.md`
- [ ] Triển khai **Claude Code Adapter** (`crates/supercode-core/src/harness/claude_code.rs`):
  - `TextCodec` + `Codec`: parse JSONL, dựng cây `uuid` / `parentUuid`, tìm leaf mới nhất và lần ngược về gốc để tuyến tính hóa.
  - `Store`: encode `cwd` → quét `~/.claude/projects/<encoded-cwd>/*.jsonl`; ghi file `.jsonl` mới dạng mạch thẳng duy nhất khi `save()`.
- [ ] Triển khai **Codex CLI Adapter** (`crates/supercode-core/src/harness/codex.rs`):
  - `TextCodec` + `Codec`: parse `session_meta` & `response_item` (`message`, `function_call`, `function_call_output`, `custom_tool_call`, `reasoning`).
  - Hỗ trợ đọc rollout nén `.jsonl.zst` qua crate `zstd`.
  - `Store`: quét `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl(.zst)`; ghi file rollout mới + metadata đúng chuẩn để `codex resume <id>` nhận diện.
- [x] Triển khai tầng tổng hợp local (`crates/supercode-core/src/local.rs`):
  - `discover()` đa harness (hỗ trợ filter theo `cwd` hiện tại hoặc `--all`).
  - `resume_command(harness, id, cwd)` trả về `Command` chuẩn của từng agent.
- [x] Triển khai CLI cơ bản (`crates/supercode-cli/src/lib.rs`, `exec.rs`):
  - `supercode list [--from <agent>] [--all] [--json]`
  - `supercode convert <id> --to <agent> [--keep-thinking]`
  - `supercode continue <id> --to <agent> [--keep-thinking]` (convert + mở thẳng agent đích)

### Tiêu chí hoàn thành (DoD)
- Snapshot test `ClaudeCode <-> Codex` pass trên golden fixtures.
- Smoke test thực tế: lấy 1 session đang làm dở của Claude Code → chạy `supercode continue <id> --to codex` → Codex mở lên giữ nguyên ngữ cảnh & trả lời tiếp không lỗi 400 (và ngược lại).

---

## Phase 2 — Hoàn thiện 2 Agent còn lại (`Command Code`, `OpenCode`)

**Mục tiêu:** Đủ toàn bộ đội hình 4 agent v1, đảm bảo ma trận chuyển đổi chéo $4 \times 4$ hoạt động ổn định.

### 2.1. Command Code (`harness/command_code.rs` + `docs/formats/command-code.md`)
- [ ] Parse header dòng 1 + các entry JSONL dạng cây `parentId` dưới `~/.commandcode/projects/<project-slug>/<id>.jsonl`.
- [ ] Đọc/sinh kèm sidecar `<id>.meta.json` (title, model, lineage).
- [ ] Tuyến tính hóa từ leaf mới nhất (tái sử dụng helper chung với Claude Code).
- [ ] Gắn lệnh resume: `cmd --session <path>`.

### 2.2. OpenCode (`harness/opencode.rs` + `docs/formats/opencode.md`)
- [ ] Tích hợp `rusqlite` (`features = ["bundled"]`), kết nối `~/.local/share/opencode/opencode.db`.
- [ ] Đọc bảng `session`, `message`, `part` (`text`, `tool`, `reasoning`, `step-start`, `step-finish`); loại bỏ các message nằm sau mốc `revert`.
- [ ] Xử lý an toàn SQLite WAL: mở `SQLITE_OPEN_READ_ONLY` khi `discover`/`load`; cấu hình `busy_timeout` + transaction ngắn gọn khi `save()`.
- [ ] Gắn lệnh resume: `opencode -s <id>`.

### Tiêu chí hoàn thành (DoD)
- Toàn bộ 4 file `docs/formats/*.md` hoàn chỉnh, ghi rõ nguồn gốc (Open source / Observed) và ngày `Last verified`.
- Ma trận integration test $4 \times 4$ (16 cặp chuyển đổi từ golden fixtures) pass 100%, không mất tin nhắn, không gãy cặp tool call.

---

## Phase 3 — TUI Picker, Plugin `/superresume` & Đóng gói

**Mục tiêu:** Hoàn thiện trải nghiệm sử dụng kép (TUI mượt ngoài terminal + `/superresume` bên trong cả 4 agent) và sẵn sàng phát hành binary.

### 3.1. Interactive TUI (`crates/supercode-cli/src/tui.rs`)
- [x] Dựng giao diện chọn session bằng `ratatui` + `crossterm` + fuzzy search (`nucleo-matcher`).
- [x] Mặc định lọc session theo Git repo / `cwd` hiện tại; phím tắt bật/tắt chế độ toàn máy (`Tab` / `--all`).
- [x] Hiện badge agent nguồn, tiêu đề, thời gian cập nhật gần nhất, và khung preview hội thoại.
- [x] Chọn session → chọn agent đích (`1`–`4`) → convert & nhảy thẳng vào phiên resume.

### 3.2. Export & Hệ thống Plugin `/superresume` (`plugins/`, `installer.rs`)
- [x] Thêm lệnh `supercode export <id> --format markdown|json` để phục vụ chế độ kéo ngữ cảnh vào phiên đang mở.
- [x] Viết bộ template `/superresume` hỗ trợ cả 2 thao tác (`/superresume to <agent>` và `/superresume pull <id|latest>`) cho 4 agent:
  - `plugins/claude-code/SKILL.md` → `~/.claude/skills/superresume/SKILL.md`
  - `plugins/codex/SKILL.md` → `~/.codex/skills/superresume/SKILL.md`
  - `plugins/opencode/superresume.md` → `~/.config/opencode/commands/superresume.md`
  - `plugins/command-code/SKILL.md` → `~/.commandcode/skills/superresume/SKILL.md`
- [x] Triển khai `supercode install [--dry-run] [--uninstall] [--only <agent>]`:
  - Cài đặt idempotent (tự backup nếu file cũ chưa được quản lý bởi SuperCode).

### 3.3. Hoàn thiện & Phát hành
- [x] Thêm `supercode completion <zsh|bash|fish>`.
- [x] Cấu hình GitHub Actions CI: `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test --workspace`.
- [ ] Cấu hình release workflow cross-compile single binary (Linux x86_64/arm64, macOS arm64/x86_64).

### Tiêu chí hoàn thành (DoD)
- Chạy `supercode install` cài thành công `/superresume` vào các agent đang có trên máy.
- Gõ `/superresume` bên trong từng agent chạy thông cả `to <agent>` lẫn `pull`.
- Binary release chạy độc lập không cần cài thêm runtime ngoài.

---

## Phase 4 — SuperCode Universal Agent Launcher & PTY Hot-Switch

**Mục tiêu:** Nâng cấp thành **SuperCode** (`supercode` / `sc`) — trình khởi chạy và chuyển nóng đa agent.

### Công việc chi tiết
- [x] Tách binary `supercode` và alias `sc` (`src/lib.rs` + `src/bin/{supercode,sc}.rs`), hết cảnh báo Cargo manifest.
- [x] Thêm `agents.rs`: kiểm tra song song 4 binary trên `$PATH`, đọc `--version`, đếm session (`here` / `all`), lệnh `supercode agents` / `doctor`.
- [x] Thêm zero-duplication `LocalSession::native_resume_session()` & `open_in()` trong `supercode-core`.
- [x] Thêm `pty.rs`: PTY supervisor (`portable-pty` + `rustix::event::poll`) hỗ trợ `supercode run <agent>` và phím tắt nóng `Ctrl+]` (`--hotkey` / `SUPERCODE_HOTKEY`), kèm `--direct` fallback.
- [x] Nâng cấp `tui.rs` thành **Vertical Agent Launcher (`Screen::Agents`)** + **Sessions Hub (`Screen::Sessions`)**.

---

## Chiến lược Kiểm thử & Phòng tránh Rủi ro

| Hạng mục | Rủi ro chính | Biện pháp xử lý |
| :--- | :--- | :--- |
| **Schema Drift** | Coding agent cập nhật format lưu trữ làm gãy parser | Parser chịu lỗi mềm (bỏ qua record lạ không crash, giữ field lạ trong `Tool::Raw`), ghi `Last verified` trong `docs/formats/*.md`. |
| **Lỗi API 400 khi resume** | Sai chữ ký thinking, tool call mồ côi, ID tool sai format | Mọi đường `convert` đều bắt buộc đi qua `sanitize.rs` và có test kiểm chứng các ca biên. |
| **SQLite Lock (OpenCode)** | Ghi vào `opencode.db` khi OpenCode đang chạy gây lỗi `database is locked` | Dùng read-only connection khi quét, đặt `busy_timeout(5s)` + transaction tối giản khi `save()`. |
| **Ghi đè dữ liệu gốc** | Bug writer làm hỏng lịch sử session cũ của người dùng | Nguyên tắc bất biến: `save()` luôn tạo UUID/file/row mới, ghi atomic (write temp file → rename) cho các store dạng file. |
