# SuperCode (`supercode` / `sc`)

**Universal Coding Agent Launcher & Cross-Agent Session Hub — built in Rust.**

Launch, manage, inspect, and seamlessly resume across your local coding agents (**Claude Code**, **Codex CLI**, **OpenCode**, and **Command Code**) through a single unified CLI/TUI, complete with a **PTY `/x-resume` hot-switch supervisor** (`SUPERCODE_SOCK` + runtime hooks) and **Clean Handoff** cross-agent conversion.

---

## Key Capabilities

- **Unified Dashboard TUI (`supercode` / `sc`)**: Top Agents Launcher Bar (auto-detects installed binaries, versions, and per-repo session counts), exact-CWD session filter with `nucleo-matcher` fuzzy search, live Clean Handoff preview, and one-key launch (`1`–`4`).
- **Zero-Duplication Native Resume**: Opening a session in its original agent resumes natively in place (`(native · no copy)`) without writing extra files.
- **Cross-Agent Clean Handoff**: Moving a session from one agent to another carries over user prompts, assistant conclusions, inline images, and core coding tools (`Write`, `Edit`, `MultiEdit`, `Patch`, `Bash`, `Read`), while stripping internal thinking/reasoning signatures and agent-specific MCP noise.
- **PTY `/x-resume` Hot-Switch (`SUPERCODE_SOCK`)**: Agents launched via `supercode` or `sc run <agent>` run inside a managed PTY supervisor with transient runtime hook/plugin/mod injection (zero user config pollution). Type **`/x-resume`** at any time inside a running agent to pause it cleanly, pop open the SuperCode Dashboard (pre-selecting the active session), and return or hot-switch to another agent/session.

---

## Supported Agents (v1 — 100% Native Read & Write)

| Agent | CLI Alias | Min / Verified | Local Storage | Native Resume Command |
| :--- | :--- | :--- | :--- | :--- |
| **Claude Code** | `claude` | `>=2.1.0` (`2.1.335`) | `~/.claude/projects/<slug>/<uuid>.jsonl` | `claude --resume <id>` |
| **Codex CLI** | `codex` | `>=0.149.0` (`0.173.0`) | `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl(.zst)` | `codex resume <id>` |
| **OpenCode** | `opencode` | `>=2.0.0` (`2.4.4`) | `~/.local/share/opencode/opencode.db` | `opencode -s <id>` |
| **Command Code** | `cmd` | `>=1.93.5` (`1.94.0`) | `~/.commandcode/projects/<slug>/<id>.jsonl` (+ `.meta.json`) | `cmd --session <path>` |

All cross-agent conversions are **non-destructive**: `supercode` always mints a brand-new native session in the target store and never modifies the source session.

---

## Build & Install

Requires Rust stable (`rustc` 1.85+ / Edition 2024):

```bash
cargo build --release
# Install `supercode` and `sc` into ~/.cargo/bin/
cargo install --path crates/supercode-cli
```

---

## Usage

### Unified Dashboard TUI (Terminal)

```bash
supercode               # Open Dashboard filtered to current directory
sc                      # Short alias
supercode --all         # Include sessions across all directories
```

Inside the Dashboard:
- **Agent Launcher (`supercode` / `sc`)**: vertical 4-agent list (`Claude Code`, `Codex`, `OpenCode`, `Command Code`) showing live status, version, binary path, and session counts (`here · all`). Press `↑`/`↓` + `Enter` or `1`–`4` to launch the selected agent directly inside the PTY supervisor.
- **Cross-Agent Sessions Hub (opened via `/x-resume` inside any wrapped agent)**: lists sessions across all coding agents in the current directory (`Tab` toggles **All Directories**), pre-selecting the active session:
  - `1`–`4` switches the target agent (`Claude Code`, `Codex`, `OpenCode`, `Command Code`)
  - `/` focuses fuzzy search (`nucleo-matcher`)
  - `Tab` toggles **Current Dir** vs **All Directories**
  - `PgUp` / `PgDn` scrolls the live Clean Handoff preview
  - `r` refreshes installed agents and local sessions
  - `Enter` opens/converts the selected session in the target agent (`native` vs `convert`)
  - `Esc`/`q` returns to the active agent (`Ctrl+Q` terminates the supervisor)

### CLI Subcommands

```bash
# Check installed agents, paths, versions, and session counts
supercode agents
supercode agents --json

# Launch an agent directly inside the PTY hot-switch wrapper
sc run claude
sc run codex -- --model o3
sc run opencode --direct      # Bypass PTY wrapper and exec directly

# List discovered sessions
supercode list
supercode list --all --from claude --json

# Open a session in target agent (native if same agent, Clean Handoff if cross-agent)
supercode continue latest --to codex
supercode continue <session-id-or-prefix> --to claude

# Convert only (writes new native session & prints resume command)
supercode convert <id> --to opencode
supercode convert <id> --to cmd --json

# Export Clean Handoff transcript (Markdown or JSON)
supercode export latest --format markdown
supercode export <id> --format json

# Clean Handoff flags (available on convert / continue / export)
#   --edits-only            Drop Read calls too; keep only Write/Edit/Patch/Bash
#   --keep-thinking         Retain internal thinking blocks
#   --keep-non-core-tools   Retain MCP / custom tool calls

# Shell completions
supercode completion zsh > _supercode
supercode completion bash > supercode.bash
supercode completion fish > supercode.fish
```

---

## Workspace Layout

- [crates/supercode-core](crates/supercode-core) — Canonical IR (`ir.rs`), 4 core traits (`traits.rs`), DAG branch linearizer (`tree.rs`), Clean Handoff sanitizer (`handoff.rs`), 4 native codecs/stores (`harness/`), and multi-agent local discovery (`local.rs`).
- [crates/supercode-cli](crates/supercode-cli) — Unified `supercode` / `sc` binaries with Clap CLI (`main.rs`), agent registry (`agents.rs`), Unix-socket IPC (`ipc.rs`), runtime hook/plugin/mod injector & bridge (`hook.rs`), PTY hot-switch supervisor (`pty.rs`), Ratatui Unified Dashboard (`tui.rs`), and direct launcher (`exec.rs`).
- [docs/DESIGN.md](docs/DESIGN.md) & [docs/IMPLEMENTATION_PLAN.md](docs/IMPLEMENTATION_PLAN.md) — Architecture specification and implementation plan.

## License

Apache-2.0
