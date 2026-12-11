//! PTY wrapper and live hot-switch supervisor for coding agents.
//!
//! Launches a coding agent inside a pseudo-terminal (`portable-pty`) with
//! `SUPERCODE_SOCK` and transient runtime hook/plugin/mod injection. When the
//! user runs `/x-resume` inside the agent, the hook bridge contacts the Hub
//! over `SUPERCODE_SOCK`, pauses PTY output cleanly, opens the Unified
//! Dashboard, and either returns to the active session or switches agents.

use std::io::{self, Read as _, Write as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crossterm::cursor::{MoveTo, Show};
use crossterm::execute;
use crossterm::style::ResetColor;
use crossterm::terminal::{
    Clear as TermClear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode,
};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use supercode_core::HarnessId;

use crate::hook::SessionRuntime;
use crate::ipc::{HookAction, HookRequest, HubSocket};

/// Concrete agent process specification managed by the PTY supervisor.
#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub harness: HarnessId,
    pub bin: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub label: String,
}

/// Decision returned by the dashboard callback when triggered via `/x-resume`.
#[derive(Debug, Clone)]
pub enum SupervisorDecision {
    ReturnToActive,
    SwitchTo(LaunchSpec),
    QuitAll,
}

struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    fn enter() -> Result<Self, String> {
        enable_raw_mode().map_err(|e| format!("failed to enable raw terminal mode: {e}"))?;
        Ok(Self { active: true })
    }

    fn pause(&mut self) {
        if self.active {
            let _ = disable_raw_mode();
            self.active = false;
        }
    }

    fn resume(&mut self) -> Result<(), String> {
        if !self.active {
            enable_raw_mode().map_err(|e| format!("failed to re-enable raw terminal mode: {e}"))?;
            self.active = true;
        }
        Ok(())
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        self.pause();
    }
}

/// Tracks DEC private alternate-screen sequences (`1049`, `1047`, `47`) across
/// PTY output chunks without heap allocations.
struct AltScreenTracker {
    state: AltSeqState,
    in_alt_screen: bool,
    current_param: u16,
    has_digit: bool,
    has_alt_param: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AltSeqState {
    Idle,
    Esc,
    Csi,
    PrivateParams,
}

impl AltScreenTracker {
    const fn new() -> Self {
        Self {
            state: AltSeqState::Idle,
            in_alt_screen: false,
            current_param: 0,
            has_digit: false,
            has_alt_param: false,
        }
    }

    const fn reset_seq(&mut self, next_state: AltSeqState) {
        self.state = next_state;
        self.current_param = 0;
        self.has_digit = false;
        self.has_alt_param = false;
    }

    const fn is_alt_param(param: u16) -> bool {
        matches!(param, 1049 | 1047 | 47)
    }

