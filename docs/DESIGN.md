# X-Code — Architecture & Design Specification

> **Goal:** Build **X-Code** (`x-code` / `xc`) in **Rust** — a Universal Coding Agent Launcher & Cross-Agent Session Hub with a **`/superresume`** slash-command/plugin system that lets you launch, manage, hot-switch via PTY (`Ctrl+]`), read, convert, and continue (native resume) sessions across coding agents on the local machine.

---

## 1. v1 Scope

v1 focuses on **100% Native Read & Native Write** (no prompt-only workarounds or hacks into closed binaries), supporting the **4 most popular local-first coding agents**:

| Agent | CLI | Local Storage | Format | Rewind / Fork Model | Native Resume Command |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Claude Code** | `claude` | `~/.claude/projects/<encoded-cwd>/<uuid>.jsonl` | Append-only JSONL | Tree in a single file (`uuid` / `parentUuid`) | `claude --resume <id>` |
| **Codex CLI** | `codex` | `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` *(+ `.jsonl.zst` after 7 days, SQLite index)* | JSONL (Responses API) | Linear / Fork splits into a new file | `codex resume <id>` |
| **OpenCode** | `opencode` | `~/.local/share/opencode/opencode.db` *(older releases: `storage/` JSON)* | SQLite (`session` → `message` → `part`) | Linear / Fork creates a new row, Undo sets a `revert` marker | `opencode -s <id>` |
| **Command Code** | `cmd` / `cmdc` | `~/.commandcode/projects/<project-slug>/<id>.jsonl` *(+ `<id>.meta.json`)* | Append-only JSONL + JSON sidecar | Tree in a single file (`id` / `parentId`) | `cmd --session <path\|id>` |

### Out of v1 scope (possible v2+ extensions)
- **Not in v1:** Antigravity (`agy`), Gemini CLI, Cursor IDE / Windsurf (internal state in closed protobuf/SQLite that drifts easily or is locked while the IDE is open), Amp (threads stored mostly in the cloud).
- **v2 candidates:** GitHub Copilot CLI, Pi (`pi-coding-agent`), Cline CLI, Gemini CLI, Qwen Code, Kimi Code CLI, Goose.

---

## 2. Overall Architecture: Hub-and-Spoke via Canonical IR

Instead of writing $4 \times 3 = 12$ direct converters between every pair of agents, X-Code uses a **Hub-and-Spoke** architecture built around a normalized intermediate representation (**Canonical IR — `Transcript<Common>`**). It only needs **4 Readers + 4 Writers + 1 shared Sanitizer layer**.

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

### 2.1. Core Trait Model (`crates/x-code-core/src/traits.rs`)

Native format, conversion semantics, and disk I/O are fully separated:

1. **`Harness`**: Marker type bound to each agent's native `Body` type (`Transcript<H>`); for `Common`, `Body = Vec<Message>`.
2. **`TextParser` & `TextSerializer`**: Parse and render plain text (`from_text` / `to_text`) with no dependency on the filesystem or SQLite — enabling isolated unit tests and easy round-trip verification.
3. **`ToCommon` & `FromCommon`**: Bidirectional conversion `Transcript<Self> <-> Transcript<Common>`. Every cross-agent translation goes through `convert::<A, B>(transcript, policy)`.
4. **`SessionReader` & `SessionWriter`**: The actual I/O layer working against each agent's directory/DB:
   - `discover()`: Fast metadata scan of sessions (without parsing full message content).
   - `load(ref)` / `load_common(ref)`: Full read into `Transcript<H>` or `Transcript<Common>`.
   - `save(transcript)` / `save_common(common)`: Write a new session using the exact on-disk layout and return `Saved { id, reference }`.

---

## 3. Canonical IR (`Transcript<Common>`) & Sanitizer

