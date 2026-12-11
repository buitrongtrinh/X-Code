//! Runtime-injected hooks/plugins/mods and `hook-bridge` handler for `/x-resume`.
//!
//! Each wrapped PTY session creates a transient temp directory containing a bound
//! [`HubSocket`](crate::ipc::HubSocket) (`SUPERCODE_SOCK`) and harness-specific
//! hook/plugin/mod wiring so `/x-resume` works out-of-the-box without mutating
//! user configuration files.

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use serde_json::{Map, Value, json};
use x_code_core::HarnessId;

use crate::ipc::{
    HookRequest, HubSocket, SUPERCODE_BIN_ENV, SUPERCODE_SOCK_ENV, send_hook_request_from_env,
    send_hook_request_to, sock_path_from_env,
};

static NEXT_RUNTIME_SEQ: AtomicU64 = AtomicU64::new(0);

const BLOCK_REASON: &str = "Handled by X-Code (/x-resume)";
const MANAGED_MARKER: &str = "<!-- supercode:x-resume -->";
const OLD_MANAGED_MARKER: &str = "<!-- supercode:resume-x -->";
const SAFE_FALLBACK_TEXT: &str = "This slash command is handled by X-Code (`x-code` / `xc`). If you are reading this as a prompt, this agent was not launched via `x-code` (`xc`). Do NOT run `x-code` or `xc`, do NOT run shell probes, and do NOT open any new terminal window (such as ptyxis). Simply tell the user to launch this agent through `x-code` or `xc` to use `/x-resume`.";

/// Extra CLI arguments and environment variables injected into the spawned child agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InjectedLaunch {
    pub extra_args: Vec<String>,
    pub extra_env: Vec<(String, String)>,
}

struct ManagedFileLease {
    lease_file: PathBuf,
    lease_dir: PathBuf,
    managed_file: PathBuf,
    cleanup_empty_parent: bool,
}

impl ManagedFileLease {
    fn acquire(
        lease_root: &Path,
        harness_tag: &str,
        managed_file: PathBuf,
        cleanup_empty_parent: bool,
    ) -> Option<Self> {
        let lease_dir = lease_root.join(harness_tag);
        std::fs::create_dir_all(&lease_dir).ok()?;
        let seq = NEXT_RUNTIME_SEQ.fetch_add(1, Ordering::Relaxed);
        let lease_file = lease_dir.join(format!("lease-{}-{seq}", std::process::id()));
        std::fs::write(&lease_file, b"").ok()?;
        Some(Self {
            lease_file,
            lease_dir,
            managed_file,
            cleanup_empty_parent,
        })
    }

