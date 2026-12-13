<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-light.svg" />
    <img alt="X-Code — Cross-Agent Coding Launcher · /x-resume" src="assets/logo-dark.svg" width="680" />
  </picture>
</p>

# X-Code (`x-code` / `xc`)

**Universal Coding Agent Launcher & Cross-Agent Session Hub — built in Rust.**

Launch, manage, inspect, and seamlessly resume across your local coding agents (**Claude Code**, **Codex CLI**, **OpenCode**, **Command Code**, and **Antigravity**) through a single unified CLI/TUI, complete with a **PTY `/x-resume` hot-switch supervisor** (`SUPERCODE_SOCK` + runtime hooks) and **Clean Handoff** cross-agent conversion.

**No LLM calls, no tokens:** reading, converting and resuming sessions is plain local file parsing. X-Code itself makes no network requests, ships as a single ~6 MB static binary, lists 100+ sessions in under 0.1 s and idles at ~6 MB RAM. See [Performance](#performance).

---

## Key Capabilities

- **Unified Dashboard TUI (`x-code` / `xc`)**: Vertical Agent Launcher (auto-detects installed binaries, versions, and per-repo session counts), exact-CWD / global session filter with `nucleo-matcher` fuzzy search, live Clean Handoff preview, and quick selection (`1`–`5`).
- **Zero-Duplication Native Resume**: Opening a session in its original agent resumes natively in place (`(native · no copy)`) without writing extra files.
- **Cross-Agent Clean Handoff**: Moving a session from one agent to another carries over user prompts, assistant conclusions, inline images, and core coding tools (`Write`, `Edit`, `MultiEdit`, `Patch`, `Bash`, `Read`), while stripping internal thinking/reasoning signatures and agent-specific MCP noise.
- **PTY `/x-resume` Hot-Switch (`SUPERCODE_SOCK`)**: Agents launched via `x-code` or `xc run <agent>` run inside a managed PTY supervisor with transient runtime hook/plugin/mod injection (zero user config pollution). Type **`/x-resume`** at any time inside a running agent to pause it cleanly, pop open the X-Code Dashboard (pre-selecting the active session), and return or hot-switch to another agent/session.

---

## Supported Agents (100% Native Read & Write)

| Agent | CLI Alias | Min / Verified | Local Storage | Native Resume Command |
| :--- | :--- | :--- | :--- | :--- |
| **Claude Code** | `claude` | `>=2.1.0` (`2.1.346`) | `~/.claude/projects/<slug>/<uuid>.jsonl` | `claude --resume <id>` |
| **Codex CLI** | `codex` | `>=0.149.0` (`0.177.3`) | `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl(.zst)` | `codex resume <id>` |
| **OpenCode** | `opencode` | `>=2.0.0` (`2.5.1`) | `~/.local/share/opencode/opencode.db` | `opencode -s <id>` |
| **Antigravity** | `agy` | `>=1.5.0` (`1.5.30`) | `~/.gemini/antigravity-cli/` | `agy --resume <id>` |
| **Command Code** *(coming soon)* | `cmd` | `>=1.93.5` (`1.96.1`) | `~/.commandcode/projects/<slug>/<id>.jsonl` (+ `.meta.json`) | `cmd --session <path>` |

All cross-agent conversions are **non-destructive**: X-Code (`x-code` / `xc`) always mints a brand-new native session in the target store and never modifies the source session.

---

## Install

Prebuilt binaries for Linux, macOS (`x86_64` / `arm64`), and Windows (`x86_64`):

**Linux, macOS, and Windows (Git Bash):**

```bash
curl -fsSL https://raw.githubusercontent.com/buitrongtrinh/X-Code/main/install.sh | sh
```

**Windows (PowerShell):**

```powershell
irm https://raw.githubusercontent.com/buitrongtrinh/X-Code/main/install.ps1 | iex
```

This installs `x-code` and `xc` into `~/.local/bin` (or `%LOCALAPPDATA%\x-code\bin` on PowerShell) after verifying the SHA-256 checksum.
Options (environment variables): `XC_VERSION=v0.1.0` pins a release, `XC_INSTALL_DIR=/usr/local/bin` changes the target directory.
Run `x-code update` (or `x-code upgrade`), or run the same install command again, to upgrade. Archives are also available on the [Releases](https://github.com/buitrongtrinh/X-Code/releases) page.

### Build from source

Requires Rust stable (`rustc` 1.85+ / Edition 2024):

```bash
cargo build --release
# Install `x-code` and `xc` into ~/.cargo/bin/
cargo install --path crates/x-code-cli
```

### Uninstall

```bash
x-code uninstall        # Prompts before removing `x-code` and `xc`
x-code uninstall -y     # Skip confirmation
```

Your local agent sessions are never touched.

---

## Usage

### Unified Dashboard TUI (Terminal)

```bash
x-code                  # Open Dashboard filtered to current directory
xc                      # Short alias
x-code --all            # Include sessions across all directories
```

Inside the Dashboard:
- **Agent Launcher (`x-code` / `xc`)**: a table of the 5 agents (`Claude Code`, `Codex CLI`, `OpenCode`, `Command Code`, `Antigravity`) with version, compat status (`✓ verified`, `↑ untested` when newer than the verified version, `⚠ outdated` when below the minimum, `✗ not installed`, `coming soon` for agents not yet selectable) and session counts (`here / all`). Press `↑`/`↓` + `Enter` or `1`–`5` to open the Sessions Hub for the selected agent. Set `NO_COLOR=1` for a monochrome UI.
- **Cross-Agent Sessions Hub (opened from the Launcher or via `/x-resume` inside any wrapped agent)**: lists sessions across all coding agents in the current directory (`Tab` toggles **All Directories**), pre-selecting the active session:
  - `1`–`5` switches the target agent (`Claude Code`, `Codex CLI`, `OpenCode`, `Antigravity`; `Command Code` is coming soon)
  - `/` focuses fuzzy search (`nucleo-matcher`)
  - `Tab` toggles **Current Dir** vs **All Directories**
  - `d` / `Del` then `y` deletes the selected session (any other key cancels)
  - `r` refreshes installed agents and local sessions
  - `Enter` opens/converts the selected session in the target agent (`native` vs `convert`) or launches a fresh session
  - `Esc`/`q` returns to the active agent or Launcher (`Ctrl+Q` terminates the supervisor)

### CLI Subcommands

```bash
# Check installed agents, paths, versions, and session counts
x-code agents
x-code agents --json

# Launch an agent directly inside the PTY hot-switch wrapper
xc run claude
xc run codex -- --model o3
xc run opencode --direct      # Bypass PTY wrapper and exec directly

# List discovered sessions
x-code list
x-code list --all --from claude --json

# Open a session in target agent (native if same agent, Clean Handoff if cross-agent)
x-code continue latest --to codex
x-code continue <session-id-or-prefix> --to claude

# Convert only (writes new native session & prints resume command)
x-code convert <id> --to opencode
x-code convert <id> --to cmd --json

# Export Clean Handoff transcript (Markdown or JSON)
x-code export latest --format markdown
x-code export <id> --format json

# Clean Handoff flags (available on convert / continue / export)
#   --edits-only            Drop Read calls too; keep only Write/Edit/Patch/Bash
#   --keep-thinking         Retain internal thinking blocks
#   --keep-non-core-tools   Retain MCP / custom tool calls

# Shell completions
x-code completion zsh > _x-code
x-code completion bash > x-code.bash
x-code completion fish > x-code.fish

# Update to the latest release (alias: upgrade)
x-code update

# Uninstall x-code and xc binaries
x-code uninstall
```

---

## Performance

X-Code never calls an LLM, so it costs no tokens and needs no API key. Everything below is local file parsing.
Measured on Linux x86_64 with 103 real local sessions (largest: an 80 MB Claude Code transcript):

| What | Result |
| :--- | :--- |
| Binary | single static executable, ~6 MB, no Node.js / Python runtime |
| `x-code list --all` (103 sessions) | 0.09 s, ~6 MB RAM |
| Dashboard idle | ~6 MB RAM, 0% CPU |
| Dashboard after browsing 40 previews | 32 MB peak RAM |
| Preview of the 80 MB session | 70 ms, +19 MB (a full parse takes 279 ms, +323 MB) |

Previews only read the end of a session: for Claude Code the file is streamed once to index record headers, and only the last turns of the active branch are parsed in full.
Converting or resuming still loads the whole session. To reproduce on your own sessions:

```bash
cargo run -q --release -p x-code-core --example preview_bench -- check
cargo run -q --release -p x-code-core --example preview_bench -- measure tail <session-id-prefix>
```

---

## Workspace Layout

- [crates/x-code-core](crates/x-code-core) — Canonical IR (`ir.rs`), 4 core traits (`traits.rs`), DAG branch linearizer (`tree.rs`), Clean Handoff sanitizer (`handoff.rs`), 5 native codecs/stores (`harness/`), and multi-agent local discovery (`local.rs`).
- [crates/x-code-cli](crates/x-code-cli) — Unified `x-code` / `xc` binaries with Clap CLI (`lib.rs`, `bin/x-code.rs`, `bin/xc.rs`), agent registry (`agents.rs`), Unix-socket IPC (`ipc.rs`), runtime hook/plugin/mod injector & bridge (`hook.rs`), PTY hot-switch supervisor (`pty.rs`), Ratatui Unified Dashboard (`tui.rs`), and direct launcher (`exec.rs`).
- [docs/DESIGN.md](docs/DESIGN.md) & [docs/IMPLEMENTATION_PLAN.md](docs/IMPLEMENTATION_PLAN.md) — Architecture specification and implementation plan.

## License

Apache-2.0