> See the complete specification in [CANONICAL_IR.md](./CANONICAL_IR.md) and per-agent layouts in [docs/formats/](./README.md#native-session-formats-by-agent).

### 3.1. Normalized Data Model (`crates/x-code-core/src/ir.rs`)

All conversation history from the 4 agents is normalized into a single convention (following the Anthropic-style block structure):

- **`Meta`**: `id`, `source_harness`, `timestamp`, `cwd`, `git_branch`, `title`, `model`, `cli_version`.
- **`Body`**: Flat `Vec<Message>` in chronological order.
- **`Message`**: `role` (`User` | `Assistant`), `content: Vec<Block>`, `timestamp`, `model`, `stop_reason`.
  - `ToolResult` always sits on a `Role::User` turn.
- **`Block`** (5 variants):
  - `Text { text }`
  - `Thinking { text }`
  - `ToolUse { id, tool }` (`Tool`: `Write`, `Edit`, `MultiEdit`, `Patch`, `Bash`, `Read`, `Other`)
  - `ToolResult { tool_use_id, content, is_error }`
  - `Image { media_type, data }`

### 3.2. Clean Handoff Philosophy & Tool Call Normalization (`Tool` Enum)

X-Code follows a **hand-over-work-like-two-developers** philosophy: the target agent only needs to know **what the user prompted, what the previous agent answered, and which core edits/commands were performed** — it does not carry over the previous agent's internal reasoning (`thinking`) or agent-specific tools (`MCP`, subagents, custom skills), avoiding context noise, API 400 errors, and hallucinated calls to tools that don't exist.

| Component | Default Policy (`HandoffPolicy`) | Notes |
| :--- | :--- | :--- |
| **User Prompts** | **Keep as is** | User requests & feedback. |
| **Assistant Responses** | **Keep as is** | The previous agent's analysis, conclusions, and explanations. |
| **Core Edits & Execution** (`Write`, `Edit`, `MultiEdit`, `Bash`, `Read`) | **Map to target-native tools** | Preserves file-edit & core command history. |
| **Thinking / Reasoning** | **Drop entirely** | Avoids signature errors & saves context tokens. |
| **MCP / Custom / Subagent Tools (`Tool::Other`)** | **Drop the whole `(ToolUse, ToolResult)` pair** | Important results already appear in the assistant's text reply. |

| Canonical Core Tool | Claude Code | Codex CLI | OpenCode | Command Code |
| :--- | :--- | :--- | :--- | :--- |
| `Write` | `Write` | `apply_patch` (Add File) / `write_file` | `write` | `write` / `Write` |
| `Edit` / `MultiEdit` | `Edit` / `MultiEdit` | `apply_patch` (Update File) | `edit` | `edit` / `Edit` |
| `Bash` | `Bash` | `exec_command` / `shell` / `shell_command` | `bash` | `bash` / `shell` / `Bash` |
| `Read` | `Read` | `read_file` | `read` | `read` / `Read` |
| `Other { name, input }` | MCP / other tools *(dropped in Clean Handoff)* | MCP / other tools *(dropped)* | MCP / other tools *(dropped)* | MCP / other tools *(dropped)* |

### 3.3. The `handoff.rs` Layer (Clean Handoff Sanitizer)

Every session, once parsed into `Transcript<Common>`, goes through `handoff::apply()` before being written to the target agent:

1. **Linearize conversation branches (`tree.rs`):**
   - **Claude Code & Command Code:** Build the `uuid`/`parentUuid` (or `id`/`parentId`) tree, pick the **newest leaf**, then walk back to the root to drop branches abandoned via `/rewind`.
   - **OpenCode:** Skip messages after the `revert` marker.
   - **Codex CLI:** Transparently decompress old rollout files (`.jsonl.zst`) with `zstd`.
2. **Strip Thinking & MCP/Custom Tools:**
   - Drop every `Block::Thinking`.
   - Drop every `(ToolUse, ToolResult)` pair belonging to `Tool::Other` (MCP, subagents, agent-specific tools).
   - Keep Core Tool pairs (`Write`, `Edit`, `MultiEdit`, `Bash`, `Read`) intact.
3. **Repair Tool Call pairs & remove empty turns:**
   - Detect orphaned `ToolUse` blocks (e.g. interrupted with `Ctrl+C` before a `ToolResult`) and insert `ToolResult { is_error: true, content: "[interrupted]" }`; drop orphaned `ToolResult` blocks with no matching `ToolUse`.
   - Remove turns left empty after filtering and merge adjacent turns with the same `Role` so the conversation always alternates `User -> Assistant` validly.
4. **Immutability & traceability (non-destructive):**
   - Always mint a **brand-new session ID** in the target agent; **never overwrite** the source agent's original session file/DB.
   - Compute the target's project-binding metadata correctly (`<encoded-cwd>` for Claude/Command Code, `directory` for OpenCode, `cwd` in Codex's `session_meta`).

---

## 4. User Experience (Dual UX + PTY Hot-Switch)

Because a running coding agent usually keeps conversation history in memory and **cannot hot-reload** a new session file from disk mid-session, X-Code provides a dual experience combined with a **PTY Supervisor**:

### 4.1. In the Terminal — CLI, Unified Dashboard TUI & PTY Hot-Switch (`x-code` / `xc`)
The smoothest one-step experience to start fresh or jump directly between agents:

```bash
x-code                                   # Open the Agent Launcher (vertical 1-4) + Sessions Hub (`s`/`Tab`)
xc                                       # Short alias for `x-code`
xc --all                                 # Include machine-wide sessions from all 4 agents
xc agents                                # Check installed agents, versions, paths, session counts
xc run claude                            # Quick-launch an agent inside the PTY wrapper (hot-switch with Ctrl+])
xc list [--from <agent>]                 # Print the session list as a table / JSON
xc continue <id> --to <agent>            # Open natively (same agent) or via Clean Handoff into the target agent
xc convert <id> --to <agent>             # Only translate & write the target file, print the resume command (no launch)
xc install                               # Automatically install the /superresume slash command into all 4 agents
```

When opening a session in the **same agent it came from**, `open_in()` uses `native_resume_session()` to resume directly (**no file duplication**). Every agent started via `xc` / `xc run` runs inside the PTY supervisor, so you can press **`Ctrl+]`** at any time to reopen the Dashboard and return to, or hot-switch to, another agent/session.

### 4.2. Inside a Coding Agent — the `/superresume` Slash Command
Running `x-code install` generates thin wrappers that call back into the `x-code` binary in each agent's config directory:

| Agent | `/superresume` install location |
| :--- | :--- |
| **Claude Code** | `~/.claude/skills/superresume/SKILL.md` |
| **Codex CLI** | `~/.codex/skills/superresume/SKILL.md` |
| **OpenCode** | `~/.config/opencode/commands/superresume.md` |
| **Command Code** | `~/.commandcode/skills/superresume/SKILL.md` |

Behavior of `/superresume` when typed inside an open chat session:
- `/superresume to <agent>`: Translate the current session into a new native session of `<agent>` and return a ready-made resume command for the user to open in a terminal.
- `/superresume pull <id|latest>`: Call `x-code export` to extract normalized history from another agent's session and load it straight into the current session's context without restarting.

---

## 5. Rust Workspace Layout (Standalone)

```text
X-Code/
├── Cargo.toml                  # Workspace manifest (strict clippy, forbid unsafe)
├── docs/
│   ├── README.md               # Documentation index
│   ├── DESIGN.md               # Overall architecture document (this file)
│   ├── CANONICAL_IR.md         # Canonical IR spec, HandoffPolicy & 4-agent mapping table
│   ├── IMPLEMENTATION_PLAN.md  # Implementation roadmap
│   └── formats/                # Native session layout of each agent
│       ├── claude-code.md
│       ├── codex.md
│       ├── command-code.md
│       └── opencode.md
├── crates/
│   ├── x-code-core/          # Pure lib: IR, 4 Traits, Handoff Filter, Tree, 4 Harnesses
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── error.rs
│   │       ├── ir.rs           # Meta, Message, Block, Tool
│   │       ├── traits.rs       # Harness, TextParser, TextSerializer, SessionReader, SessionWriter, convert()
│   │       ├── handoff.rs      # Clean Handoff Policy (drop thinking/MCP, keep core edits)
│   │       ├── tree.rs         # Shared parentId DAG linearizer
│   │       ├── local.rs        # Multi-agent discovery, zero-duplication open_in & resume commands
│   │       └── harness/
│   │           ├── mod.rs
│   │           ├── claude_code.rs
│   │           ├── codex.rs
│   │           ├── opencode.rs
│   │           └── command_code.rs
│   └── x-code-cli/           # Binaries `x-code` & `xc`: CLI, Agent Registry, PTY, Ratatui Dashboard
│       └── src/
│           ├── lib.rs
│           ├── bin/
│           │   ├── x-code.rs
│           │   └── xc.rs
│           ├── agents.rs       # Parallel $PATH & version health check
│           ├── pty.rs          # portable-pty supervisor + Ctrl+] hot-switch
│           ├── tui.rs          # Vertical Agent Launcher + Sessions Hub
│           ├── exec.rs         # Direct native launcher (--direct)
│           └── installer.rs    # Embedded /superresume plugin installer
└── plugins/                    # /superresume templates for the 4 agents (embedded with include_str!)
```

---

## 6. Settled Architecture Decisions

1. **Standalone `x-code-core`:** Written from scratch for the 4 agents (**Claude Code, Codex CLI, OpenCode, Command Code**) to keep 100% control over the IR and `HandoffPolicy`, and to keep dependencies minimal.
2. **Clean Handoff by default & zero-duplication for the same agent:** Keep user prompts, assistant replies, and Core Edits/Execution (`Write`, `Edit`, `MultiEdit`, `Bash`, `Read`); drop `Thinking` and `MCP/Custom/Subagent` tools entirely; never convert needlessly when reopening a session in its source agent.
3. **No background daemon:** Two binaries `x-code` & `xc` + thin `.md` wrappers for `/superresume` installed via `x-code install`, with hot-switching handled directly by the PTY supervisor.