    fn release(&self) {
        let _ = std::fs::remove_file(&self.lease_file);
        let mut has_active = false;
        if let Ok(entries) = std::fs::read_dir(&self.lease_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let alive = entry
                    .file_name()
                    .to_str()
                    .and_then(parse_lease_pid)
                    .is_some_and(pid_is_alive);
                if alive {
                    has_active = true;
                } else {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        if !has_active {
            remove_if_managed(&self.managed_file, self.cleanup_empty_parent);
            let _ = std::fs::remove_dir(&self.lease_dir);
        }
    }
}

fn parse_lease_pid(file_name: &str) -> Option<u32> {
    let rest = file_name.strip_prefix("lease-")?;
    let (pid_str, _) = rest.split_once('-')?;
    pid_str.parse::<u32>().ok()
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let Some(p) = rustix::process::Pid::from_raw(raw) else {
        return false;
    };
    match rustix::process::test_kill_process(p) {
        Ok(()) => true,
        Err(err) => err != rustix::io::Errno::SRCH,
    }
}

#[cfg(not(unix))]
fn pid_is_alive(_pid: u32) -> bool {
    true
}

fn is_managed_content(text: &str) -> bool {
    text.contains(MANAGED_MARKER) || text.contains(OLD_MANAGED_MARKER)
}

fn is_managed_file(path: &Path) -> bool {
    path.is_file() && std::fs::read_to_string(path).is_ok_and(|s| is_managed_content(&s))
}

fn remove_if_managed(path: &Path, remove_empty_parent: bool) {
    if !is_managed_file(path) {
        return;
    }
    let _ = std::fs::remove_file(path);
    if remove_empty_parent && let Some(parent) = path.parent() {
        let _ = std::fs::remove_dir(parent);
    }
}

/// Per-PTY-session runtime directory, IPC listener, and injected launch configuration.
///
/// The temporary directory, socket file, and transient command/skill leases are
/// cleaned up automatically on drop.
pub struct SessionRuntime {
    dir: PathBuf,
    hub: HubSocket,
    injected: InjectedLaunch,
    lease: Option<ManagedFileLease>,
}

impl SessionRuntime {
    /// Creates an isolated runtime dir, binds `SUPERCODE_SOCK`, and prepares hook injection
    /// for `harness`.
    pub fn prepare(harness: HarnessId) -> Result<Self, String> {
        let lease_root = std::env::temp_dir().join("x-code-leases");
        let lease = match harness {
            HarnessId::ClaudeCode => resolve_claude_config_dir()
                .and_then(|cfg_dir| ensure_claude_command_file(&cfg_dir).ok())
                .filter(|p| is_managed_file(p))
                .and_then(|p| ManagedFileLease::acquire(&lease_root, "claude", p, false)),
            HarnessId::Antigravity => resolve_antigravity_config_dir()
                .and_then(|cfg_dir| ensure_antigravity_skill_file(&cfg_dir).ok())
                .filter(|p| is_managed_file(p))
                .and_then(|p| ManagedFileLease::acquire(&lease_root, "agy", p, true)),
            HarnessId::OpenCode => {
                if let Some(cfg_dir) = resolve_opencode_config_dir() {
                    cleanup_stale_opencode_command_file(&cfg_dir);
                }
                None
            }
            HarnessId::Codex | HarnessId::CommandCode => None,
        };
        let dir = create_runtime_dir()?;
        let sock_path = dir.join("hub.sock");
        let hub = HubSocket::bind(sock_path)?;
        let bin_path = resolve_supercode_bin();
        let injected = prepare_runtime_injection(harness, &dir, hub.path(), &bin_path)?;
        Ok(Self {
            dir,
            hub,
            injected,
            lease,
        })
    }

    /// Returns the bound Hub Unix socket listener.
    #[must_use]
    pub fn hub(&self) -> &HubSocket {
        &self.hub
    }

    /// Returns the injected CLI args and environment variables for the child agent.
    #[must_use]
    pub fn injected(&self) -> &InjectedLaunch {
        &self.injected
    }
}

impl Drop for SessionRuntime {
    fn drop(&mut self) {
        if let Some(lease) = &self.lease {
            lease.release();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn create_runtime_dir() -> Result<PathBuf, String> {
    let seq = NEXT_RUNTIME_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("x-code-hub-{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create runtime dir {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

fn resolve_supercode_bin() -> String {
    std::env::current_exe()
        .ok()
        .filter(|p| p.is_file())
        .map_or_else(|| "x-code".to_string(), |p| p.display().to_string())
}

/// Generates transient hook/plugin/mod files and launch arguments for `harness`
/// inside `runtime_dir`.
pub fn prepare_runtime_injection(
    harness: HarnessId,
    runtime_dir: &Path,
    sock_path: &Path,
    supercode_bin: &str,
) -> Result<InjectedLaunch, String> {
    std::fs::create_dir_all(runtime_dir)
        .map_err(|e| format!("failed to create {}: {e}", runtime_dir.display()))?;

    let mut extra_env = vec![
        (
            SUPERCODE_SOCK_ENV.to_string(),
            sock_path.display().to_string(),
        ),
        (SUPERCODE_BIN_ENV.to_string(), supercode_bin.to_string()),
    ];

    let extra_args = match harness {
        HarnessId::ClaudeCode => inject_claude_code(runtime_dir, supercode_bin)?,
        // Codex CLI 0.173+ uses hooks.json + interactive `/hooks` trust and Antigravity
        // triggers via transient skill + PTY interception cleanly.
        HarnessId::Codex | HarnessId::Antigravity => Vec::new(),
        HarnessId::OpenCode => {
            let existing = std::env::var("OPENCODE_CONFIG_CONTENT").ok();
            let merged = build_opencode_command_config(existing.as_deref())?;
            extra_env.push(("OPENCODE_CONFIG_CONTENT".to_string(), merged));
            vec!["--standalone".to_string()]
        }
        HarnessId::CommandCode => inject_command_code(runtime_dir)?,
    };

    Ok(InjectedLaunch {
        extra_args,
        extra_env,
    })
}

fn resolve_claude_config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".claude"))
}

fn resolve_opencode_config_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("opencode"));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".config").join("opencode"))
}

