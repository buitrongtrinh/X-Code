# SuperCode — Architecture & Design Specification

> **Mục tiêu:** Xây dựng **SuperCode** (`supercode` / `sc`) bằng **Rust** — Universal Coding Agent Launcher & Cross-Agent Session Hub kèm hệ thống slash-command/plugin **`/superresume`**, cho phép khởi chạy, quản lý, chuyển nóng qua PTY (`Ctrl+]`), đọc, chuyển đổi và tiếp tục (native resume) session giữa các coding agent trên máy local.

---

## 1. Phạm vi phiên bản v1

Phiên bản v1 tập trung **100% Native Read & Native Write** (không dùng workaround prompt-only hay hack binary đóng kín), hỗ trợ **4 coding agent** local-first phổ biến nhất:

| Agent | CLI | Lưu trữ Local | Định dạng | Mô hình Rewind / Fork | Lệnh Resume gốc |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Claude Code** | `claude` | `~/.claude/projects/<encoded-cwd>/<uuid>.jsonl` | Append-only JSONL | Cây trong 1 file (`uuid` / `parentUuid`) | `claude --resume <id>` |
| **Codex CLI** | `codex` | `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` *(+ `.jsonl.zst` >7 ngày, sqlite index)* | JSONL (Responses API) | Mạch thẳng / Fork tách file mới | `codex resume <id>` |
| **OpenCode** | `opencode` | `~/.local/share/opencode/opencode.db` *(bản cũ: `storage/` JSON)* | SQLite (`session` → `message` → `part`) | Mạch thẳng / Fork tạo row mới, Undo đánh dấu `revert` | `opencode -s <id>` |
| **Command Code** | `cmd` / `cmdc` | `~/.commandcode/projects/<project-slug>/<id>.jsonl` *(+ `<id>.meta.json`)* | Append-only JSONL + sidecar JSON | Cây trong 1 file (`id` / `parentId`) | `cmd --session <path\|id>` |

### Ngoài phạm vi v1 (có thể mở rộng v2+)
- **Không đưa vào v1:** Antigravity (`agy`), Gemini CLI, Cursor IDE / Windsurf (lưu state nội bộ dạng protobuf/SQLite đóng dễ drift hoặc bị lock khi IDE mở), Amp (lưu thread chủ yếu trên cloud).
- **Ứng viên mở rộng v2:** GitHub Copilot CLI, Pi (`pi-coding-agent`), Cline CLI, Gemini CLI, Qwen Code, Kimi Code CLI, Goose.

---

## 2. Kiến trúc tổng thể: Hub-and-Spoke qua Canonical IR

Thay vì viết $4 \times 3 = 12$ bộ chuyển đổi trực tiếp giữa từng cặp agent, SuperCode dùng kiến trúc **Hub-and-Spoke** thông qua một biểu diễn trung gian chuẩn hóa (**Canonical IR — `Transcript<Common>`**). Chỉ cần **4 Readers + 4 Writers + 1 tầng Sanitizer dùng chung**.

```mermaid
flowchart LR
    S["Source Agent Store<br/>(JSONL / JSON / SQLite)"] --> TC1["TextCodec / Loader"]
    TC1 --> C1["Codec::to_common"]
    C1 --> IR["Transcript&lt;Common&gt;<br/>+ IR Sanitizer &amp; Tool Mapper"]
    IR --> C2["Codec::from_common"]
    C2 --> TC2["TextCodec / Serializer"]
    TC2 --> T["Target Agent Store<br/>(New Native Session)"]
    T --> EXEC["exec &lt;target&gt; --resume &lt;new-id&gt;"]
```

### 2.1. Mô hình Trait cốt lõi (`crates/supercode-core/src/traits.rs`)

Tách bạch hoàn toàn giữa định dạng native, ngữ nghĩa chuyển đổi và tầng I/O ổ đĩa:

1. **`Harness`**: Marker type gắn với kiểu `Body` nguyên bản của từng agent (`Transcript<H>`), trong đó `Common` có `Body = Vec<Message>`.
2. **`TextParser` & `TextSerializer`**: Parse và render chuỗi text thuần túy (`from_text` / `to_text`), không phụ thuộc filesystem hay SQLite — giúp unit test độc lập và dễ kiểm chứng round-trip.
3. **`ToCommon` & `FromCommon`**: Chuyển đổi hai chiều `Transcript<Self> <-> Transcript<Common>`. Mọi thao tác dịch chéo đều đi qua `convert::<A, B>(transcript, policy)`.
4. **`SessionReader` & `SessionWriter`**: Tầng I/O thực tế làm việc với thư mục/DB của từng agent:
   - `discover()`: Quét nhanh metadata các session (không parse toàn bộ nội dung tin nhắn).
   - `load(ref)` / `load_common(ref)`: Đọc đầy đủ thành `Transcript<H>` hoặc `Transcript<Common>`.
   - `save(transcript)` / `save_common(common)`: Ghi session mới theo đúng cấu trúc đĩa và trả về `Saved { id, reference }`.

---

## 3. Canonical IR (`Transcript<Common>`) & Sanitizer

> Xem đặc tả chi tiết đầy đủ tại [CANONICAL_IR.md](./CANONICAL_IR.md) và cấu trúc từng agent tại [docs/formats/](./README.md#định-dạng-session-native-theo-từng-agent).

### 3.1. Mô hình dữ liệu chuẩn hóa (`crates/supercode-core/src/ir.rs`)

Mọi lịch sử hội thoại từ 4 agent được chuẩn hóa về quy ước thống nhất (theo cấu trúc block kiểu Anthropic):

- **`Meta`**: `id`, `source_harness`, `timestamp`, `cwd`, `git_branch`, `title`, `model`, `cli_version`.
- **`Body`**: Danh sách phẳng `Vec<Message>` theo trình tự thời gian.
- **`Message`**: `role` (`User` | `Assistant`), `content: Vec<Block>`, `timestamp`, `model`, `stop_reason`.
  - `ToolResult` luôn nằm trên turn `Role::User`.
- **`Block`** (5 variant):
  - `Text { text }`
  - `Thinking { text }`
  - `ToolUse { id, tool }` (`Tool`: `Write`, `Edit`, `MultiEdit`, `Patch`, `Bash`, `Read`, `Other`)
  - `ToolResult { tool_use_id, content, is_error }`
  - `Image { media_type, data }`

### 3.2. Triết lý Clean Handoff & Chuẩn hóa Tool Calls (`Tool` Enum)

SuperCode theo triết lý **bàn giao công việc như giữa 2 lập trình viên**: agent đích chỉ cần biết **người dùng đã prompt gì, agent cũ trả lời gì, và đã thực hiện những chỉnh sửa/lệnh cốt lõi nào** — không mang theo suy nghĩ nội bộ (`thinking`) hay công cụ đặc thù (`MCP`, subagent, skill riêng) của agent cũ để tránh nhiễu context, lỗi API 400 và ảo giác gọi tool không tồn tại.

| Thành phần | Chính sách mặc định (`HandoffPolicy`) | Ghi chú |
| :--- | :--- | :--- |
| **User Prompts** | **Giữ nguyên** | Yêu cầu & phản hồi của người dùng. |
| **Assistant Responses** | **Giữ nguyên** | Phân tích, kết luận, giải thích của agent cũ. |
| **Core Edits & Execution** (`Write`, `Edit`, `MultiEdit`, `Bash`, `Read`) | **Map sang native tool đích** | Giữ lịch sử sửa file & chạy lệnh cốt lõi. |
| **Thinking / Reasoning** | **Bỏ hoàn toàn** | Tránh lỗi signature & tiết kiệm token context. |
| **MCP / Custom / Subagent Tools (`Tool::Other`)** | **Bỏ cả cặp `(ToolUse, ToolResult)`** | Kết quả quan trọng vốn đã nằm trong text reply của assistant. |

| Canonical Core Tool | Claude Code | Codex CLI | OpenCode | Command Code |
| :--- | :--- | :--- | :--- | :--- |
| `Write` | `Write` | `apply_patch` (Add File) / `write_file` | `write` | `write` / `Write` |
| `Edit` / `MultiEdit` | `Edit` / `MultiEdit` | `apply_patch` (Update File) | `edit` | `edit` / `Edit` |
| `Bash` | `Bash` | `exec_command` / `shell` / `shell_command` | `bash` | `bash` / `shell` / `Bash` |
| `Read` | `Read` | `read_file` | `read` | `read` / `Read` |
| `Other { name, input }` | MCP / tool khác *(lọc bỏ ở Clean Handoff)* | MCP / tool khác *(lọc bỏ)* | MCP / tool khác *(lọc bỏ)* | MCP / tool khác *(lọc bỏ)* |

### 3.3. Tầng `handoff.rs` (Clean Handoff Sanitizer)

Mọi phiên sau khi parse về `Transcript<Common>` đều đi qua `handoff::apply()` trước khi xuất sang agent đích:

1. **Tuyến tính hóa nhánh hội thoại (`tree.rs`):**
   - **Claude Code & Command Code:** Dựng cây `uuid`/`parentUuid` (hoặc `id`/`parentId`), chọn **leaf mới nhất** rồi lần ngược về gốc để loại bỏ các nhánh đã bị `/rewind`.
   - **OpenCode:** Bỏ qua các message nằm sau mốc `revert`.
   - **Codex CLI:** Tự động giải nén các file rollout cũ (`.jsonl.zst`) bằng `zstd`.
2. **Lọc sạch Thinking & MCP/Custom Tools:**
   - Bỏ toàn bộ `Block::Thinking`.
   - Bỏ toàn bộ cặp `(ToolUse, ToolResult)` thuộc `Tool::Other` (MCP, subagent, tool đặc thù).
   - Giữ nguyên cặp Core Tools (`Write`, `Edit`, `MultiEdit`, `Bash`, `Read`).
3. **Vá cặp Tool Call & Dọn Turn rỗng:**
   - Phát hiện `ToolUse` bị mồ côi (do `Ctrl+C` giữa chừng thiếu `ToolResult`) và chèn `ToolResult { is_error: true, content: "[interrupted]" }`; loại bỏ `ToolResult` mồ côi không có `ToolUse` đi kèm.
   - Xóa turn rỗng sau khi lọc và gộp các turn liền kề cùng `Role` để đảm bảo luôn xen kẽ `User -> Assistant` hợp lệ.
4. **Bất biến & Truy vết (Non-destructive):**
   - Luôn sinh **session ID mới tinh** ở agent đích; **tuyệt đối không sửa đè** file/DB session gốc của agent nguồn.
   - Tính đúng metadata gắn project của đích (`<encoded-cwd>` của Claude/Command Code, `directory` của OpenCode, `cwd` trong `session_meta` của Codex).

---

## 4. Trải nghiệm người dùng (Dual UX + PTY Hot-Switch)

Do một coding agent đang mở thường giữ lịch sử hội thoại trên RAM và **không thể tự hot-reload** file session mới từ ổ đĩa giữa phiên, SuperCode thiết kế trải nghiệm kép kết hợp **PTY Supervisor**:

### 4.1. Ngoài Terminal — CLI, Unified Dashboard TUI & PTY Hot-Switch (`supercode` / `sc`)
Trải nghiệm 1 bước mượt nhất để khởi chạy mới hoặc nhảy trực tiếp giữa các agent:

```bash
supercode                                # Mở Agent Launcher (xếp dọc 1-4) + Sessions Hub (`s`/`Tab`)
sc                                       # Alias ngắn gọn của `supercode`
sc --all                                 # Bao gồm session toàn máy của cả 4 agent
sc agents                                # Kiểm tra agent đã cài, version, đường dẫn, số session
sc run claude                            # Khởi chạy nhanh agent trong PTY wrapper (có hot-switch Ctrl+])
sc list [--from <agent>]                 # In danh sách session dạng bảng / JSON
sc continue <id> --to <agent>            # Mở native (nếu cùng agent) hoặc Clean Handoff sang agent đích
sc convert <id> --to <agent>             # Chỉ dịch & ghi file đích, in ra lệnh resume (không mở)
sc install                               # Tự động cài slash-command /superresume vào cả 4 agent
```

Khi mở session trên **cùng agent nguồn**, `open_in()` dùng `native_resume_session()` để resume trực tiếp (**không nhân đôi file**). Mọi agent chạy qua `sc` / `sc run` đều nằm trong PTY supervisor, cho phép bấm **`Ctrl+]`** bất cứ lúc nào để mở lại Dashboard và quay về hoặc chuyển nóng sang agent/session khác.

### 4.2. Trong Coding Agent — Slash Command `/superresume`
Chạy `supercode install` sẽ tự động sinh các thin wrapper gọi về binary `supercode` tại thư mục cấu hình của từng agent:

| Agent | Vị trí cài đặt `/superresume` |
| :--- | :--- |
| **Claude Code** | `~/.claude/skills/superresume/SKILL.md` |
| **Codex CLI** | `~/.codex/skills/superresume/SKILL.md` |
| **OpenCode** | `~/.config/opencode/commands/superresume.md` |
| **Command Code** | `~/.commandcode/skills/superresume/SKILL.md` |

Hành vi của `/superresume` khi gõ bên trong một phiên chat đang mở:
- `/superresume to <agent>`: Dịch phiên hiện tại sang session native mới của `<agent>` và trả về lệnh resume sẵn để người dùng mở ở terminal.
- `/superresume pull <id|latest>`: Gọi `supercode export` trích xuất lịch sử đã chuẩn hóa từ một session của agent khác để nạp ngay vào ngữ cảnh phiên hiện tại mà không cần khởi động lại.

---

## 5. Cấu trúc Rust Workspace (Chốt Standalone)

```text
SuperCode/
├── Cargo.toml                  # Workspace manifest (strict clippy, forbid unsafe)
├── docs/
│   ├── README.md               # Mục lục điều hướng tài liệu
│   ├── DESIGN.md               # Tài liệu kiến trúc tổng thể (file này)
│   ├── CANONICAL_IR.md         # Đặc tả Canonical IR, HandoffPolicy & bảng mapping 4 agent
│   ├── IMPLEMENTATION_PLAN.md  # Lộ trình triển khai
│   └── formats/                # Cấu trúc session native của từng agent
│       ├── claude-code.md
│       ├── codex.md
│       ├── command-code.md
│       └── opencode.md
├── crates/
│   ├── supercode-core/       # Pure lib: IR, 4 Traits, Handoff Filter, Tree, 4 Harnesses
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── error.rs
│   │       ├── ir.rs           # Meta, Message, Block, Tool
│   │       ├── traits.rs       # Harness, TextParser, TextSerializer, SessionReader, SessionWriter, convert()
│   │       ├── handoff.rs      # Clean Handoff Policy (bỏ thinking/MCP, giữ core edits)
│   │       ├── tree.rs         # Shared parentId DAG linearizer
│   │       ├── local.rs        # Multi-agent discovery, zero-duplication open_in & resume commands
│   │       └── harness/
│   │           ├── mod.rs
│   │           ├── claude_code.rs
│   │           ├── codex.rs
│   │           ├── opencode.rs
│   │           └── command_code.rs
│   └── supercode-cli/        # Binaries `supercode` & `sc`: CLI, Agent Registry, PTY, Ratatui Dashboard
│       └── src/
│           ├── lib.rs
│           ├── bin/
│           │   ├── supercode.rs
│           │   └── sc.rs
│           ├── agents.rs       # Parallel $PATH & version health check
│           ├── pty.rs          # portable-pty supervisor + Ctrl+] hot-switch
│           ├── tui.rs          # Vertical Agent Launcher + Sessions Hub
│           ├── exec.rs         # Direct native launcher (--direct)
│           └── installer.rs    # Embedded /superresume plugin installer
└── plugins/                    # Template /superresume cho 4 agent (nhúng bằng include_str!)
```

---

## 6. Quyết định kiến trúc đã chốt

1. **Standalone `supercode-core`:** Tự viết mới hoàn toàn cho 4 agent (**Claude Code, Codex CLI, OpenCode, Command Code**) để kiểm soát 100% IR, `HandoffPolicy`, và giữ dependency tối giản.
2. **Clean Handoff mặc định & Zero-duplication same-agent:** Giữ User prompts, Assistant replies, và Core Edits/Execution (`Write`, `Edit`, `MultiEdit`, `Bash`, `Read`); loại bỏ hoàn toàn `Thinking` và `MCP/Custom/Subagent` tools; không convert thừa khi mở lại trên chính agent nguồn.
3. **Không chạy daemon ngầm:** Hai binary `supercode` & `sc` + thin `.md` wrappers cho `/superresume` cài qua `supercode install`, hot-switch trực tiếp bằng PTY supervisor.
