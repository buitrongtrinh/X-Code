//! `x-code` (`xc`) CLI entry point — Universal Coding Agent Launcher & Session Hub.

mod agents;
mod exec;
mod hook;
mod ipc;
mod pty;
mod tui;

use std::io::{self, IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use x_code_core::{
    HandoffPolicy, HarnessId, LocalSession, WrittenSession, discover_all, discover_for_cwd,
    render_markdown, resolve_session,
};

use agents::{
    AgentInfo, candidate_binaries, detect_all_agents, detect_all_agents_fast,
    detect_all_agents_with_progress, find_in_path, refresh_agent_counts,
};
use hook::{HookBridgeArgs, run_hook_bridge};
use pty::{LaunchSpec, SupervisorDecision};
use tui::{DashboardAction, DashboardConfig, InitialScreen};

#[derive(Parser)]
#[command(
    name = "x-code",
    version,
    about = "X-Code — Universal Coding Agent Launcher & Cross-Agent Session Hub."
)]
struct Cli {
    /// Include sessions across all directories instead of filtering to the current repo/cwd.
    #[arg(short, long, global = true)]
    all: bool,

    /// Bypass the PTY wrapper and exec the target agent directly (disables `/x-resume` hot-switch).
    #[arg(long, global = true)]
    direct: bool,