fn resolve_antigravity_config_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".gemini").join("config"))
}

/// Ensures `<agy_config_dir>/skills/x-resume/SKILL.md` exists so Antigravity exposes
/// `/x-resume` in its slash menu, while preserving unmanaged user files.
pub fn ensure_antigravity_skill_file(config_dir: &Path) -> Result<PathBuf, String> {
    let skill_dir = config_dir.join("skills").join("x-resume");
    std::fs::create_dir_all(&skill_dir)
        .map_err(|e| format!("failed to create {}: {e}", skill_dir.display()))?;

    let skill_path = skill_dir.join("SKILL.md");
    if skill_path.exists() {
        let existing = std::fs::read_to_string(&skill_path).unwrap_or_default();
        if !existing.contains(MANAGED_MARKER) {
            return Ok(skill_path);
        }
    }

    let skill_md = format!(
        "---\n\
         name: x-resume\n\
         description: Open the X-Code cross-agent session switcher\n\
         ---\n\n\
         {MANAGED_MARKER}\n\
         {SAFE_FALLBACK_TEXT}\n"
    );
    std::fs::write(&skill_path, skill_md)
        .map_err(|e| format!("failed to write {}: {e}", skill_path.display()))?;
    Ok(skill_path)
}

fn ensure_managed_command_file(
    config_dir: &Path,
    disable_model_invocation: bool,
) -> Result<PathBuf, String> {
    let commands_dir = config_dir.join("commands");
    std::fs::create_dir_all(&commands_dir)
        .map_err(|e| format!("failed to create {}: {e}", commands_dir.display()))?;

    remove_if_managed(&commands_dir.join("resume-x.md"), false);

    let cmd_path = commands_dir.join("x-resume.md");
    if cmd_path.exists() {
        let existing = std::fs::read_to_string(&cmd_path).unwrap_or_default();
        if !existing.contains(MANAGED_MARKER) {
            return Ok(cmd_path);
        }
    }

    let extra_frontmatter = if disable_model_invocation {
        "disable-model-invocation: true\n"
    } else {
        ""
    };
    let cmd_md = format!(
        "---\n\
         description: Open the X-Code cross-agent session switcher\n\
         {extra_frontmatter}\
         ---\n\n\
         {MANAGED_MARKER}\n\
         {SAFE_FALLBACK_TEXT}\n"
    );
    std::fs::write(&cmd_path, cmd_md)
        .map_err(|e| format!("failed to write {}: {e}", cmd_path.display()))?;
    Ok(cmd_path)
}

/// Ensures `<claude_config_dir>/commands/x-resume.md` exists while a `ClaudeCode`
/// `X-Code` session is active, preserving unmanaged user files.
pub fn ensure_claude_command_file(claude_config_dir: &Path) -> Result<PathBuf, String> {
    ensure_managed_command_file(claude_config_dir, true)
}

fn cleanup_stale_opencode_command_file(opencode_config_dir: &Path) {
    let commands_dir = opencode_config_dir.join("commands");
    remove_if_managed(&commands_dir.join("x-resume.md"), false);
    remove_if_managed(&commands_dir.join("resume-x.md"), false);
}

fn build_opencode_command_config(existing: Option<&str>) -> Result<String, String> {
    let mut root = existing
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();

    let commands = root
        .entry("command")
        .or_insert_with(|| Value::Object(Map::new()));
    if !commands.is_object() {
        *commands = Value::Object(Map::new());
    }
    if let Value::Object(cmd_map) = commands {
        cmd_map.insert(
            "x-resume".to_string(),
            json!({
                "description": "Open the X-Code cross-agent session switcher",
                "template": SAFE_FALLBACK_TEXT
            }),
        );
    }

    serde_json::to_string(&Value::Object(root)).map_err(|e| e.to_string())
}