    fn feed(&mut self, bytes: &[u8]) -> bool {
        for &b in bytes {
            if b == 0x1b {
                self.reset_seq(AltSeqState::Esc);
                continue;
            }
            match self.state {
                AltSeqState::Idle => {}
                AltSeqState::Esc => {
                    if b == b'[' {
                        self.reset_seq(AltSeqState::Csi);
                    } else {
                        self.reset_seq(AltSeqState::Idle);
                    }
                }
                AltSeqState::Csi => {
                    if b == b'?' {
                        self.reset_seq(AltSeqState::PrivateParams);
                    } else {
                        self.reset_seq(AltSeqState::Idle);
                    }
                }
                AltSeqState::PrivateParams => match b {
                    b'0'..=b'9' => {
                        self.current_param = self
                            .current_param
                            .saturating_mul(10)
                            .saturating_add(u16::from(b - b'0'));
                        self.has_digit = true;
                    }
                    b';' => {
                        if self.has_digit && Self::is_alt_param(self.current_param) {
                            self.has_alt_param = true;
                        }
                        self.current_param = 0;
                        self.has_digit = false;
                    }
                    b'h' | b'l' => {
                        if self.has_digit && Self::is_alt_param(self.current_param) {
                            self.has_alt_param = true;
                        }
                        if self.has_alt_param {
                            self.in_alt_screen = b == b'h';
                        }
                        self.reset_seq(AltSeqState::Idle);
                    }
                    _ => {
                        self.reset_seq(AltSeqState::Idle);
                    }
                },
            }
        }
        self.in_alt_screen
    }
}

/// Runs `initial` inside a managed PTY and invokes `on_switch` whenever
/// `/x-resume` is triggered over `SUPERCODE_SOCK`.
pub fn run_supervisor<F>(initial: LaunchSpec, mut on_switch: F) -> Result<(), String>
where
    F: FnMut(&LaunchSpec, &HookRequest, bool) -> Result<SupervisorDecision, String>,
{
    let mut current_spec = initial;

    loop {
        match run_single_session(&current_spec, &mut on_switch)? {
            SessionOutcome::Exited => return Ok(()),
            SessionOutcome::SwitchTo(next) => current_spec = next,
        }
    }
}

enum SessionOutcome {
    Exited,
    SwitchTo(LaunchSpec),
}

fn shutdown_session(
    child: &mut Box<dyn Child + Send + Sync>,
    pty_writer: Box<dyn io::Write + Send>,
    master: Box<dyn MasterPty + Send>,
    pump_handle: JoinHandle<()>,
) {
    let _ = child.kill();
    let _ = child.wait();
    drop(pty_writer);
    drop(master);
    let _ = pump_handle.join();
}

fn trigger_sigwinch_repaint(master: &(dyn MasterPty + Send), last_size: &mut (u16, u16)) {
    let (c, r) = crossterm::terminal::size().unwrap_or(*last_size);
    *last_size = (c, r);
    // Toggle columns briefly with a short pause so the child processes two distinct
    // SIGWINCH resize events rather than coalescing them into a no-op.
    let temp_cols = if c > 1 { c - 1 } else { c + 1 };
    let _ = master.resize(PtySize {
        rows: r,
        cols: temp_cols,
        pixel_width: 0,
        pixel_height: 0,
    });
    std::thread::sleep(Duration::from_millis(40));
    let _ = master.resize(PtySize {
        rows: r,
        cols: c,
        pixel_width: 0,
        pixel_height: 0,
    });
}

fn reset_terminal_modes(leave_alt_screen: bool) {
    // Disable child TUI input/mouse/keyboard extensions before returning control to the shell.
    const TEARDOWN_SEQ: &[u8] =
        b"\x1b[?25h\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1004l\x1b[>4m\x1b[<u\x1b[?2031l\x1b[?2004l";
    let mut stdout = io::stdout();
    let _ = stdout.write_all(TEARDOWN_SEQ);
    if leave_alt_screen {
        let _ = execute!(stdout, ResetColor, LeaveAlternateScreen, Show);
    }
    let _ = stdout.flush();
}

fn leave_alt_screen_if_active(child_in_alt_screen: &AtomicBool) {
    if child_in_alt_screen.swap(false, Ordering::AcqRel) {
        let _ = execute!(io::stdout(), TermClear(ClearType::All));
        reset_terminal_modes(true);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterceptMode {
    Off,
    Exact,
    PrefixOrExact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionState {
    Idle,
    AwaitingOutput,
    Completed,
}

struct PtyCommandInterceptor {
    mode: InterceptMode,
    line_buf: String,
    overflow: bool,
    menu_offset: usize,
    completion: CompletionState,
    saw_user_input: bool,
}

impl PtyCommandInterceptor {
    const MAX_LEN: usize = 64;

    const fn new(mode: InterceptMode) -> Self {
        Self {
            mode,
            line_buf: String::new(),
            overflow: false,
            menu_offset: 0,
            completion: CompletionState::Idle,
            saw_user_input: false,
        }
    }

    fn reset(&mut self) {
        self.line_buf.clear();
        self.overflow = false;
        self.menu_offset = 0;
        self.completion = CompletionState::Idle;
    }

    fn mark_completed_x_resume(&mut self) {
        self.completion = CompletionState::Completed;
    }

    fn take_slash_enter_passed(&mut self) -> bool {
        if self.completion == CompletionState::AwaitingOutput {
            self.completion = CompletionState::Idle;
            true
        } else {
            false
        }
    }

    fn take_saw_user_input(&mut self) -> bool {
        std::mem::take(&mut self.saw_user_input)
    }

    fn matches(&self) -> bool {
        if self.overflow {
            return false;
        }
        let trimmed = self.line_buf.trim();
        match self.mode {
            InterceptMode::Off => false,
            InterceptMode::Exact => trimmed.eq_ignore_ascii_case("/x-resume"),
            InterceptMode::PrefixOrExact => {
                if trimmed.eq_ignore_ascii_case("/x-resume") {
                    return true;
                }
                self.menu_offset == 0
                    && trimmed.len() >= 2
                    && "/x-resume"
                        .get(..trimmed.len())
                        .is_some_and(|prefix| trimmed.eq_ignore_ascii_case(prefix))
            }
        }
    }

    fn push_ascii(&mut self, byte: u8) {
        self.saw_user_input = true;
        self.completion = CompletionState::Idle;
        self.menu_offset = 0;
        if !self.overflow {
            if self.line_buf.len() >= Self::MAX_LEN {
                self.overflow = true;
            } else {
                self.line_buf.push(byte as char);
            }
        }
    }

    fn pop_char(&mut self) {
        self.saw_user_input = true;
        self.completion = CompletionState::Idle;
        self.menu_offset = 0;
        if !self.overflow {
            self.line_buf.pop();
        }
    }

    fn handle_tab(&mut self) {
        self.saw_user_input = true;
        self.completion = CompletionState::Idle;
        if self.mode == InterceptMode::PrefixOrExact && self.matches() {
            self.line_buf = "/x-resume ".to_string();
            self.overflow = false;
            self.menu_offset = 0;
        } else {
            self.reset();
        }
    }

    fn try_submit(&mut self, initial_len: usize) -> Option<usize> {
        self.saw_user_input = true;
        if self.completion == CompletionState::Completed {
            self.reset();
            return Some(10);
        }
        if self.matches() {
            self.reset();
            return Some(initial_len);
        }
        let is_slash = !self.overflow && self.line_buf.trim().starts_with('/');
        self.reset();
        if self.mode == InterceptMode::PrefixOrExact && is_slash {
            self.completion = CompletionState::AwaitingOutput;
        }
        None
    }

    fn handle_csi_u(&mut self, params: &[u8], initial_len: usize) -> Option<usize> {
        let Ok(text) = std::str::from_utf8(params) else {
            self.reset();
            return None;
        };
        let mut parts = text.split(';');
        let code_str = parts.next().unwrap_or_default();
        let Ok(codepoint) = code_str
            .split(':')
            .next()
            .unwrap_or_default()
            .parse::<u32>()
        else {
            self.reset();
            return None;
        };

        let (modifier, event_type) = match parts.next() {
            Some(mod_part) if !mod_part.is_empty() => {
                let mut mp = mod_part.split(':');
                let m = mp.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(1);
                let ev = mp.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(1);
                (m, ev)
            }
            _ => (1, 1),
        };

        // Ignore Kitty key-release events so releasing a key never clears the typed command.
        if event_type == 3 {
            return None;
        }

        if modifier <= 1 {
            match codepoint {
                13 => return self.try_submit(initial_len),
                127 | 8 => self.pop_char(),
                9 => self.handle_tab(),
                0x20..=0x7e => {
                    if let Ok(b) = u8::try_from(codepoint) {
                        self.push_ascii(b);
                    }
                }
                _ => self.reset(),
            }
        } else if modifier == 2 && (0x20..=0x7e).contains(&codepoint) {
            if let Ok(b) = u8::try_from(codepoint) {
                self.push_ascii(b);
            }
        } else {
            self.reset();
        }
        None
    }

    fn handle_modify_other_keys(&mut self, params: &[u8], initial_len: usize) -> Option<usize> {
        let Ok(text) = std::str::from_utf8(params) else {
            self.reset();
            return None;
        };
        let mut parts = text.split(';');
        let _prefix = parts.next();
        let modifier = parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let codepoint = parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);

        if modifier == 1 && codepoint == 13 {
            return self.try_submit(initial_len);
        }
        if modifier == 1 && matches!(codepoint, 127 | 8) {
            self.pop_char();
        } else {
            self.reset();
        }
        None
    }

    fn consume_osc(&mut self, bytes: &[u8], start: usize) -> usize {
        let mut j = start + 2;
        while j < bytes.len() {
            if bytes[j] == 0x07 {
                return j + 1;
            }
            if bytes[j] == 0x1b && bytes.get(j + 1) == Some(&b'\\') {
                return j + 2;
            }
            j += 1;
        }
        let _ = self;
        bytes.len()
    }

    fn consume_csi(
        &mut self,
        bytes: &[u8],
        start: usize,
        initial_len: usize,
    ) -> (usize, Option<usize>) {
        // X10 mouse report: ESC [ M <cb> <cx> <cy>
        if bytes.get(start + 2) == Some(&b'M') {
            return ((start + 6).min(bytes.len()), None);
        }

        let mut j = start + 2;
        while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
            j += 1;
        }
        if j >= bytes.len() {
            self.reset();
            return (bytes.len(), None);
        }

        let params = &bytes[start + 2..j];
        let final_byte = bytes[j];
        let next_i = j + 1;

        let is_harmless_event = (params.starts_with(b"<") && matches!(final_byte, b'M' | b'm'))
            || (params.is_empty() && matches!(final_byte, b'I' | b'O'))
            || matches!(final_byte, b'n' | b'c' | b'R')
            || (params.starts_with(b"?") && final_byte == b'u');
        if is_harmless_event {
            return (next_i, None);
        }

        if final_byte == b'u'
            && !params.starts_with(b"?")
            && !params.starts_with(b">")
            && !params.starts_with(b"<")
        {
            return (next_i, self.handle_csi_u(params, initial_len));
        }

        if final_byte == b'~' && params.starts_with(b"27;") {
            return (next_i, self.handle_modify_other_keys(params, initial_len));
        }

        // Preserve buffer when navigating OpenCode's slash autocomplete popup with Up/Down.
        if self.mode == InterceptMode::PrefixOrExact
            && !self.overflow
            && self.line_buf.trim().starts_with('/')
            && matches!(final_byte, b'A' | b'B')
        {
            if !params.ends_with(b":3") {
                self.saw_user_input = true;
                self.completion = CompletionState::Idle;
                if final_byte == b'B' {
                    self.menu_offset = self.menu_offset.saturating_add(1);
                } else {
                    self.menu_offset = self.menu_offset.saturating_sub(1);
                }
            }
            return (next_i, None);
        }

        self.saw_user_input = true;
        self.reset();
        (next_i, None)
    }

    /// Feeds raw stdin bytes and returns `Some(chars_to_erase)` when the user submits
    /// `/x-resume` with Enter (where `chars_to_erase` is the count of previously
    /// forwarded characters that need to be erased from the child's input line).
    fn feed(&mut self, bytes: &[u8]) -> Option<usize> {
        if self.mode == InterceptMode::Off {
            return None;
        }
        let initial_len = self.line_buf.len();
        let mut i = 0usize;

        while i < bytes.len() {
            let b = bytes[i];
            if b == 0x1b {
                match bytes.get(i + 1) {
                    Some(b'[') => {
                        let (next_i, submitted) = self.consume_csi(bytes, i, initial_len);
                        if submitted.is_some() {
                            return submitted;
                        }
                        i = next_i;
                    }
                    Some(b']') => {
                        i = self.consume_osc(bytes, i);
                    }
                    _ => {
                        self.saw_user_input = true;
                        self.reset();
                        i = bytes.len();
                    }
                }
                continue;
            }

            match b {
                b'\r' | b'\n' => {
                    if let Some(erase) = self.try_submit(initial_len) {
                        return Some(erase);
                    }
                }
                0x7f | 0x08 => self.pop_char(),
                b'\t' => self.handle_tab(),
                0x20..=0x7e => self.push_ascii(b),
                _ => {
                    self.saw_user_input = true;
                    self.reset();
                }
            }
            i += 1;
        }
        None
    }
}

fn erase_typed_command(pty_writer: &mut dyn io::Write, chars_to_erase: usize) {
    if chars_to_erase == 0 {
        return;
    }
    // Dismiss any active slash-command autocomplete popup (e.g. OpenCode) before erasing.
    let _ = pty_writer.write_all(b"\x1b");
    let _ = pty_writer.flush();
    std::thread::sleep(Duration::from_millis(15));

    let backspaces = vec![0x7f; chars_to_erase];
    let _ = pty_writer.write_all(&backspaces);
    let _ = pty_writer.flush();
    std::thread::sleep(Duration::from_millis(20));
}

#[cfg(unix)]
fn is_ctrl_z_input(bytes: &[u8]) -> bool {
    matches!(bytes, b"\x1a" | b"\x1b[122;5u" | b"\x1b[27;5;122~")
}

#[cfg(unix)]
fn suspend_session(
    child_pid: Option<u32>,
    output_paused: &Mutex<bool>,
    child_in_alt_screen: &AtomicBool,
    raw_guard: &mut RawModeGuard,
    master: &(dyn MasterPty + Send),
    last_size: &mut (u16, u16),
) -> Result<(), String> {
    use rustix::process::{Pid, Signal, kill_current_process_group, kill_process_group};

    {
        let mut guard = output_paused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = true;
    }

    let pgid = child_pid
        .and_then(|p| i32::try_from(p).ok())
        .and_then(Pid::from_raw);
    if let Some(pgid) = pgid {
        let _ = kill_process_group(pgid, Signal::STOP);
    }

    let was_in_alt_screen = child_in_alt_screen.load(Ordering::Acquire);
    reset_terminal_modes(was_in_alt_screen);
    raw_guard.pause();

    let _ = kill_current_process_group(Signal::TSTP);

    // Resumed by user (`fg`): restore terminal modes and wake the child process group.
    raw_guard.resume()?;
    if was_in_alt_screen {
        let _ = execute!(
            io::stdout(),
            EnterAlternateScreen,
            ResetColor,
            TermClear(ClearType::All),
            MoveTo(0, 0)
        );
    }
    {
        let mut guard = output_paused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = false;
    }
    if let Some(pgid) = pgid {
        let _ = kill_process_group(pgid, Signal::CONT);
    }
    trigger_sigwinch_repaint(master, last_size);
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn run_single_session<F>(spec: &LaunchSpec, on_switch: &mut F) -> Result<SessionOutcome, String>
where
    F: FnMut(&LaunchSpec, &HookRequest, bool) -> Result<SupervisorDecision, String>,
{
    let runtime = SessionRuntime::prepare(spec.harness)?;

    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("failed to open PTY: {e}"))?;

    let mut cmd_builder = CommandBuilder::new(&spec.bin);
    cmd_builder.args(&runtime.injected().extra_args);
    cmd_builder.args(&spec.args);
    for (key, val) in &runtime.injected().extra_env {
        cmd_builder.env(key, val);
    }
    if let Some(dir) = spec.cwd.as_deref().filter(|d| d.is_dir()) {
        cmd_builder.cwd(dir);
    }

    let mut child = pair.slave.spawn_command(cmd_builder).map_err(|e| {
        format!(
            "failed to spawn {} (`{}`) in PTY: {e}",
            spec.harness.display_name(),
            spec.bin
        )
    })?;
    // Close the parent's copy of the slave FD immediately so EOF reaches the reader when child exits.
    drop(pair.slave);

    let pty_reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| format!("failed to clone PTY reader: {e}"))?;
    let mut pty_writer = pair
        .master
        .take_writer()
        .map_err(|e| format!("failed to acquire PTY writer: {e}"))?;

    let output_paused = Arc::new(Mutex::new(false));
    let child_exited = Arc::new(AtomicBool::new(false));
    let child_in_alt_screen = Arc::new(AtomicBool::new(false));
    let watch_slash_completion = Arc::new(AtomicBool::new(false));
    let completed_x_resume = Arc::new(AtomicBool::new(false));
    let pump_handle = spawn_output_pump(
        pty_reader,
        Arc::clone(&output_paused),
        Arc::clone(&child_exited),
        Arc::clone(&child_in_alt_screen),
        Arc::clone(&watch_slash_completion),
        Arc::clone(&completed_x_resume),
    );

    let mut raw_guard = RawModeGuard::enter()?;
    let mut last_size = (cols, rows);
    let mut stdin = io::stdin();
    let mut buf = [0u8; 256];
    let mut cmd_interceptor = PtyCommandInterceptor::new(match spec.harness {
        HarnessId::Codex => InterceptMode::Exact,
        HarnessId::OpenCode | HarnessId::Antigravity => InterceptMode::PrefixOrExact,
        HarnessId::ClaudeCode | HarnessId::CommandCode => InterceptMode::Off,
    });

    loop {
        if child_exited.load(Ordering::Acquire) {
            break;
        }

        if let Ok(cur_size) = crossterm::terminal::size()
            && cur_size != last_size
        {
            last_size = cur_size;
            let _ = pair.master.resize(PtySize {
                rows: cur_size.1,
                cols: cur_size.0,
                pixel_width: 0,
                pixel_height: 0,
            });
        }

        let events = poll_inputs(runtime.hub(), 50)?;
        let mut pending_switch = None;

        if events.stdin_ready {
            let read_count = match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => 0,
                Err(err) => {
                    raw_guard.pause();
                    shutdown_session(&mut child, pty_writer, pair.master, pump_handle);
                    return Err(format!("stdin read error: {err}"));
                }
            };
            if read_count > 0 {
                #[cfg(unix)]
                if is_ctrl_z_input(&buf[..read_count]) {
                    watch_slash_completion.store(false, Ordering::Release);
                    completed_x_resume.store(false, Ordering::Release);
                    cmd_interceptor.reset();
                    suspend_session(
                        child.process_id(),
                        &output_paused,
                        &child_in_alt_screen,
                        &mut raw_guard,
                        &*pair.master,
                        &mut last_size,
                    )?;
                    continue;
                }
                if completed_x_resume.swap(false, Ordering::AcqRel) {
                    cmd_interceptor.mark_completed_x_resume();
                }
                if let Some(chars_to_erase) = cmd_interceptor.feed(&buf[..read_count]) {
                    watch_slash_completion.store(false, Ordering::Release);
                    completed_x_resume.store(false, Ordering::Release);
                    erase_typed_command(&mut *pty_writer, chars_to_erase);
                    pending_switch = Some((
                        HookRequest {
                            command: "/x-resume".to_string(),
                            session_id: None,
                            cwd: spec.cwd.as_ref().map(|p| p.display().to_string()),
                            transcript_path: None,
                        },
                        None,
                    ));
                } else {
                    if cmd_interceptor.take_slash_enter_passed() {
                        watch_slash_completion.store(true, Ordering::Release);
                    } else if cmd_interceptor.take_saw_user_input() {
                        watch_slash_completion.store(false, Ordering::Release);
                    }
                    if pty_writer.write_all(&buf[..read_count]).is_err() {
                        break;
                    }
                    let _ = pty_writer.flush();
                }
            }
        }

        if pending_switch.is_none()
            && events.sock_ready
            && let Some((hook_req, pending)) = runtime.hub().accept_request()
        {
            pending_switch = Some((hook_req, Some(pending)));
        }

        if let Some((hook_req, pending)) = pending_switch {
            {
                let mut guard = output_paused
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *guard = true;
            }
            raw_guard.pause();

            let in_alt_screen = child_in_alt_screen.load(Ordering::Acquire);
            match on_switch(spec, &hook_req, in_alt_screen) {
                Ok(SupervisorDecision::ReturnToActive) => {
                    raw_guard.resume()?;
                    {
                        let mut guard = output_paused
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *guard = false;
                    }
                    if let Some(p) = pending {
                        p.reply(HookAction::Return);
                    }
                    trigger_sigwinch_repaint(&*pair.master, &mut last_size);
                }
                Ok(SupervisorDecision::SwitchTo(next_spec)) => {
                    if let Some(p) = pending {
                        p.reply(HookAction::Switch);
                    }
                    shutdown_session(&mut child, pty_writer, pair.master, pump_handle);
                    leave_alt_screen_if_active(&child_in_alt_screen);
                    return Ok(SessionOutcome::SwitchTo(next_spec));
                }
                Ok(SupervisorDecision::QuitAll) => {
                    if let Some(p) = pending {
                        p.reply(HookAction::Quit);
                    }
                    shutdown_session(&mut child, pty_writer, pair.master, pump_handle);
                    leave_alt_screen_if_active(&child_in_alt_screen);
                    return Ok(SessionOutcome::Exited);
                }
                Err(err) => {
                    if let Some(p) = pending {
                        p.reply(HookAction::Quit);
                    }
                    shutdown_session(&mut child, pty_writer, pair.master, pump_handle);
                    leave_alt_screen_if_active(&child_in_alt_screen);
                    return Err(err);
                }
            }
        }
    }

