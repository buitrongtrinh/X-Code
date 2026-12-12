# X-Code — Implementation Plan

> This document details the execution roadmap for the design in [DESIGN.md](./DESIGN.md): milestones, the modules/files to build, Definition of Done, and the testing strategy for v1 (**4 coding agents: Claude Code, Codex CLI, OpenCode, Command Code**).

---

## 0. Prerequisites & Decision Gates (Pre-flight)

Before writing Phase 0 code, complete 3 preparation steps:

1. **Rust environment:** Ready on the machine (`rustc 1.100.1`, `cargo 1.100.1`, `clippy`, `rustfmt`, `rustup`).
2. **Settle the Core strategy (`x-code-core`):**
   - **Option A (build on `txcript`):** Depend on `txcript` (Apache-2.0) for Claude Code, Codex, and OpenCode (3 of 4 agents already supported); only write a new adapter for **Command Code**, cutting Phase 1–2 time by >60%.
   - **Option B (write 100% from scratch):** Build all 4 adapters in `crates/x-code-core` following the 4 traits in [DESIGN.md](./DESIGN.md) for full control over the source and minimal dependencies.
3. **Collect Golden Fixtures:** Create at least 1–2 real session samples (with sensitive content anonymized) per agent, placed in `tests/fixtures/<agent>/`, including the hard cases:
   - Sessions with `/rewind` creating multiple branches (Claude Code, Command Code).
   - Sessions with `thinking` / `reasoning` carrying `signature` / `encrypted_content`.
   - Sessions with an interrupted `tool_use` (orphan tool call).
   - Sessions with unusual MCP tools and inline images.

---

## Phase 0 — Workspace Foundation & Core Engine

**Goal:** Set up a clean Rust workspace and define the Canonical IR (`Transcript<Common>`), the 4 core traits, and the `IR Sanitizer` layer.

### Tasks
- [x] Initialize the Rust workspace at the repo root:
  - `Cargo.toml` (workspace members: `crates/x-code-core`, `crates/x-code-cli`).
  - Strict lints: `unsafe_code = "forbid"`, clippy pedantic, and `unwrap_used` / `expect_used` / `panic` forbidden in production code.
- [x] Build `crates/x-code-core/src/error.rs` (`thiserror` for parse/IO/sanitize/crop errors).
- [x] Build `crates/x-code-core/src/ir.rs` (`Meta`, `Message`, `Role`, `StopReason`, `Block`, `Tool`).
- [x] Build `crates/x-code-core/src/traits.rs` (`Transcript`, `Common`, `Harness`, `TextParser`, `TextSerializer`, `ToCommon`, `FromCommon`, `SessionReader`, `SessionWriter`, `convert`).
- [x] Build `crates/x-code-core/src/tree.rs` & `handoff.rs` (Clean Handoff Policy: drop thinking & MCP/custom tools, keep core edits, repair orphan `ToolUse`, merge same-role turns).

### Definition of Done
- `cargo test -p x-code-core` passes 100% of unit tests for `Tool::from_canonical` / `to_canonical`, `crop`, and every rule in `sanitize.rs`.
- `cargo clippy --workspace --all-targets -- -D warnings` is warning-free.

---

## Phase 1 — Bidirectional MVP (`Claude Code <-> Codex CLI`) & Basic CLI

**Goal:** Get the first real end-to-end flow working: list sessions, convert both ways between Claude Code and Codex CLI, and open the target agent directly to continue chatting without API errors.

### Tasks
- [ ] Write schema documentation with verification dates:
  - `docs/formats/claude-code.md`
  - `docs/formats/codex.md`
- [ ] Implement the **Claude Code Adapter** (`crates/x-code-core/src/harness/claude_code.rs`):
  - `TextCodec` + `Codec`: parse JSONL, build the `uuid` / `parentUuid` tree, find the newest leaf, and walk back to the root to linearize.
  - `Store`: encode `cwd` → scan `~/.claude/projects/<encoded-cwd>/*.jsonl`; on `save()`, write a new single-branch linear `.jsonl` file.
- [ ] Implement the **Codex CLI Adapter** (`crates/x-code-core/src/harness/codex.rs`):
  - `TextCodec` + `Codec`: parse `session_meta` & `response_item` (`message`, `function_call`, `function_call_output`, `custom_tool_call`, `reasoning`).
  - Support reading compressed `.jsonl.zst` rollouts via the `zstd` crate.
  - `Store`: scan `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl(.zst)`; write a new rollout file + correct metadata so `codex resume <id>` recognizes it.
- [x] Implement the local aggregation layer (`crates/x-code-core/src/local.rs`):
  - Multi-harness `discover()` (filter by the current `cwd` or `--all`).
  - `resume_command(harness, id, cwd)` returns each agent's standard `Command`.
- [x] Implement the basic CLI (`crates/x-code-cli/src/lib.rs`, `exec.rs`):
  - `x-code list [--from <agent>] [--all] [--json]`
  - `x-code convert <id> --to <agent> [--keep-thinking]`
  - `x-code continue <id> --to <agent> [--keep-thinking]` (convert + open the target agent directly)

### Definition of Done
- `ClaudeCode <-> Codex` snapshot tests pass on the golden fixtures.
- Real-world smoke test: take an in-progress Claude Code session → run `x-code continue <id> --to codex` → Codex opens with the context intact and keeps answering without a 400 error (and vice versa).

---

## Phase 2 — The Remaining 2 Agents (`Command Code`, `OpenCode`)

**Goal:** Complete the full v1 lineup of 4 agents and make the $4 \times 4$ cross-conversion matrix stable.