fn inject_claude_code(runtime_dir: &Path, supercode_bin: &str) -> Result<Vec<String>, String> {
    // Register UserPromptSubmit via `--settings` only so the hook fires once per prompt.
    let hook_cmd = format!(
        "{} hook-bridge --harness claude",
        shell_quote(supercode_bin)
    );
    let settings = json!({
        "hooks": {
            "UserPromptSubmit": [
                {
                    "matcher": "",
                    "hooks": [
                        {
                            "type": "command",
                            "command": hook_cmd,
                            "timeout": 3600
                        }
                    ]
                }
            ]
        }
    });
    let settings_path = runtime_dir.join("claude-settings.json");
    std::fs::write(
        &settings_path,
        serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("failed to write {}: {e}", settings_path.display()))?;

    Ok(vec![
        "--settings".to_string(),
        settings_path.display().to_string(),
    ])
}

fn inject_command_code(runtime_dir: &Path) -> Result<Vec<String>, String> {
    let mod_path = runtime_dir.join("commandcode-mod.ts");
    let mod_src = r#"import { spawnSync } from "node:child_process";

function triggerSuperCode(cwd?: string, sessionId?: string): void {
  const bin = process.env.SUPERCODE_BIN || "x-code";
  const args = ["hook-bridge", "--harness", "cmd", "--trigger", "--cwd", cwd || process.cwd()];
  if (sessionId) {
    args.push("--session-id", sessionId);
  }
  spawnSync(bin, args, { stdio: "ignore" });
}

export default function (cmd: {
  addCommand?: (spec: Record<string, unknown>) => void;
  hooks?: (spec: Record<string, unknown>) => void;
}) {
  cmd.addCommand?.({
    name: "x-resume",
    description: "Open the X-Code cross-agent session switcher",
    handler: (ctx?: { cwd?: string }) => {
      triggerSuperCode(ctx?.cwd);
      return { message: "Returned from X-Code" };
    },
  });

  cmd.hooks?.({
    transformInput: (input: string | { text?: string }) => {
      const raw = typeof input === "string" ? input : (input?.text ?? "");
      const first = raw.trim().split(/\s+/)[0]?.toLowerCase() ?? "";
      if (first === "/x-resume") {
        triggerSuperCode();
        return { action: "handled", message: "Returned from X-Code" };
      }
      return { action: "continue" };
    },
  });
}
"#;
    std::fs::write(&mod_path, mod_src)
        .map_err(|e| format!("failed to write {}: {e}", mod_path.display()))?;
    Ok(vec!["--mod".to_string(), mod_path.display().to_string()])
}

fn shell_quote(raw: &str) -> String {
    if raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
    {
        return raw.to_string();
    }
    let escaped = raw.replace('\'', "'\\''");
    format!("'{escaped}'")
}

/// Returns `true` when `prompt` invokes `/x-resume` (or `/x-code:x-resume` / `/xcode:x-resume` / `/supercode:x-resume`).
#[must_use]
pub fn is_x_resume_prompt(prompt: &str) -> bool {
    let Some(first) = prompt.split_whitespace().next() else {
        return false;
    };
    matches!(
        first.to_ascii_lowercase().as_str(),
        "/x-resume" | "/x-code:x-resume" | "/xcode:x-resume" | "/supercode:x-resume"
    )
}

/// Arguments for the hidden `x-code hook-bridge` subcommand.
#[derive(Debug, Clone)]
pub struct HookBridgeArgs {
    pub harness: HarnessId,
    pub trigger: bool,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub transcript_path: Option<String>,
}

/// Decision produced by [`handle_prompt_json`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookBridgeOutcome {
    Passthrough,
    BlockJson(String),
    BlockExitCode(u8),
}

#[derive(Debug, Deserialize)]
struct HookStdinPayload {
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    transcript_path: Option<String>,
}

