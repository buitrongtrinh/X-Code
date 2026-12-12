# X-Code — Technical Documentation

The `docs/` directory contains the architecture specification, the **Canonical IR (`Transcript<Common>`)** model, and the native session storage layout of the 5 coding agents supported by `x-code-core`.

---

## Document Index

| Document | Contents |
| :--- | :--- |
| [DESIGN.md](./DESIGN.md) | Overall Hub-and-Spoke architecture, the 4 core trait groups, Clean Handoff, CLI/TUI/PTY Hot-Switch UX (`Ctrl+]`), `/superresume`, and workspace layout. |
| [CANONICAL_IR.md](./CANONICAL_IR.md) | Detailed Canonical IR specification (`Meta`, `Message`, `Block`, `Tool`), the `HandoffPolicy` / `handoff::apply()` mechanism, and the full mapping table for all 5 agents. |
| [IMPLEMENTATION_PLAN.md](./IMPLEMENTATION_PLAN.md) | Phased implementation roadmap, Definition of Done for each phase, and testing / risk-mitigation strategy. |

### Native Session Formats by Agent

| Agent | CLI Alias | Required Version (Verified) | Local Storage | Format | Rewind / Branch Model | Native Resume Command | Details |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Claude Code** | `claude` | `>=2.1.0` (`2.1.346`) | `~/.claude/projects/<encoded-cwd>/<uuid>.jsonl` | Append-only JSONL | DAG tree in a single file (`uuid` / `parentUuid`) | `claude --resume <id>` | [claude-code.md](./formats/claude-code.md) |
| **Codex CLI** | `codex` | `>=0.149.0` (`0.177.3`) | `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-*.jsonl` *(+ `.jsonl.zst`)* | JSONL (Responses API) + `session_index.jsonl` | Linear | `codex resume <id>` | [codex.md](./formats/codex.md) |
| **OpenCode** | `opencode` | `>=2.0.0` (`2.5.1`) | `~/.local/share/opencode/opencode.db` | SQLite (v1 & v2) + JSON Export/Import | Ordered + `revert` marker | `opencode -s <id>` | [opencode.md](./formats/opencode.md) |
| **Antigravity** | `agy` | `>=1.5.0` (`1.5.30`) | `~/.gemini/antigravity-cli/` | SQLite + Protobuf + JSONL | Linear | `agy --resume <id>` | [antigravity.md](./formats/antigravity.md) |
| **Command Code** *(coming soon)* | `cmd` | `>=1.93.5` (`1.96.1`) | `~/.commandcode/projects/<slug>/<id>.jsonl` *(+ `.meta.json`)* | Append-only JSONL (V3/V2) + JSON sidecar | DAG tree in a single file (`id` / `parentId`) | `cmd --session <path>` | [command-code.md](./formats/command-code.md) |

Verified versions are tracked in `HarnessId::verified_version()` (`crates/x-code-core/src/harness/mod.rs`) and bumped automatically by the [Agent compat](../.github/workflows/agent-compat.yml) workflow when upstream releases pass the checks in `scripts/agent_compat.py`.