    raw_guard.pause();
    let _ = child.wait();
    drop(pty_writer);
    drop(pair.master);
    let _ = pump_handle.join();
    Ok(SessionOutcome::Exited)
}

fn contains_completed_x_resume(bytes: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"-resume ";
    bytes
        .windows(NEEDLE.len())
        .enumerate()
        .any(|(idx, win)| win == NEEDLE && !bytes[idx + NEEDLE.len()..].starts_with(b"Open"))
}

fn spawn_output_pump(
    mut reader: Box<dyn io::Read + Send>,
    output_paused: Arc<Mutex<bool>>,
    child_exited: Arc<AtomicBool>,
    child_in_alt_screen: Arc<AtomicBool>,
    watch_slash_completion: Arc<AtomicBool>,
    completed_x_resume: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut stdout = io::stdout();
        let mut alt_tracker = AltScreenTracker::new();
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let paused_guard = output_paused
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !*paused_guard {
                        child_in_alt_screen.store(alt_tracker.feed(&buf[..n]), Ordering::Release);
                        if watch_slash_completion.load(Ordering::Acquire)
                            && contains_completed_x_resume(&buf[..n])
                        {
                            completed_x_resume.store(true, Ordering::Release);
                            watch_slash_completion.store(false, Ordering::Release);
                        }
                        if stdout.write_all(&buf[..n]).is_err() {
                            break;
                        }
                        let _ = stdout.flush();
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        child_exited.store(true, Ordering::Release);
    })
}