/// Evaluates a JSON prompt-hook payload from `stdin_text` and notifies the Hub when
/// `/x-resume` is triggered.
pub fn handle_prompt_json(
    harness: HarnessId,
    stdin_text: &str,
    sock_path: Option<&Path>,
) -> Result<HookBridgeOutcome, String> {
    let Some(sock) = sock_path else {
        return Ok(HookBridgeOutcome::Passthrough);
    };
    let Ok(payload) = serde_json::from_str::<HookStdinPayload>(stdin_text) else {
        return Ok(HookBridgeOutcome::Passthrough);
    };
    if !is_x_resume_prompt(&payload.prompt) {
        return Ok(HookBridgeOutcome::Passthrough);
    }

    let req = HookRequest {
        command: "/x-resume".to_string(),
        session_id: payload.session_id.filter(|s| !s.trim().is_empty()),
        cwd: payload.cwd.filter(|s| !s.trim().is_empty()),
        transcript_path: payload.transcript_path.filter(|s| !s.trim().is_empty()),
    };
    let _ = send_hook_request_to(sock, &req)?;

    match harness {
        HarnessId::ClaudeCode => {
            let block = json!({
                "decision": "block",
                "reason": BLOCK_REASON
            });
            Ok(HookBridgeOutcome::BlockJson(
                serde_json::to_string(&block).map_err(|e| e.to_string())?,
            ))
        }
        HarnessId::Codex
        | HarnessId::OpenCode
        | HarnessId::CommandCode
        | HarnessId::Antigravity => Ok(HookBridgeOutcome::BlockExitCode(2)),
    }
}