### 2.1. Command Code (`harness/command_code.rs` + `docs/formats/command-code.md`)
- [ ] Parse the line-1 header + the `parentId`-tree JSONL entries under `~/.commandcode/projects/<project-slug>/<id>.jsonl`.
- [ ] Read/generate the `<id>.meta.json` sidecar (title, model, lineage).
- [ ] Linearize from the newest leaf (reusing the shared helper with Claude Code).
- [ ] Wire up the resume command: `cmd --session <path>`.

### 2.2. OpenCode (`harness/opencode.rs` + `docs/formats/opencode.md`)
- [ ] Integrate `rusqlite` (`features = ["bundled"]`) and connect to `~/.local/share/opencode/opencode.db`.
- [ ] Read the `session`, `message`, and `part` tables (`text`, `tool`, `reasoning`, `step-start`, `step-finish`); drop messages after the `revert` marker.
- [ ] Handle SQLite WAL safely: open with `SQLITE_OPEN_READ_ONLY` for `discover`/`load`; configure `busy_timeout` + short transactions for `save()`.
- [ ] Wire up the resume command: `opencode -s <id>`.

### Definition of Done
- All 4 `docs/formats/*.md` files complete, stating the source (Open source / Observed) and a `Last verified` date.
- The $4 \times 4$ integration test matrix (16 conversion pairs from golden fixtures) passes 100%, with no lost messages and no broken tool call pairs.

---

## Phase 3 — TUI Picker, `/superresume` Plugin & Packaging

**Goal:** Finish the dual UX (a smooth TUI in the terminal + `/superresume` inside all 4 agents) and get ready to ship binaries.

### 3.1. Interactive TUI (`crates/x-code-cli/src/tui.rs`)
- [x] Build the session picker with `ratatui` + `crossterm` + fuzzy search (`nucleo-matcher`).
- [x] Filter sessions by the current Git repo / `cwd` by default; hotkey to toggle machine-wide mode (`Tab` / `--all`).
- [x] Show the source agent badge, title, last update time, and a conversation preview pane.
- [x] Pick a session → pick a target agent (`1`–`4`) → convert & jump straight into the resumed session.

### 3.2. Export & the `/superresume` Plugin System (`plugins/`, `installer.rs`)
- [x] Add `x-code export <id> --format markdown|json` to support pulling context into an open session.
- [x] Write `/superresume` templates supporting both actions (`/superresume to <agent>` and `/superresume pull <id|latest>`) for the 4 agents:
  - `plugins/claude-code/SKILL.md` → `~/.claude/skills/superresume/SKILL.md`
  - `plugins/codex/SKILL.md` → `~/.codex/skills/superresume/SKILL.md`
  - `plugins/opencode/superresume.md` → `~/.config/opencode/commands/superresume.md`
  - `plugins/command-code/SKILL.md` → `~/.commandcode/skills/superresume/SKILL.md`
- [x] Implement `x-code install [--dry-run] [--uninstall] [--only <agent>]`:
  - Idempotent install (backs up existing files not yet managed by X-Code).

### 3.3. Polish & Release
- [x] Add `x-code completion <zsh|bash|fish>`.
- [x] Configure GitHub Actions CI: `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test --workspace`.
- [ ] Configure a release workflow that cross-compiles a single binary (Linux x86_64/arm64, macOS arm64/x86_64).

### Definition of Done
- `x-code install` successfully installs `/superresume` into the agents present on the machine.
- Typing `/superresume` inside each agent works for both `to <agent>` and `pull`.
- The release binary runs standalone with no extra runtime to install.

---

## Phase 4 — X-Code Universal Agent Launcher & PTY Hot-Switch

**Goal:** Upgrade into **X-Code** (`x-code` / `xc`) — a multi-agent launcher with hot-switching.

### Tasks
- [x] Split the `x-code` binary and the `xc` alias (`src/lib.rs` + `src/bin/{x-code,xc}.rs`), clearing Cargo manifest warnings.
- [x] Add `agents.rs`: check the 4 binaries on `$PATH` in parallel, read `--version`, count sessions (`here` / `all`), and the `x-code agents` / `doctor` command.
- [x] Add zero-duplication `LocalSession::native_resume_session()` & `open_in()` in `x-code-core`.
- [x] Add `pty.rs`: a PTY supervisor (`portable-pty` + `rustix::event::poll`) supporting `x-code run <agent>` and the `Ctrl+]` hotkey (`--hotkey` / `X_CODE_HOTKEY`), with a `--direct` fallback.
- [x] Upgrade `tui.rs` into a **Vertical Agent Launcher (`Screen::Agents`)** + **Sessions Hub (`Screen::Sessions`)**.

---

## Testing & Risk Mitigation Strategy

| Area | Main Risk | Mitigation |
| :--- | :--- | :--- |
| **Schema Drift** | A coding agent update changes its storage format and breaks the parser | Tolerant parsers (skip unknown records without crashing, keep unknown fields in `Tool::Raw`), record `Last verified` in `docs/formats/*.md`, and the daily [Agent compat](../.github/workflows/agent-compat.yml) workflow plus `scripts/compat_local.py` to catch upstream changes. |
| **API 400 on resume** | Bad thinking signatures, orphan tool calls, malformed tool IDs | Every `convert` path must go through `sanitize.rs`, with tests covering the edge cases. |
| **SQLite Lock (OpenCode)** | Writing to `opencode.db` while OpenCode is running causes `database is locked` | Use a read-only connection when scanning; set `busy_timeout(5s)` + minimal transactions on `save()`. |
| **Overwriting original data** | A writer bug corrupts the user's existing session history | Immutability rule: `save()` always creates a new UUID/file/row, with atomic writes (write temp file → rename) for file-based stores. |