struct PollEvents {
    stdin_ready: bool,
    sock_ready: bool,
}

#[cfg(unix)]
fn poll_inputs(hub: &HubSocket, timeout_ms: i64) -> Result<PollEvents, String> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let stdin = io::stdin();
    let hub_fd = hub.as_fd();
    let mut fds = [
        PollFd::new(&stdin, PollFlags::IN),
        PollFd::new(&hub_fd, PollFlags::IN),
    ];
    let ts = Timespec {
        tv_sec: timeout_ms / 1000,
        tv_nsec: (timeout_ms % 1000) * 1_000_000,
    };
    match poll(&mut fds, Some(&ts)) {
        Ok(0) => Ok(PollEvents {
            stdin_ready: false,
            sock_ready: false,
        }),
        Ok(_) => Ok(PollEvents {
            stdin_ready: fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP),
            sock_ready: fds[1].revents().intersects(PollFlags::IN),
        }),
        Err(err) if err == rustix::io::Errno::INTR => Ok(PollEvents {
            stdin_ready: false,
            sock_ready: false,
        }),
        Err(err) => Err(format!("poll error: {err}")),
    }
}

#[cfg(not(unix))]
fn poll_inputs(_hub: &HubSocket, timeout_ms: i64) -> Result<PollEvents, String> {
    use std::time::Duration;
    let stdin_ready =
        crossterm::event::poll(Duration::from_millis(timeout_ms.max(0).cast_unsigned()))
            .map_err(|e| format!("stdin poll error: {e}"))?;
    Ok(PollEvents {
        stdin_ready,
        sock_ready: false,
    })
}