    /// Open the dashboard directly on the cross-agent Sessions Hub instead of the Agent Launcher.
    #[arg(long)]
    sessions: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Check installed coding agents, binary paths, versions, and session counts.
    #[command(alias = "doctor")]
    Agents {
        /// Emit machine-readable JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Launch a fresh coding agent session inside X-Code's hot-switch PTY wrapper.
    Run {
        /// Target agent (`claude`, `codex`, `opencode`, `cmd`).
        agent: HarnessId,
        /// Extra arguments forwarded directly to the agent binary.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List discovered local sessions across coding agents.
    List {
        /// Filter by source agent (`claude`, `codex`, `opencode`, `cmd`).
        #[arg(long)]
        from: Option<HarnessId>,
        /// Maximum number of sessions to show.
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
        /// Emit machine-readable JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Convert a session into a brand-new native session for another agent (without launching).
    Convert {
        /// Session ID, unambiguous ID prefix, or `latest`.
        selector: String,
        /// Target agent (`claude`, `codex`, `opencode`, `cmd`).
        #[arg(long)]
        to: HarnessId,
        /// Restrict lookup to a specific source agent.
        #[arg(long)]
        from: Option<HarnessId>,
        /// Emit machine-readable JSON result.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        policy: PolicyFlags,
    },
    /// Open a session in the target agent (native when same agent, Clean Handoff when cross-agent).
    Continue {
        /// Session ID, unambiguous ID prefix, or `latest`.
        selector: String,
        /// Target agent (`claude`, `codex`, `opencode`, `cmd`).
        #[arg(long)]
        to: HarnessId,
        /// Restrict lookup to a specific source agent.
        #[arg(long)]
        from: Option<HarnessId>,
        #[command(flatten)]
        policy: PolicyFlags,
    },
    /// Export a Clean Handoff transcript (Markdown or JSON).
    Export {
        /// Session ID, unambiguous ID prefix, or `latest`.
        #[arg(default_value = "latest")]
        selector: String,
        /// Output format (`markdown` or `json`).
        #[arg(long, value_enum, default_value_t = ExportFormat::Markdown)]
        format: ExportFormat,
        /// Restrict lookup to a specific source agent.
        #[arg(long)]
        from: Option<HarnessId>,
        #[command(flatten)]
        policy: PolicyFlags,
    },
    /// Generate shell completion scripts (`bash`, `zsh`, `fish`).
    Completion {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Update `x-code` and `xc` to the latest (or specified) GitHub Release.
    #[command(visible_alias = "upgrade")]
    Update {
        /// Specific release tag to install, e.g. `v0.1.2` (defaults to latest).
        #[arg(long)]
        version: Option<String>,
    },
    /// Remove the installed `x-code` and `xc` binaries (leaves agent sessions untouched).
    Uninstall {
        /// Skip confirmation prompt.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Internal hook bridge invoked by agent hooks/plugins/mods over `SUPERCODE_SOCK`.
    #[command(hide = true, name = "hook-bridge")]
    HookBridge {
        /// Target agent (`claude`, `codex`, `opencode`, `cmd`).
        #[arg(long)]
        harness: HarnessId,
        /// Trigger directly using CLI args instead of reading prompt JSON from stdin.
        #[arg(long)]
        trigger: bool,
        /// Active agent session ID (if known).
        #[arg(long)]
        session_id: Option<String>,
        /// Active working directory.
        #[arg(long)]
        cwd: Option<String>,
        /// Active session transcript path (if known).
        #[arg(long)]
        transcript_path: Option<String>,
    },
}

#[derive(Args, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
struct PolicyFlags {
    /// Retain internal thinking/reasoning blocks instead of stripping them.
    #[arg(long)]
    keep_thinking: bool,
    /// Retain non-core / MCP / custom tool calls instead of stripping them.
    #[arg(long)]
    keep_non_core_tools: bool,
    /// Strip `Read` tool calls as well, keeping only file edits (`Write`/`Edit`/`Patch`) and `Bash`.
    #[arg(long)]
    edits_only: bool,
    /// Strip `WebSearch` and `WebFetch` tool calls.
    #[arg(long)]
    no_web_tools: bool,
    /// Strip `Todo` / plan checklist tool calls.
    #[arg(long)]
    no_todo_tools: bool,
    /// Strip `Question` / interactive user-choice tool calls.
    #[arg(long)]
    no_question_tools: bool,
}

impl PolicyFlags {
    const fn to_policy(self) -> HandoffPolicy {
        HandoffPolicy {
            keep_thinking: self.keep_thinking,
            keep_non_core_tools: self.keep_non_core_tools,
            keep_read_tools: !self.edits_only,
            keep_web_tools: !self.no_web_tools,
            keep_todo_tools: !self.no_todo_tools,
            keep_question_tools: !self.no_question_tools,
            repair_orphan_tool_uses: true,
            merge_adjacent_roles: true,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum ExportFormat {
    Markdown,
    Json,
}

#[derive(Serialize)]
struct ListJsonItem<'a> {
    harness: HarnessId,
    id: &'a str,
    title: Option<&'a str>,
    cwd: Option<&'a str>,
    git_branch: Option<&'a str>,
    model: Option<&'a str>,
    updated_at: String,
    location: String,
}

#[derive(Serialize)]
struct ConvertJsonOutput {
    source_harness: HarnessId,
    source_id: String,
    target_harness: HarnessId,
    new_session_id: String,
    location: String,
    cwd: Option<String>,
    resume_command: String,
}

/// Runs the `x-code` / `xc` CLI entrypoint and returns the process exit code.
pub fn main_entry() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(msg) => {
            let _ = writeln!(io::stderr(), "error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        None => {
            run_dashboard_loop(cli.all, cli.direct, cli.sessions)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Agents { json }) => {
            cmd_agents(json)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Run { agent, args }) => {
            cmd_run(agent, args, cli.all, cli.direct)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::List { from, limit, json }) => {
            cmd_list(cli.all, from, limit, json)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Convert {
            selector,
            to,
            from,
            json,
            policy,
        }) => {
            let _ = cmd_convert(&selector, to, from, cli.all, &policy.to_policy(), json)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Continue {
            selector,
            to,
            from,
            policy,
        }) => {
            cmd_continue(
                &selector,
                to,
                from,
                cli.all,
                &policy.to_policy(),
                cli.direct,
            )?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Export {
            selector,
            format,
            from,
            policy,
        }) => {
            cmd_export(&selector, format, from, cli.all, &policy.to_policy())?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Completion { shell }) => {
            let mut cmd = Cli::command();
            clap_complete::generate(shell, &mut cmd, "x-code", &mut io::stdout());
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Update { version }) => {
            cmd_update(version.as_deref())?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Uninstall { yes }) => {
            cmd_uninstall(yes)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::HookBridge {
            harness,
            trigger,
            session_id,
            cwd,
            transcript_path,
        }) => run_hook_bridge(&HookBridgeArgs {
            harness,
            trigger,
            session_id,
            cwd,
            transcript_path,
        }),
    }
}

fn current_canonical_cwd() -> Option<PathBuf> {
    std::env::current_dir()
        .ok()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
}

fn load_startup_state(repo_cwd: Option<&Path>) -> (Vec<LocalSession>, Vec<AgentInfo>) {
    const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

    let total = HarnessId::ALL.len();
    let done_count = AtomicUsize::new(0);
    let done_signal = (Mutex::new(false), Condvar::new());
    let use_color = std::env::var_os("NO_COLOR").is_none();

    std::thread::scope(|scope| {
        let spinner = scope.spawn(|| {
            let (lock, cvar) = &done_signal;
            let mut stdout = io::stdout();
            let mut frame_idx = 0usize;

            loop {
                let done = done_count.load(Ordering::Acquire);
                let frame = SPINNER_FRAMES[frame_idx % SPINNER_FRAMES.len()];
                frame_idx += 1;
                let line = if use_color {
                    format!(
                        "\r\x1b[2K\x1b[36m{frame}\x1b[0m Checking coding agents & versions \x1b[90m({done}/{total})\x1b[0m..."
                    )
                } else {
                    format!("\r\x1b[2K{frame} Checking coding agents & versions ({done}/{total})...")
                };
                let _ = stdout.write_all(line.as_bytes());
                let _ = stdout.flush();

                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if *guard {
                    break;
                }
                let (next_guard, _) = cvar
                    .wait_timeout(guard, Duration::from_millis(75))
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if *next_guard {
                    break;
                }
            }

            let _ = stdout.write_all(b"\r\x1b[2K");
            let _ = stdout.flush();
        });

        let all_sessions = discover_all();
        let agents = detect_all_agents_with_progress(&all_sessions, repo_cwd, |_| {
            done_count.fetch_add(1, Ordering::Release);
        });

        {
            let (lock, cvar) = &done_signal;
            let mut guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = true;
            cvar.notify_all();
        }

        let _ = spinner.join();
        (all_sessions, agents)
    })
}

fn run_dashboard_loop(show_all: bool, direct: bool, start_in_sessions: bool) -> Result<(), String> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return cmd_list(show_all, None, 30, false);
    }

    let repo_cwd = current_canonical_cwd();
    let (all_sessions, agents) = load_startup_state(repo_cwd.as_deref());
    let policy = HandoffPolicy::clean_handoff();

    let action = tui::run_dashboard(
        agents.clone(),
        all_sessions,
        DashboardConfig {
            repo_cwd: repo_cwd.clone(),
            initial_all: show_all,
            initial_screen: if start_in_sessions {
                InitialScreen::Sessions
            } else {
                InitialScreen::Agents
            },
            initial_agent: None,
            policy: policy.clone(),
            active_label: None,
            active_session_id: None,
            use_alt_screen: true,
        },
    )?;

    let Some(initial_spec) =
        build_launch_spec_from_action(action, &agents, repo_cwd.as_deref(), &policy)?
    else {
        return Ok(());
    };

    launch_with_mode(initial_spec, show_all, direct, &policy, Some(agents))
}

fn launch_with_mode(
    initial_spec: LaunchSpec,
    show_all: bool,
    direct: bool,
    policy: &HandoffPolicy,
    cached_agents: Option<Vec<AgentInfo>>,
) -> Result<(), String> {
    if direct {
        return exec::launch_spec_direct(&initial_spec);
    }

    let repo_cwd = current_canonical_cwd();
    let mut cached_agents = cached_agents;
    pty::run_supervisor(
        initial_spec,
        |active_spec, hook_req, child_in_alt_screen| {
            let effective_cwd = hook_req
                .cwd
                .as_deref()
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
                .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
                .or_else(|| repo_cwd.clone());
            let active_label = hook_req
                .session_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map_or_else(
                    || active_spec.label.clone(),
                    |sid| {
                        let short: String = sid.chars().take(8).collect();
                        format!("{} ({short})", active_spec.harness.short_badge())
                    },
                );

            let sessions = discover_all();
            let agents = if let Some(existing) = cached_agents.as_mut() {
                refresh_agent_counts(existing, &sessions, effective_cwd.as_deref());
                existing.clone()
            } else {
                let detected = detect_all_agents_fast(&sessions, effective_cwd.as_deref());
                cached_agents = Some(detected.clone());
                detected
            };
            let action = tui::run_dashboard(
                agents.clone(),
                sessions,
                DashboardConfig {
                    repo_cwd: effective_cwd.clone(),
                    initial_all: show_all,
                    initial_screen: InitialScreen::Sessions,
                    initial_agent: Some(active_spec.harness),
                    policy: policy.clone(),
                    active_label: Some(active_label),
                    active_session_id: hook_req.session_id.clone(),
                    use_alt_screen: !child_in_alt_screen,
                },
            )?;
            match action {
                DashboardAction::Cancel => Ok(SupervisorDecision::ReturnToActive),
                DashboardAction::QuitAll => Ok(SupervisorDecision::QuitAll),
                other => {
                    match build_launch_spec_from_action(
                        other,
                        &agents,
                        effective_cwd.as_deref(),
                        policy,
                    )? {
                        Some(next_spec) => Ok(SupervisorDecision::SwitchTo(next_spec)),
                        None => Ok(SupervisorDecision::ReturnToActive),
                    }
                }
            }
        },
    )
}

fn build_launch_spec_from_action(
    action: DashboardAction,
    agents: &[AgentInfo],
    repo_cwd: Option<&Path>,
    policy: &HandoffPolicy,
) -> Result<Option<LaunchSpec>, String> {
    match action {
        DashboardAction::Cancel | DashboardAction::QuitAll => Ok(None),
        DashboardAction::LaunchNew(harness) => {
            let bin = resolve_agent_bin(harness, agents)?;
            Ok(Some(LaunchSpec {
                harness,
                bin,
                args: Vec::new(),
                cwd: repo_cwd.map(Path::to_path_buf),
                label: format!("{} (new)", harness.short_badge()),
            }))
        }
        DashboardAction::OpenSession { session, target } => {
            let (written, converted) =
                session.open_in(target, policy).map_err(|e| e.to_string())?;
            if converted {
                let _ = writeln!(
                    io::stderr(),
                    "Converted [{}] {} -> [{}] {} ({})",
                    session.harness.short_badge(),
                    session.meta.id,
                    written.target.short_badge(),
                    written.id,
                    written.display_command()
                );
            } else {
                let _ = writeln!(
                    io::stderr(),
                    "Resuming native [{}] {} ({})",
                    written.target.short_badge(),
                    written.id,
                    written.display_command()
                );
            }
            Ok(Some(launch_spec_from_written(&written, agents)))
        }
    }
}

fn resolve_agent_bin(harness: HarnessId, agents: &[AgentInfo]) -> Result<String, String> {
    if let Some(info) = agents.iter().find(|a| a.harness == harness)
        && let Some(path) = &info.resolved_path
    {
        return Ok(path.display().to_string());
    }
    let candidates = candidate_binaries(harness);
    if let Some((_, path)) = find_in_path(candidates) {
        return Ok(path.display().to_string());
    }
    Err(format!(
        "{} binary not found on PATH (checked: {})",
        harness.display_name(),
        candidates.join(", ")
    ))
}

fn launch_spec_from_written(written: &WrittenSession, agents: &[AgentInfo]) -> LaunchSpec {
    let (default_bin, args) = written.resume_cmd.clone();
    let bin = agents
        .iter()
        .find(|a| a.harness == written.target)
        .and_then(|a| a.resolved_path.as_ref())
        .map_or(default_bin, |p| p.display().to_string());
    let cwd = written
        .cwd
        .as_deref()
        .filter(|c| !c.trim().is_empty())
        .map(PathBuf::from);
    let short_id: String = written.id.chars().take(8).collect();
    LaunchSpec {
        harness: written.target,
        bin,
        args,
        cwd,
        label: format!("{} ({short_id})", written.target.short_badge()),
    }
}

fn cmd_agents(as_json: bool) -> Result<(), String> {
    let repo_cwd = current_canonical_cwd();
    let sessions = discover_all();
    let agents = detect_all_agents(&sessions, repo_cwd.as_deref());

    if as_json {
        let text = serde_json::to_string_pretty(&agents).map_err(|e| e.to_string())?;
        let _ = writeln!(io::stdout(), "{text}");
        return Ok(());
    }

    let _ = writeln!(
        io::stdout(),
        "{:<14} {:<10} {:<10} {:<10} {:<10} {:<24} PATH",
        "AGENT",
        "STATUS",
        "REQUIRED",
        "HERE",
        "TOTAL",
        "VERSION"
    );
    let mut outdated_names = Vec::new();
    for a in &agents {
        let status = if !a.available {
            "missing"
        } else if a.version_ok == Some(false) {
            outdated_names.push(format!(
                "{} (need >={})",
                a.harness.display_name(),
                a.min_version
            ));
            "outdated"
        } else {
            "ready"
        };
        let required = format!(">={}", a.min_version);
        let version = a.version.as_deref().unwrap_or("-");
        let path = a
            .resolved_path
            .as_deref()
            .map_or_else(|| "-".to_string(), |p| p.display().to_string());
        let _ = writeln!(
            io::stdout(),
            "{:<14} {:<10} {:<10} {:<10} {:<10} {:<24} {}",
            a.harness.display_name(),
            status,
            required,
            a.session_count_cwd,
            a.session_count_all,
            version,
            path
        );
    }
    if !outdated_names.is_empty() {
        let _ = writeln!(
            io::stdout(),
            "\nWarning: outdated agent version(s): {}. Please update for full session compatibility.",
            outdated_names.join(", ")
        );
    }
    Ok(())
}

fn cmd_run(
    agent: HarnessId,
    args: Vec<String>,
    show_all: bool,
    direct: bool,
) -> Result<(), String> {
    let candidates = candidate_binaries(agent);
    let (_, path) = find_in_path(candidates).ok_or_else(|| {
        format!(
            "{} binary not found on PATH (checked: {})",
            agent.display_name(),
            candidates.join(", ")
        )
    })?;
    let cwd = current_canonical_cwd();
    let spec = LaunchSpec {
        harness: agent,
        bin: path.display().to_string(),
        args,
        cwd,
        label: format!("{} (new)", agent.short_badge()),
    };
    let policy = HandoffPolicy::clean_handoff();
    launch_with_mode(spec, show_all, direct, &policy, None)
}

fn cmd_continue(
    selector: &str,
    to: HarnessId,
    from: Option<HarnessId>,
    all: bool,
    policy: &HandoffPolicy,
    direct: bool,
) -> Result<(), String> {
    let source = find_session(selector, all, from)?;
    let (written, converted) = source.open_in(to, policy).map_err(|e| e.to_string())?;
    if converted {
        let _ = writeln!(
            io::stderr(),
            "Converted [{}] {} -> [{}] {} ({})",
            source.harness.short_badge(),
            source.meta.id,
            written.target.short_badge(),
            written.id,
            written.display_command()
        );
    }
    let spec = launch_spec_from_written(&written, &[]);
    launch_with_mode(spec, all, direct, policy, None)
}

fn load_candidates(all: bool, from: Option<HarnessId>) -> Vec<LocalSession> {
    let base = if all {
        discover_all()
    } else if let Ok(cwd) = std::env::current_dir() {
        discover_for_cwd(&cwd)
    } else {
        discover_all()
    };

    base.into_iter()
        .filter(|s| from.is_none_or(|f| s.harness == f))
        .collect()
}

fn find_session(
    selector: &str,
    all: bool,
    from: Option<HarnessId>,
) -> Result<LocalSession, String> {
    let scoped = load_candidates(all, from);
    if let Ok(found) = resolve_session(selector, &scoped) {
        return Ok(found.clone());
    }
    if !all && !selector.trim().eq_ignore_ascii_case("latest") {
        let global = load_candidates(true, from);
        if let Ok(found) = resolve_session(selector, &global) {
            return Ok(found.clone());
        }
    }
    resolve_session(selector, &scoped)
        .cloned()
        .map_err(|e| e.to_string())
}

fn cmd_list(all: bool, from: Option<HarnessId>, limit: usize, as_json: bool) -> Result<(), String> {
    let sessions: Vec<LocalSession> = load_candidates(all, from).into_iter().take(limit).collect();

    if as_json {
        let items: Vec<ListJsonItem<'_>> = sessions
            .iter()
            .map(|s| ListJsonItem {
                harness: s.harness,
                id: &s.meta.id,
                title: s.meta.title.as_deref(),
                cwd: s.meta.cwd.as_deref(),
                git_branch: s.meta.git_branch.as_deref(),
                model: s.meta.model.as_deref(),
                updated_at: s.updated_at.unwrap_or(s.meta.timestamp).to_rfc3339(),
                location: s.location_display(),
            })
            .collect();
        let text = serde_json::to_string_pretty(&items).map_err(|e| e.to_string())?;
        let _ = writeln!(io::stdout(), "{text}");
        return Ok(());
    }

    if sessions.is_empty() {
        if all {
            let _ = writeln!(io::stdout(), "No sessions found.");
        } else {
            let _ = writeln!(
                io::stdout(),
                "No sessions found for current directory (re-run with `--all` to search all projects)."
            );
        }
        return Ok(());
    }

    let _ = writeln!(
        io::stdout(),
        "{:<10} {:<14} {:<16} TITLE",
        "AGENT",
        "SESSION ID",
        "UPDATED"
    );
    for s in &sessions {
        let short_id: String = s.meta.id.chars().take(12).collect();
        let updated = s
            .updated_at
            .unwrap_or(s.meta.timestamp)
            .format("%Y-%m-%d %H:%M")
            .to_string();
        let title = s
            .meta
            .title
            .as_deref()
            .filter(|t| !t.is_empty())
            .unwrap_or("(untitled)");
        let _ = writeln!(
            io::stdout(),
            "{:<10} {:<14} {:<16} {}",
            s.harness.short_badge(),
            short_id,
            updated,
            title
        );
    }
    Ok(())
}

fn cmd_convert(
    selector: &str,
    to: HarnessId,
    from: Option<HarnessId>,
    all: bool,
    policy: &HandoffPolicy,
    as_json: bool,
) -> Result<WrittenSession, String> {
    let source = find_session(selector, all, from)?;
    let written = source.translate_to(to, policy).map_err(|e| e.to_string())?;

    if as_json {
        let payload = ConvertJsonOutput {
            source_harness: source.harness,
            source_id: source.meta.id,
            target_harness: written.target,
            new_session_id: written.id.clone(),
            location: written.location.clone(),
            cwd: written.cwd.clone(),
            resume_command: written.display_command(),
        };
        let text = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
        let _ = writeln!(io::stdout(), "{text}");
    } else {
        let _ = writeln!(
            io::stdout(),
            "Converted {} session `{}` -> {} session `{}`",
            source.harness.display_name(),
            source.meta.id,
            written.target.display_name(),
            written.id
        );
        let _ = writeln!(io::stdout(), "Location: {}", written.location);
        let _ = writeln!(io::stdout(), "Resume:   {}", written.display_command());
    }
    Ok(written)
}

fn cmd_export(
    selector: &str,
    format: ExportFormat,
    from: Option<HarnessId>,
    all: bool,
    policy: &HandoffPolicy,
) -> Result<(), String> {
    let source = find_session(selector, all, from)?;
    let transcript = source.load_for_handoff(policy).map_err(|e| e.to_string())?;

    match format {
        ExportFormat::Markdown => {
            let md = render_markdown(&transcript);
            let _ = write!(io::stdout(), "{md}");
        }
        ExportFormat::Json => {
            let payload = serde_json::json!({
                "meta": transcript.meta,
                "messages": transcript.body,
            });
            let text = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
            let _ = writeln!(io::stdout(), "{text}");
        }
    }
    Ok(())
}

fn cmd_update(version: Option<&str>) -> Result<(), String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("failed to locate current executable: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "cannot determine installation directory".to_string())?;

    #[cfg(unix)]
    let mut cmd = {
        let mut c = std::process::Command::new("sh");
        c.args([
            "-c",
            "curl -fsSL https://raw.githubusercontent.com/buitrongtrinh/X-Code/main/install.sh | sh",
        ]);
        c
    };

    #[cfg(not(unix))]
    let mut cmd = {
        let mut c = std::process::Command::new("powershell");
        c.args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            "irm https://raw.githubusercontent.com/buitrongtrinh/X-Code/main/install.ps1 | iex",
        ]);
        c
    };

    cmd.env("XC_INSTALL_DIR", dir);
    if let Some(ver) = version {
        cmd.env("XC_VERSION", ver);
    }

    let status = cmd
        .status()
        .map_err(|e| format!("failed to run installer: {e}"))?;
    if !status.success() {
        return Err(format!("installer exited with {status}"));
    }
    Ok(())
}

fn uninstall_targets_in(dir: &Path) -> Vec<PathBuf> {
    #[cfg(unix)]
    const NAMES: [&str; 2] = ["x-code", "xc"];
    #[cfg(not(unix))]
    const NAMES: [&str; 2] = ["x-code.exe", "xc.exe"];

    NAMES
        .iter()
        .map(|name| dir.join(name))
        .filter(|path| path.exists() || path.symlink_metadata().is_ok())
        .collect()
}

fn cmd_uninstall(yes: bool) -> Result<(), String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("failed to locate current executable: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "cannot determine installation directory".to_string())?;
    let targets = uninstall_targets_in(dir);

    if targets.is_empty() {
        let _ = writeln!(io::stdout(), "Nothing to uninstall.");
        return Ok(());
    }

    if !yes {
        let _ = writeln!(io::stdout(), "This will remove:");
        for path in &targets {
            let _ = writeln!(io::stdout(), "  {}", path.display());
        }
        let _ = write!(io::stdout(), "Proceed? [y/N] ");
        let _ = io::stdout().flush();

        let mut input = String::new();
        io::stdin()
            .read_line(&mut input)
            .map_err(|e| format!("failed to read confirmation: {e}"))?;
        let trimmed = input.trim();
        if !trimmed.eq_ignore_ascii_case("y") && !trimmed.eq_ignore_ascii_case("yes") {
            let _ = writeln!(io::stdout(), "Uninstall cancelled.");
            return Ok(());
        }
    }

    remove_uninstall_targets(&targets, &exe)?;
    let _ = writeln!(io::stdout(), "Your agent sessions were not touched.");
    Ok(())
}

#[cfg(unix)]
fn remove_uninstall_targets(targets: &[PathBuf], _exe: &Path) -> Result<(), String> {
    for path in targets {
        std::fs::remove_file(path)
            .map_err(|e| format!("failed to remove {}: {e}", path.display()))?;
        let _ = writeln!(io::stdout(), "Removed {}", path.display());
    }
    Ok(())
}

#[cfg(not(unix))]
fn remove_uninstall_targets(targets: &[PathBuf], exe: &Path) -> Result<(), String> {
    let canon_exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let mut self_target = None;

    for path in targets {
        let canon_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if canon_path == canon_exe {
            self_target = Some(path.clone());
        } else {
            std::fs::remove_file(path)
                .map_err(|e| format!("failed to remove {}: {e}", path.display()))?;
            let _ = writeln!(io::stdout(), "Removed {}", path.display());
        }
    }

    if let Some(self_path) = self_target {
        std::process::Command::new("cmd")
            .args([
                "/C",
                &format!(
                    "ping 127.0.0.1 -n 2 > nul & del /F /Q \"{}\"",
                    self_path.display()
                ),
            ])
            .spawn()
            .map_err(|e| format!("failed to schedule removal of {}: {e}", self_path.display()))?;
        let _ = writeln!(io::stdout(), "Scheduled removal of {}", self_path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_targets_in_finds_only_x_code_binaries() {
        let dir = std::env::temp_dir().join(format!(
            "x-code-uninstall-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("mkdir failed: {e}"));

        #[cfg(unix)]
        let (bin1, bin2) = ("x-code", "xc");
        #[cfg(not(unix))]
        let (bin1, bin2) = ("x-code.exe", "xc.exe");

        let p1 = dir.join(bin1);
        let p2 = dir.join(bin2);
        let other = dir.join("other-tool");
        std::fs::write(&p1, b"").unwrap_or_else(|e| panic!("write failed: {e}"));
        std::fs::write(&p2, b"").unwrap_or_else(|e| panic!("write failed: {e}"));
        std::fs::write(&other, b"").unwrap_or_else(|e| panic!("write failed: {e}"));

        let found = uninstall_targets_in(&dir);
        assert_eq!(found, vec![p1, p2]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_and_upgrade_parse_with_optional_version() {
        let cli = Cli::try_parse_from(["x-code", "update"]).unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(
            cli.command,
            Some(Commands::Update { version: None })
        ));

        let cli = Cli::try_parse_from(["x-code", "upgrade"]).unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(
            cli.command,
            Some(Commands::Update { version: None })
        ));

        let cli = Cli::try_parse_from(["x-code", "update", "--version", "v0.1.2"])
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(
            cli.command,
            Some(Commands::Update { version: Some(ref v) }) if v == "v0.1.2"
        ));
    }
}