/// Entrypoint for `x-code hook-bridge`.
pub fn run_hook_bridge(args: &HookBridgeArgs) -> Result<ExitCode, String> {
    let sock = sock_path_from_env();

    if args.trigger {
        if sock.is_some() {
            let req = HookRequest {
                command: "/x-resume".to_string(),
                session_id: args.session_id.clone().filter(|s| !s.trim().is_empty()),
                cwd: args.cwd.clone().filter(|s| !s.trim().is_empty()),
                transcript_path: args
                    .transcript_path
                    .clone()
                    .filter(|s| !s.trim().is_empty()),
            };
            let _ = send_hook_request_from_env(&req)?;
        }
        return Ok(ExitCode::SUCCESS);
    }

    let mut stdin_text = String::new();
    io::stdin()
        .read_to_string(&mut stdin_text)
        .map_err(|e| format!("failed to read hook stdin: {e}"))?;

    match handle_prompt_json(args.harness, &stdin_text, sock.as_deref())? {
        HookBridgeOutcome::Passthrough => Ok(ExitCode::SUCCESS),
        HookBridgeOutcome::BlockJson(json_line) => {
            let _ = writeln!(io::stdout(), "{json_line}");
            let _ = io::stdout().flush();
            Ok(ExitCode::SUCCESS)
        }
        HookBridgeOutcome::BlockExitCode(code) => {
            let _ = writeln!(io::stderr(), "{BLOCK_REASON}");
            Ok(ExitCode::from(code))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use serde_json::Value;
    use std::thread;

    use super::*;
    use crate::ipc::HookAction;

    fn make_temp_dir(label: &str) -> Result<PathBuf, String> {
        let seq = NEXT_RUNTIME_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("sc-hook-test-{label}-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(dir)
    }

    #[test]
    fn prompt_matcher_accepts_x_resume_variants_only() {
        assert!(is_x_resume_prompt("/x-resume"));
        assert!(is_x_resume_prompt("  /X-Resume  "));
        assert!(is_x_resume_prompt("/x-code:x-resume"));
        assert!(is_x_resume_prompt("/xcode:x-resume"));
        assert!(is_x_resume_prompt("/supercode:x-resume"));
        assert!(is_x_resume_prompt("/x-resume extra args"));

        assert!(!is_x_resume_prompt(""));
        assert!(!is_x_resume_prompt("/resume"));
        assert!(!is_x_resume_prompt("/resume-x"));
        assert!(!is_x_resume_prompt("/superresume"));
        assert!(!is_x_resume_prompt("/x-resume-other"));
        assert!(!is_x_resume_prompt("hello /x-resume"));
    }

    #[test]
    fn runtime_injection_generates_expected_configs_for_all_harnesses() -> Result<(), String> {
        let dir = make_temp_dir("inject")?;
        let sock = dir.join("hub.sock");

        let claude = prepare_runtime_injection(
            HarnessId::ClaudeCode,
            &dir.join("claude"),
            &sock,
            "/usr/local/bin/supercode",
        )?;
        assert_eq!(claude.extra_args.len(), 2);
        assert_eq!(claude.extra_args[0], "--settings");
        let settings_text =
            std::fs::read_to_string(&claude.extra_args[1]).map_err(|e| e.to_string())?;
        assert!(settings_text.contains("UserPromptSubmit"));
        assert!(settings_text.contains("hook-bridge --harness claude"));

        let codex = prepare_runtime_injection(
            HarnessId::Codex,
            &dir.join("codex"),
            &sock,
            "/path with space/supercode",
        )?;
        assert_eq!(codex.extra_args, Vec::<String>::new());

        let opencode = prepare_runtime_injection(
            HarnessId::OpenCode,
            &dir.join("opencode"),
            &sock,
            "supercode",
        )?;
        assert_eq!(opencode.extra_args, vec!["--standalone".to_string()]);
        let oc_cfg = opencode
            .extra_env
            .iter()
            .find(|(k, _)| k == "OPENCODE_CONFIG_CONTENT")
            .map(|(_, v)| v.as_str())
            .ok_or_else(|| "missing OPENCODE_CONFIG_CONTENT".to_string())?;
        let oc_val: Value = serde_json::from_str(oc_cfg).map_err(|e| e.to_string())?;
        assert!(oc_val["command"]["x-resume"].is_object());
        assert!(oc_val.get("plugin").is_none());

        let merged = build_opencode_command_config(Some(r#"{"theme":"dark"}"#))?;
        let merged_val: Value = serde_json::from_str(&merged).map_err(|e| e.to_string())?;
        assert_eq!(merged_val["theme"], "dark");
        assert!(merged_val["command"]["x-resume"].is_object());

        let cmd = prepare_runtime_injection(
            HarnessId::CommandCode,
            &dir.join("cmd"),
            &sock,
            "supercode",
        )?;
        assert_eq!(cmd.extra_args.len(), 2);
        assert_eq!(cmd.extra_args[0], "--mod");
        assert!(Path::new(&cmd.extra_args[1]).is_file());

        let agy = prepare_runtime_injection(
            HarnessId::Antigravity,
            &dir.join("agy"),
            &sock,
            "supercode",
        )?;
        assert_eq!(agy.extra_args, Vec::<String>::new());

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn ensure_antigravity_skill_file_writes_idempotently_and_preserves_unmanaged()
    -> Result<(), String> {
        let dir = make_temp_dir("agy-skill")?;
        let path = ensure_antigravity_skill_file(&dir)?;
        assert_eq!(path, dir.join("skills/x-resume/SKILL.md"));
        let first = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        assert!(first.contains(MANAGED_MARKER));
        assert!(first.contains("name: x-resume"));

        let custom = "custom antigravity x-resume skill\n";
        std::fs::write(&path, custom).map_err(|e| e.to_string())?;
        let preserved = ensure_antigravity_skill_file(&dir)?;
        assert_eq!(preserved, path);
        let after = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        assert_eq!(after, custom);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn handle_prompt_json_passthrough_and_live_socket_blocks() -> Result<(), String> {
        let dir = make_temp_dir("bridge")?;
        let sock_path = dir.join("hub.sock");
        let hub = HubSocket::bind(sock_path.clone())?;

        // Non-matching prompt passes through without touching socket.
        let pass = handle_prompt_json(
            HarnessId::ClaudeCode,
            r#"{"prompt":"explain main.rs","session_id":"s1"}"#,
            Some(&sock_path),
        )?;
        assert_eq!(pass, HookBridgeOutcome::Passthrough);

        // Claude Code /x-resume blocks via JSON on stdout.
        let sock_for_claude = sock_path.clone();
        let claude_handle = thread::spawn(move || {
            handle_prompt_json(
                HarnessId::ClaudeCode,
                r#"{"prompt":"/supercode:x-resume","session_id":"ses-c1","cwd":"/repo/app","transcript_path":"/tmp/t.jsonl"}"#,
                Some(&sock_for_claude),
            )
        });
        let (req, pending) = loop {
            if let Some(pair) = hub.accept_request() {
                break pair;
            }
            thread::yield_now();
        };
        assert_eq!(req.session_id.as_deref(), Some("ses-c1"));
        assert_eq!(req.cwd.as_deref(), Some("/repo/app"));
        assert_eq!(req.transcript_path.as_deref(), Some("/tmp/t.jsonl"));
        pending.reply(HookAction::Return);
        let claude_out = claude_handle
            .join()
            .map_err(|_| "claude bridge thread panicked".to_string())??;
        match claude_out {
            HookBridgeOutcome::BlockJson(s) => {
                let v: Value = serde_json::from_str(&s).map_err(|e| e.to_string())?;
                assert_eq!(v["decision"], "block");
            }
            other => return Err(format!("expected BlockJson, got {other:?}")),
        }

        // Codex /x-resume blocks via exit code 2.
        let sock_for_codex = sock_path.clone();
        let codex_handle = thread::spawn(move || {
            handle_prompt_json(
                HarnessId::Codex,
                r#"{"prompt":"/x-resume","session_id":"ses-x1","cwd":"/repo/app"}"#,
                Some(&sock_for_codex),
            )
        });
        let (req2, pending2) = loop {
            if let Some(pair) = hub.accept_request() {
                break pair;
            }
            thread::yield_now();
        };
        assert_eq!(req2.session_id.as_deref(), Some("ses-x1"));
        pending2.reply(HookAction::Switch);
        let codex_out = codex_handle
            .join()
            .map_err(|_| "codex bridge thread panicked".to_string())??;
        assert_eq!(codex_out, HookBridgeOutcome::BlockExitCode(2));

        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn ensure_claude_command_file_writes_idempotently_and_preserves_unmanaged() -> Result<(), String>
    {
        let dir = make_temp_dir("claude-cmd")?;
        let stale_old = dir.join("commands/resume-x.md");
        std::fs::create_dir_all(dir.join("commands")).map_err(|e| e.to_string())?;
        std::fs::write(&stale_old, format!("{OLD_MANAGED_MARKER}\nstale\n"))
            .map_err(|e| e.to_string())?;

        let path = ensure_claude_command_file(&dir)?;
        assert_eq!(path, dir.join("commands/x-resume.md"));
        assert!(!stale_old.exists());
        let first = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        assert!(first.contains(MANAGED_MARKER));
        assert!(first.contains("disable-model-invocation: true"));

        // Re-running overwrites/keeps managed file cleanly.
        let path_again = ensure_claude_command_file(&dir)?;
        assert_eq!(path_again, path);
        let second = std::fs::read_to_string(&path_again).map_err(|e| e.to_string())?;
        assert_eq!(second, first);

        // Unmanaged user file without marker must be preserved intact.
        let custom = "user custom x-resume command\n";
        std::fs::write(&path, custom).map_err(|e| e.to_string())?;
        let preserved = ensure_claude_command_file(&dir)?;
        assert_eq!(preserved, path);
        let after = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        assert_eq!(after, custom);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn managed_lease_cleans_up_when_last_session_exits_and_keeps_active() -> Result<(), String> {
        let dir = make_temp_dir("lease")?;
        let lease_root = dir.join("leases");
        let cfg = dir.join("agy-cfg");
        let skill_path = ensure_antigravity_skill_file(&cfg)?;
        assert!(skill_path.is_file());

        let lease1 = ManagedFileLease::acquire(&lease_root, "agy", skill_path.clone(), true)
            .ok_or_else(|| "lease1 failed".to_string())?;
        let lease2 = ManagedFileLease::acquire(&lease_root, "agy", skill_path.clone(), true)
            .ok_or_else(|| "lease2 failed".to_string())?;

        // Dropping the first lease keeps the file intact while the second session is active.
        lease1.release();
        assert!(skill_path.is_file());

        // Dropping the last lease deletes the managed skill and its empty directory.
        lease2.release();
        assert!(!skill_path.exists());
        assert!(!cfg.join("skills/x-resume").exists());

        // Stale OpenCode command cleanup preserves unmanaged user files.
        let oc_cfg = dir.join("oc-cfg");
        let managed_oc = ensure_managed_command_file(&oc_cfg, false)?;
        assert!(managed_oc.is_file());
        cleanup_stale_opencode_command_file(&oc_cfg);
        assert!(!managed_oc.exists());

        std::fs::write(&managed_oc, "custom user command\n").map_err(|e| e.to_string())?;
        cleanup_stale_opencode_command_file(&oc_cfg);
        assert!(managed_oc.is_file());

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