#[cfg(test)]
mod tests {
    use super::AltScreenTracker;

    #[test]
    fn tracker_detects_standard_alt_screen_sequences() {
        let mut tracker = AltScreenTracker::new();
        assert!(!tracker.feed(b"hello world"));
        assert!(tracker.feed(b"\x1b[?1049h"));
        assert!(!tracker.feed(b"\x1b[?1049l"));
        assert!(tracker.feed(b"\x1b[?1047h"));
        assert!(!tracker.feed(b"\x1b[?1047l"));
        assert!(tracker.feed(b"\x1b[?47h"));
        assert!(!tracker.feed(b"\x1b[?47l"));
    }

    #[test]
    fn tracker_handles_chunk_boundaries_byte_by_byte() {
        let mut tracker = AltScreenTracker::new();
        for &byte in b"prefix\x1b[?1049" {
            assert!(!tracker.feed(&[byte]));
        }
        assert!(tracker.feed(b"h"));
        for &byte in b"\x1b[?1049" {
            assert!(tracker.feed(&[byte]));
        }
        assert!(!tracker.feed(b"l"));
    }

    #[test]
    fn tracker_handles_combined_and_unrelated_private_modes() {
        let mut tracker = AltScreenTracker::new();
        assert!(!tracker.feed(b"\x1b[?25l\x1b[?2004h"));
        assert!(tracker.feed(b"\x1b[?2004;1049h"));
        // Unrelated DEC private mode reset must not clear alt-screen state.
        assert!(tracker.feed(b"\x1b[?25h"));
        assert!(!tracker.feed(b"\x1b[?1049;2004l"));
    }

    #[test]
    fn interceptor_triggers_for_typed_x_resume_only_when_enabled() {
        let mut disabled = super::PtyCommandInterceptor::new(super::InterceptMode::Off);
        assert_eq!(disabled.feed(b"/x-resume\r"), None);

        let mut exact = super::PtyCommandInterceptor::new(super::InterceptMode::Exact);
        assert_eq!(exact.feed(b"/resume\r"), None);
        assert_eq!(exact.feed(b"/x\r"), None);

        for &b in b"/x-resumx" {
            assert_eq!(exact.feed(&[b]), None);
        }
        assert_eq!(exact.feed(b"\x7f"), None);
        assert_eq!(exact.feed(b"e"), None);
        assert_eq!(exact.feed(b"\r"), Some(9));

        // Mouse motion and Kitty key-release events must not wipe the typed buffer.
        for &b in b"/x-resume" {
            assert_eq!(exact.feed(&[b]), None);
        }
        assert_eq!(exact.feed(b"\x1b[<35;40;12M"), None);
        assert_eq!(exact.feed(b"\x1b[101;1:3u"), None);
        assert_eq!(exact.feed(b"\x1b[13;1:1u"), Some(9));

        // Single-chunk paste/submit requires zero erasures since Enter wasn't forwarded.
        assert_eq!(exact.feed(b"/x-resume\r"), Some(0));

        // OpenCode prefix mode: `/x` + Enter and `/x` + Tab + Enter both trigger cleanly;
        // Down Arrow selects `/q` (does not intercept and arms slash-completion watcher),
        // Down + Up returns to `/x-resume` and intercepts cleanly, and full `/x-resume` + Down
        // still intercepts.
        let mut prefix = super::PtyCommandInterceptor::new(super::InterceptMode::PrefixOrExact);
        assert_eq!(prefix.feed(b"/"), None);
        assert_eq!(prefix.feed(b"x"), None);
        assert_eq!(prefix.feed(b"\r"), Some(2));

        assert_eq!(prefix.feed(b"/"), None);
        assert_eq!(prefix.feed(b"x"), None);
        assert_eq!(prefix.feed(b"\t"), None);
        assert_eq!(prefix.feed(b"\r"), Some(10));

        assert_eq!(prefix.feed(b"/"), None);
        assert_eq!(prefix.feed(b"x"), None);
        assert_eq!(prefix.feed(b"\x1b[B"), None);
        assert_eq!(prefix.feed(b"\r"), None);
        assert!(prefix.take_slash_enter_passed());

        assert_eq!(prefix.feed(b"/"), None);
        assert_eq!(prefix.feed(b"x"), None);
        assert_eq!(prefix.feed(b"\x1b[B"), None);
        assert_eq!(prefix.feed(b"\x1b[A"), None);
        assert_eq!(prefix.feed(b"\r"), Some(2));

        for &b in b"/x-resume" {
            assert_eq!(prefix.feed(&[b]), None);
        }
        assert_eq!(prefix.feed(b"\x1b[B"), None);
        assert_eq!(prefix.feed(b"\r"), Some(9));

        // When OpenCode completes `/x-resume ` from the `/` menu, the confirming Enter
        // erases all 10 characters (`/x-resume ` with trailing space).
        prefix.mark_completed_x_resume();
        assert_eq!(prefix.feed(b"\r"), Some(10));

        assert!(super::contains_completed_x_resume(b"/x-resume "));
        assert!(!super::contains_completed_x_resume(
            "┃ /x-resume Open the SuperCode cross-agent session switcher".as_bytes()
        ));
    }
}
