//! Unified Interactive Dashboard TUI:
//! - Agents screen: a table of the 5 supported agents with version, compat status
//!   (verified / untested / outdated) and session counts; `↑`/`↓` + `Enter` or `1`-`5`
//! - Sessions Hub: Exact-CWD / Global list, `nucleo-matcher` fuzzy filter,
//!   live Clean Handoff preview, and native/cross-agent resume

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use crossterm::cursor::MoveTo;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::style::ResetColor;
use crossterm::terminal::{
    Clear as TermClear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode,
};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, List, ListItem, ListState, Paragraph, Wrap};
use x_code_core::{Block, HandoffPolicy, HarnessId, LocalSession, Preview, Role, Tool};

use crate::agents::{AgentInfo, Compat, refresh_agent_counts};

/// Outcome selected by the user inside the `X-Code` Unified Dashboard.
#[derive(Debug, Clone)]
pub enum DashboardAction {
    LaunchNew(HarnessId),
    OpenSession {
        session: Box<LocalSession>,
        target: HarnessId,
    },
    Cancel,
    QuitAll,
}

/// Initial view displayed when opening the dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InitialScreen {
    #[default]
    Agents,
    Sessions,
}

/// Configuration for [`run_dashboard`].
#[derive(Debug, Clone)]
pub struct DashboardConfig {
    pub repo_cwd: Option<PathBuf>,
    pub initial_all: bool,
    pub initial_screen: InitialScreen,
    pub initial_agent: Option<HarnessId>,
    pub policy: HandoffPolicy,
    pub active_label: Option<String>,
    pub active_session_id: Option<String>,
    pub use_alt_screen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Agents,
    Sessions,
}

#[derive(Debug, Clone)]
struct PreviewEntry {
    role: Role,
    text: String,
    is_tool_fallback: bool,
}

#[derive(Debug, Clone, Default)]
struct PreviewSnapshot {
    model: Option<String>,
    turn_count: usize,
    /// `turn_count` is extrapolated (only the end of a long session was read).
    turns_estimated: bool,
    cwd: Option<String>,
    entries: Vec<PreviewEntry>,
    error: Option<String>,
}

impl From<InitialScreen> for Screen {
    fn from(value: InitialScreen) -> Self {
        match value {
            InitialScreen::Agents => Self::Agents,
            InitialScreen::Sessions => Self::Sessions,
        }
    }
}

const STATUS_MSG_TTL: Duration = Duration::from_millis(1600);
const DELETE_CONFIRM_TTL: Duration = Duration::from_secs(6);

struct AppState {
    origin_screen: Screen,
    screen: Screen,
    agent_idx: usize,
    selected_agent: HarnessId,
    agents: Vec<AgentInfo>,
    all_sessions: Vec<LocalSession>,
    repo_cwd: Option<PathBuf>,
    show_all: bool,
    search_focused: bool,
    query: String,
    filtered_indices: Vec<usize>,
    list_state: ListState,
    preview_cache: HashMap<String, PreviewSnapshot>,
    pending_delete: Option<(usize, Instant)>,
    policy: HandoffPolicy,
    active_label: Option<String>,
    active_session_id: Option<String>,
    status_msg: Option<(String, Instant)>,
    matcher: Matcher,
    /// Honors <https://no-color.org>: strip all colors when `NO_COLOR` is set.
    no_color: bool,
}

impl AppState {
    fn new(
        agents: Vec<AgentInfo>,
        all_sessions: Vec<LocalSession>,
        config: DashboardConfig,
    ) -> Self {
        let initial_agent = config.initial_agent.unwrap_or_else(|| {
            agents
                .iter()
                .find(|a| a.available && !is_coming_soon(a.harness))
                .map_or(HarnessId::ClaudeCode, |a| a.harness)
        });
        let initial_agent_idx = AGENT_ORDER
            .iter()
            .position(|h| *h == initial_agent)
            .unwrap_or(0);
        let screen = Screen::from(config.initial_screen);
        let mut app = Self {
            origin_screen: screen,
            screen,
            agent_idx: initial_agent_idx,
            selected_agent: initial_agent,
            agents,
            all_sessions,
            repo_cwd: config.repo_cwd,
            show_all: config.initial_all,
            search_focused: false,
            query: String::new(),
            filtered_indices: Vec::new(),
            list_state: ListState::default(),
            preview_cache: HashMap::new(),
            pending_delete: None,
            policy: config.policy,
            active_label: config.active_label,
            active_session_id: config.active_session_id,
            status_msg: None,
            matcher: Matcher::new(Config::DEFAULT),
            no_color: std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
        };
        app.recompute_filter();
        if screen == Screen::Sessions && !app.filtered_indices.is_empty() {
            app.select_active_or_default(1);
        } else {
            app.list_state.select(Some(0));
        }
        app
    }

    fn select_active_or_default(&mut self, fallback: usize) {
        let row = self
            .active_session_id
            .as_deref()
            .and_then(|sid| {
                self.filtered_indices
                    .iter()
                    .position(|&idx| self.all_sessions[idx].meta.id == sid)
            })
            .map_or(fallback, |pos| pos + 1);
        self.list_state.select(Some(row));
    }

    fn matches_dir_scope(&self, session: &LocalSession) -> bool {
        if self.show_all {
            return true;
        }
        let Some(cwd) = &self.repo_cwd else {
            return true;
        };
        session.matches_cwd(cwd)
    }

    fn recompute_filter(&mut self) {
        let trimmed = self.query.trim();
        let mut scored: Vec<(u32, usize)> = Vec::new();

        if trimmed.is_empty() {
            for (idx, s) in self.all_sessions.iter().enumerate() {
                if self.matches_dir_scope(s) {
                    scored.push((0, idx));
                }
            }
        } else {
            let pattern = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
            let mut buf = Vec::new();
            for (idx, s) in self.all_sessions.iter().enumerate() {
                if !self.matches_dir_scope(s) {
                    continue;
                }
                let haystack = format!(
                    "{} {} {} {}",
                    s.harness.short_badge(),
                    s.meta.title.as_deref().unwrap_or_default(),
                    s.meta.id,
                    s.meta.cwd.as_deref().unwrap_or_default()
                );
                buf.clear();
                let utf32 = Utf32Str::new(&haystack, &mut buf);
                if let Some(score) = pattern.score(utf32, &mut self.matcher) {
                    scored.push((score, idx));
                }
            }
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        }

        self.filtered_indices = scored.into_iter().map(|(_, idx)| idx).collect();
        let max_row = self.filtered_indices.len();
        if !trimmed.is_empty() && max_row > 0 {
            self.list_state.select(Some(1));
        } else {
            let sel = self.list_state.selected().unwrap_or(0).min(max_row);
            self.list_state.select(Some(sel));
        }
    }

    fn selected_session_index(&self) -> Option<usize> {
        let pos = self.list_state.selected()?;
        let session_pos = pos.checked_sub(1)?;
        self.filtered_indices.get(session_pos).copied()
    }

    fn selected_session(&self) -> Option<&LocalSession> {
        let idx = self.selected_session_index()?;
        self.all_sessions.get(idx)
    }

    fn agent_info(&self, harness: HarnessId) -> Option<&AgentInfo> {
        self.agents.iter().find(|a| a.harness == harness)
    }

    fn is_agent_available(&self, harness: HarnessId) -> bool {
        self.agent_info(harness).is_some_and(|a| a.available)
    }

    fn move_selection(&mut self, delta: isize) {
        let max_row = self.filtered_indices.len();
        let cur = self.list_state.selected().unwrap_or(0);
        let next = if delta < 0 {
            cur.saturating_sub(delta.unsigned_abs())
        } else {
            (cur + delta.cast_unsigned()).min(max_row)
        };
        self.list_state.select(Some(next));
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now() + STATUS_MSG_TTL));
    }

    fn arm_delete(&mut self, idx: usize) {
        self.pending_delete = Some((idx, Instant::now() + DELETE_CONFIRM_TTL));
    }

    fn status_text(&self) -> Option<&str> {
        self.status_msg.as_ref().map(|(msg, _)| msg.as_str())
    }

    fn pending_delete_index(&self) -> Option<usize> {
        self.pending_delete.map(|(idx, _)| idx)
    }

    fn expire_timers(&mut self, now: Instant) {
        if self.status_msg.as_ref().is_some_and(|(_, dl)| now >= *dl) {
            self.status_msg = None;
        }
        if self.pending_delete.is_some_and(|(_, dl)| now >= dl) {
            self.pending_delete = None;
        }
    }

    fn next_timer_deadline(&self) -> Option<Instant> {
        let status_dl = self.status_msg.as_ref().map(|(_, dl)| *dl);
        let delete_dl = self.pending_delete.map(|(_, dl)| dl);
        match (status_dl, delete_dl) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    fn refresh(&mut self) {
        self.all_sessions = x_code_core::discover_all();
        refresh_agent_counts(
            &mut self.agents,
            &self.all_sessions,
            self.repo_cwd.as_deref(),
        );
        self.preview_cache.clear();
        self.pending_delete = None;
        self.recompute_filter();
        self.set_status("Refreshed agents and sessions.");
    }

    fn preview_snapshot_for(&mut self, idx: usize) -> PreviewSnapshot {
        let session = &self.all_sessions[idx];
        let cache_key = format!("{}:{}", session.harness, session.meta.id);
        if let Some(cached) = self.preview_cache.get(&cache_key) {
            return cached.clone();
        }

        let snapshot = load_preview_snapshot(session, &self.policy);
        self.preview_cache.insert(cache_key, snapshot.clone());
        snapshot
    }
}

fn cleanup_dashboard_screen(writer: &mut impl io::Write, use_alt_screen: bool) {
    if use_alt_screen {
        let _ = execute!(
            writer,
            ResetColor,
            TermClear(ClearType::All),
            LeaveAlternateScreen
        );
    } else {
        let _ = execute!(writer, ResetColor, TermClear(ClearType::All), MoveTo(0, 0));
    }
}

/// Runs the fullscreen `X-Code` Unified Dashboard TUI.
pub fn run_dashboard(
    agents: Vec<AgentInfo>,
    all_sessions: Vec<LocalSession>,
    config: DashboardConfig,
) -> Result<DashboardAction, String> {
    let use_alt_screen = config.use_alt_screen;
    enable_raw_mode().map_err(|e| format!("failed to enable raw terminal mode: {e}"))?;
    let mut stdout = io::stdout();
    let enter_res = if use_alt_screen {
        execute!(
            stdout,
            EnterAlternateScreen,
            ResetColor,
            TermClear(ClearType::All),
            MoveTo(0, 0)
        )
    } else {
        execute!(stdout, ResetColor, TermClear(ClearType::All), MoveTo(0, 0))
    };
    if let Err(e) = enter_res {
        let _ = disable_raw_mode();
        return Err(format!("failed to prepare dashboard screen: {e}"));
    }

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = match Terminal::new(backend) {
        Ok(t) => t,
        Err(e) => {
            let _ = disable_raw_mode();
            let mut err_stdout = io::stdout();
            cleanup_dashboard_screen(&mut err_stdout, use_alt_screen);
            return Err(format!("failed to initialize terminal UI: {e}"));
        }
    };
    let _ = terminal.clear();

    let mut app = AppState::new(agents, all_sessions, config);
    let loop_result = event_loop(&mut terminal, &mut app);

    cleanup_dashboard_screen(terminal.backend_mut(), use_alt_screen);
    let _ = terminal.show_cursor();
    let _ = disable_raw_mode();

    loop_result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AppState,
) -> Result<DashboardAction, String> {
    loop {
        app.expire_timers(Instant::now());

        let preview = if app.screen == Screen::Sessions {
            app.selected_session_index()
                .map_or_else(PreviewSnapshot::default, |idx| {
                    app.preview_snapshot_for(idx)
                })
        } else {
            PreviewSnapshot::default()
        };

        terminal
            .draw(|f| draw_ui(f, app, &preview))
            .map_err(|e| format!("terminal draw error: {e}"))?;

        if let Some(deadline) = app.next_timer_deadline() {
            let wait = deadline.saturating_duration_since(Instant::now());
            if !event::poll(wait).map_err(|e| format!("terminal input error: {e}"))? {
                continue;
            }
        }

        let ev = event::read().map_err(|e| format!("terminal input error: {e}"))?;
        if let Event::Resize(_, _) = ev {
            let _ = terminal.clear();
            continue;
        }
        let Event::Key(key) = ev else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'q'))
        {
            return Ok(DashboardAction::QuitAll);
        }

        app.expire_timers(Instant::now());
        app.status_msg = None;

        match app.screen {
            Screen::Agents => {
                if let Some(action) = handle_agents_key(app, key) {
                    return Ok(action);
                }
            }
            Screen::Sessions => {
                if let Some(del_idx) = app.pending_delete_index() {
                    app.pending_delete = None;
                    if is_delete_confirm(key) {
                        delete_selected_session(app, del_idx);
                    } else {
                        app.set_status("Delete cancelled.");
                    }
                    continue;
                }

                let action = if app.search_focused {
                    handle_search_key(app, key)
                } else {
                    handle_sessions_key(app, key)
                };
                if let Some(action) = action {
                    return Ok(action);
                }
            }
        }
    }
}

fn ensure_agent_available(app: &mut AppState, target: HarnessId) -> bool {
    if is_coming_soon(target) {
        app.set_status(format!("{} support is coming soon.", target.display_name()));
        return false;
    }
    if app.is_agent_available(target) {
        return true;
    }
    app.set_status(format!(
        "{} is not installed on PATH.",
        target.display_name()
    ));
    false
}

/// `y` / `Y` (without Ctrl/Alt) confirms a pending delete; any other key cancels it.
fn is_delete_confirm(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('y' | 'Y'))
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

fn open_selected_or_new(app: &mut AppState) -> Option<DashboardAction> {
    if !ensure_agent_available(app, app.selected_agent) {
        return None;
    }
    if let Some(sel) = app.selected_session().cloned() {
        Some(DashboardAction::OpenSession {
            session: Box::new(sel),
            target: app.selected_agent,
        })
    } else {
        Some(DashboardAction::LaunchNew(app.selected_agent))
    }
}

fn select_target_agent(app: &mut AppState, target: HarnessId) -> bool {
    if !ensure_agent_available(app, target) {
        return false;
    }
    app.selected_agent = target;
    if let Some(idx) = AGENT_ORDER.iter().position(|h| *h == target) {
        app.agent_idx = idx;
    }
    true
}

fn open_sessions_for_agent(app: &mut AppState, target: HarnessId) {
    if !select_target_agent(app, target) {
        return;
    }
    app.screen = Screen::Sessions;
    if app.filtered_indices.is_empty() {
        app.list_state.select(Some(0));
    } else {
        app.select_active_or_default(1);
    }
}

fn handle_agents_key(app: &mut AppState, key: KeyEvent) -> Option<DashboardAction> {
    let len = AGENT_ORDER.len();
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => Some(DashboardAction::Cancel),
        KeyCode::Up | KeyCode::Char('k') => {
            app.agent_idx = (app.agent_idx + len - 1) % len;
            None
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.agent_idx = (app.agent_idx + 1) % len;
            None
        }
        KeyCode::Char('p') if ctrl => {
            app.agent_idx = (app.agent_idx + len - 1) % len;
            None
        }
        KeyCode::Char('n') if ctrl => {
            app.agent_idx = (app.agent_idx + 1) % len;
            None
        }
        KeyCode::Char(ch @ '1'..='5') => {
            if let Some(harness) = harness_for_digit(ch) {
                open_sessions_for_agent(app, harness);
            }
            None
        }
        KeyCode::Enter | KeyCode::Char('s' | 'S') => {
            open_sessions_for_agent(app, AGENT_ORDER[app.agent_idx]);
            None
        }
        KeyCode::Char('r') => {
            app.refresh();
            None
        }
        _ => None,
    }
}

fn harness_for_digit(ch: char) -> Option<HarnessId> {
    let idx = ch.to_digit(10)?.checked_sub(1)?;
    AGENT_ORDER.get(usize::try_from(idx).ok()?).copied()
}

fn handle_search_key(app: &mut AppState, key: KeyEvent) -> Option<DashboardAction> {
    match key.code {
        KeyCode::Esc => {
            if app.query.is_empty() {
                app.search_focused = false;
            } else {
                app.query.clear();
                app.recompute_filter();
            }
            None
        }
        KeyCode::Enter => {
            app.search_focused = false;
            open_selected_or_new(app)
        }
        KeyCode::Up => {
            app.move_selection(-1);
            None
        }
        KeyCode::Down => {
            app.move_selection(1);
            None
        }
        KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.move_selection(-1);
            None
        }
        KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.move_selection(1);
            None
        }
        KeyCode::Tab => {
            app.show_all = !app.show_all;
            app.recompute_filter();
            None
        }
        KeyCode::Backspace => {
            app.query.pop();
            app.recompute_filter();
            None
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.query.push(ch);
            app.recompute_filter();
            None
        }
        _ => None,
    }
}

fn select_sessions_row(app: &mut AppState, row: usize) {
    let clamped = row.min(app.filtered_indices.len());
    app.list_state.select(Some(clamped));
}

fn delete_selected_session(app: &mut AppState, idx: usize) {
    let Some(session) = app.all_sessions.get(idx) else {
        return;
    };
    let harness = session.harness;
    let id = session.meta.id.clone();

    match session.delete() {
        Ok(()) => {
            app.all_sessions.remove(idx);
            app.preview_cache.remove(&format!("{harness}:{id}"));
            refresh_agent_counts(&mut app.agents, &app.all_sessions, app.repo_cwd.as_deref());
            let prev_row = app.list_state.selected().unwrap_or(0);
            app.recompute_filter();
            select_sessions_row(app, prev_row);
            app.set_status(format!(
                "Deleted {} session {}.",
                harness.short_badge(),
                truncate_str(&id, 10)
            ));
        }
        Err(err) => {
            app.set_status(format!("Failed to delete session: {err}"));
        }
    }
}

fn request_delete_selected_session(app: &mut AppState) {
    let Some(idx) = app.selected_session_index() else {
        app.set_status("Select a session to delete.");
        return;
    };
    let is_active = app
        .active_session_id
        .as_deref()
        .is_some_and(|aid| aid == app.all_sessions[idx].meta.id);
    if is_active {
        app.set_status("Cannot delete the currently active session.");
        return;
    }
    app.arm_delete(idx);
}

fn handle_sessions_key(app: &mut AppState, key: KeyEvent) -> Option<DashboardAction> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc | KeyCode::Backspace
            if app.origin_screen == Screen::Agents && app.active_label.is_none() =>
        {
            app.screen = Screen::Agents;
            None
        }
        KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('q') => Some(DashboardAction::Cancel),
        KeyCode::Char('d') | KeyCode::Delete if !ctrl => {
            request_delete_selected_session(app);
            None
        }
        KeyCode::Enter => open_selected_or_new(app),
        KeyCode::Char(ch @ '1'..='5') => {
            if let Some(harness) = harness_for_digit(ch) {
                select_target_agent(app, harness);
            }
            None
        }
        KeyCode::Char('/') => {
            app.search_focused = true;
            None
        }
        KeyCode::Up | KeyCode::Char('k') => {
            app.move_selection(-1);
            None
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.move_selection(1);
            None
        }
        KeyCode::Char('p') if ctrl => {
            app.move_selection(-1);
            None
        }
        KeyCode::Char('n') if ctrl => {
            app.move_selection(1);
            None
        }
        KeyCode::Home | KeyCode::Char('g') => {
            select_sessions_row(app, 0);
            None
        }
        KeyCode::End | KeyCode::Char('G') => {
            select_sessions_row(app, app.filtered_indices.len());
            None
        }
        KeyCode::Tab => {
            app.show_all = !app.show_all;
            app.recompute_filter();
            None
        }
        KeyCode::Char('r') => {
            app.refresh();
            None
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Theme: a single accent color plus grays. Status colors only carry meaning
// (success / warning / danger); per-agent colors are reserved for badges.
// `NO_COLOR` strips every color after rendering (see `draw_ui`).
// ---------------------------------------------------------------------------
const ACCENT: Color = Color::Cyan;
const SUCCESS: Color = Color::Green;
const WARN: Color = Color::Yellow;
const DANGER: Color = Color::Red;
const TEXT: Color = Color::White;
const SUBTEXT: Color = Color::Gray;
const MUTED: Color = Color::DarkGray;
const ROW_HIGHLIGHT_BG: Color = Color::Rgb(36, 40, 52);

/// Minimum body width (columns) at which the Sessions screen shows the preview pane.
const PREVIEW_MIN_WIDTH: u16 = 100;

/// Agents listed in the TUI but not selectable yet (codec still in progress).
const COMING_SOON: &[HarnessId] = &[HarnessId::CommandCode];

/// Display order of the agents (and their `1`-`5` shortcuts); coming-soon agents go last.
const AGENT_ORDER: [HarnessId; 5] = [
    HarnessId::ClaudeCode,
    HarnessId::Codex,
    HarnessId::OpenCode,
    HarnessId::Antigravity,
    HarnessId::CommandCode,
];

fn is_coming_soon(harness: HarnessId) -> bool {
    COMING_SOON.contains(&harness)
}

// Agents table column widths.
const COL_MARKER: usize = 2;
const COL_NUM: usize = 3;
const COL_NAME: usize = 15;
const COL_VERSION: usize = 12;
const COL_COMPAT: usize = 16;

// Session list column widths.
const BADGE_W: usize = 9;
const TIME_W: usize = 5;

fn muted() -> Style {
    Style::default().fg(MUTED)
}

fn bold(color: Color) -> Style {
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

#[cfg_attr(not(test), allow(dead_code))]
fn padded_horizontal(area: Rect, pad: u16) -> Rect {
    let effective_pad = if area.width <= pad.saturating_mul(2) {
        0
    } else {
        pad
    };
    Rect {
        x: area.x.saturating_add(effective_pad),
        y: area.y,
        width: area.width.saturating_sub(effective_pad.saturating_mul(2)),
        height: area.height,
    }
}

fn centered_frame(area: Rect, max_width: u16, h_pad: u16, v_pad: u16) -> Rect {
    let eff_h = if area.width > h_pad.saturating_mul(2).saturating_add(40) {
        h_pad
    } else {
        0
    };
    let eff_v = if area.height >= 20 { v_pad } else { 0 };
    let avail_w = area.width.saturating_sub(eff_h.saturating_mul(2));
    let w = avail_w.min(max_width);
    let x = area.x.saturating_add(area.width.saturating_sub(w) / 2);
    let y = area.y.saturating_add(eff_v);
    let h = area.height.saturating_sub(eff_v.saturating_mul(2));
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

/// Last path component of `cwd` (`~/src/app` → `app`), or `~` for the home directory.
fn project_name(cwd: &str) -> String {
    let short = tilde_path(cwd);
    short
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .map_or(short.clone(), ToString::to_string)
}

/// Replaces a leading `$HOME` with `~` (`/home/me/src` → `~/src`).
fn tilde_path(path: &str) -> String {
    let Some(home) = std::env::var_os("HOME") else {
        return path.to_string();
    };
    let home = home.to_string_lossy();
    if home.is_empty() {
        return path.to_string();
    }
    match path.strip_prefix(home.as_ref()) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

fn draw_h_divider(f: &mut ratatui::Frame<'_>, area: Rect) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let line = "─".repeat(usize::from(area.width));
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(line, muted()))),
        area,
    );
}

/// Draws a vertical `│` in the middle column of `area`.
fn draw_v_divider(f: &mut ratatui::Frame<'_>, area: Rect) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let col = Rect {
        x: area.x + area.width / 2,
        y: area.y,
        width: 1,
        height: area.height,
    };
    let lines = vec![Line::from(Span::styled("│", muted())); usize::from(area.height)];
    f.render_widget(Paragraph::new(lines), col);
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn truncate_words(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        return s.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let limit = max_chars - 1;
    let cut = if chars[limit].is_whitespace() {
        limit
    } else if let Some(ws) = chars[..limit].iter().rposition(|c| c.is_whitespace())
        && ws >= limit / 2
    {
        ws
    } else {
        limit
    };
    let prefix: String = chars[..cut].iter().collect();
    format!("{}…", prefix.trim_end())
}

fn format_relative_time(ts: DateTime<Utc>) -> String {
    let secs = Utc::now().signed_duration_since(ts).num_seconds();
    if secs < 0 {
        return ts.format("%m-%d").to_string();
    }
    if secs < 60 {
        return "just now".to_string();
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m ago");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    if days < 14 {
        return format!("{days}d ago");
    }
    ts.format("%m-%d").to_string()
}

/// Compact relative time for list columns: `now`, `5m`, `3h`, `2d`, `12-01`.
fn format_relative_short(ts: DateTime<Utc>) -> String {
    let secs = Utc::now().signed_duration_since(ts).num_seconds();
    let (mins, hours) = (secs / 60, secs / 3600);
    let days = hours / 24;
    if secs < 0 || days >= 14 {
        ts.format("%m-%d").to_string()
    } else if secs < 60 {
        "now".to_string()
    } else if mins < 60 {
        format!("{mins}m")
    } else if hours < 24 {
        format!("{hours}h")
    } else {
        format!("{days}d")
    }
}

fn spans_width(spans: &[Span<'_>]) -> u16 {
    u16::try_from(spans.iter().map(Span::width).sum::<usize>()).unwrap_or(u16::MAX)
}

fn draw_ui(f: &mut ratatui::Frame<'_>, app: &mut AppState, preview: &PreviewSnapshot) {
    f.render_widget(Clear, f.area());
    match app.screen {
        Screen::Agents => draw_agents_screen(f, app),
        Screen::Sessions => draw_sessions_screen(f, app, preview),
    }
    if app.no_color {
        for cell in &mut f.buffer_mut().content {
            cell.set_fg(Color::Reset);
            cell.set_bg(Color::Reset);
        }
    }
}

/// `X-Code · ~/cwd  ● active` on the left, screen-specific `right` spans, then a divider.
fn draw_top_bar(f: &mut ratatui::Frame<'_>, app: &AppState, area: Rect, right: Vec<Span<'static>>) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(area);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(10), Constraint::Length(spans_width(&right))])
        .split(rows[0]);

    let cwd = app
        .repo_cwd
        .as_deref()
        .map_or_else(|| "-".to_string(), |p| tilde_path(&p.display().to_string()));
    let active = app.active_label.as_deref().map(|lbl| format!("  ● {lbl}"));
    let reserved =
        "X-Code · ".chars().count() + active.as_ref().map_or(0, |a| a.chars().count()) + 2;
    let max_cwd = usize::from(cols[0].width).saturating_sub(reserved);

    let mut left = vec![
        Span::styled("X-Code", bold(ACCENT)),
        Span::styled(" · ", muted()),
        Span::styled(truncate_str(&cwd, max_cwd), Style::default().fg(SUBTEXT)),
    ];
    if let Some(active) = active {
        left.push(Span::styled(active, Style::default().fg(SUCCESS)));
    }
    f.render_widget(Paragraph::new(Line::from(left)), cols[0]);
    f.render_widget(Paragraph::new(Line::from(right)), cols[1]);
    draw_h_divider(f, rows[1]);
}

/// Builds `key desc · key desc …`, dropping trailing hints that do not fit `width`.
fn hint_line(hints: &[(&'static str, &'static str)], width: usize) -> Line<'static> {
    let mut spans = Vec::new();
    let mut used = 0;
    for (i, &(key, desc)) in hints.iter().enumerate() {
        let sep = if i == 0 { "" } else { " · " };
        let w = sep.chars().count() + key.chars().count() + 1 + desc.chars().count();
        if used + w > width {
            break;
        }
        used += w;
        if !sep.is_empty() {
            spans.push(Span::styled(sep, muted()));
        }
        spans.push(Span::styled(key, bold(SUBTEXT)));
        spans.push(Span::styled(format!(" {desc}"), muted()));
    }
    Line::from(spans)
}

/// Divider + one footer line: `override_line`, else the status message, else `hints`.
fn draw_footer(
    f: &mut ratatui::Frame<'_>,
    app: &AppState,
    area: Rect,
    override_line: Option<Line<'static>>,
    hints: &[(&'static str, &'static str)],
) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(area);
    draw_h_divider(f, rows[0]);
    let line = override_line.unwrap_or_else(|| {
        app.status_text().map_or_else(
            || hint_line(hints, usize::from(rows[1].width)),
            |msg| Line::from(Span::styled(msg.to_string(), Style::default().fg(ACCENT))),
        )
    });
    f.render_widget(Paragraph::new(line), rows[1]);
}

// ---------------------------------------------------------------------------
// Agents screen
// ---------------------------------------------------------------------------

/// Logo variants for the Agents screen, picked by [`pick_banner`] from the free space.
const LOGO_LARGE: [(&str, &str, &str); 4] = [
    (
        "██▄  ▄██",
        "        ",
        " ▄█████▄                  ██          ",
    ),
    (
        " ▀████▀ ",
        "  ▄▄▄▄  ",
        "██    ▀▀   ▄█▀▀█▄    ▄█▀▀▀██   ▄█▀▀█▄ ",
    ),
    (
        " ▄████▄ ",
        "  ▀▀▀▀  ",
        "██    ▄▄  ██    ██  ██    ██  ██▀▀▀▀▀▀",
    ),
    (
        "██▀  ▀██",
        "        ",
        " ▀█████▀   ▀█▄▄█▀    ▀█▄▄▄██   ▀█▄▄█▀ ",
    ),
];
const LOGO_SMALL: [(&str, &str, &str); 2] = [
    ("▀▄▀", " ▄▄ ", "█▀▀ █▀█ █▀▄ █▀▀"),
    ("█ █", "    ", "█▄▄ █▄█ █▄▀ ██▄"),
];
const TAGLINE: &str = "Resume any session in any coding agent";

/// Largest logo that fits `free_w` × `free_h` (rows left after the table), with a
/// blank line above it and the tagline below; `None` when even the small one does not fit.
fn pick_banner(
    free_w: u16,
    free_h: u16,
) -> Option<&'static [(&'static str, &'static str, &'static str)]> {
    // 1 gap row above the banner (the table already starts with a blank row).
    let needs = |logo: &[(&str, &str, &str)]| banner_height(logo).saturating_add(1);
    let width = |logo: &[(&str, &str, &str)]| {
        logo.iter()
            .map(|(a, b, c)| a.chars().count() + b.chars().count() + c.chars().count())
            .max()
            .unwrap_or(0)
            .max(TAGLINE.chars().count())
    };
    [&LOGO_LARGE[..], &LOGO_SMALL[..]]
        .into_iter()
        .find(|logo| free_h >= needs(logo) && usize::from(free_w) >= width(logo))
}

/// Logo rows, a blank spacer (large logo only), then the tagline.
fn banner_height(logo: &[(&str, &str, &str)]) -> u16 {
    u16::try_from(logo.len() + usize::from(has_spacer(logo)) + 1).unwrap_or(u16::MAX)
}

fn has_spacer(logo: &[(&str, &str, &str)]) -> bool {
    logo.len() > LOGO_SMALL.len()
}

fn draw_xcode_banner(
    f: &mut ratatui::Frame<'_>,
    area: Rect,
    logo: &[(&'static str, &'static str, &'static str)],
) {
    let mut lines: Vec<Line<'static>> = logo
        .iter()
        .map(|&(x_part, dash_part, code_part)| {
            Line::from(vec![
                Span::styled(x_part, bold(ACCENT)),
                Span::styled(dash_part, muted()),
                Span::styled(code_part, bold(TEXT)),
            ])
        })
        .collect();
    if has_spacer(logo) {
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(TAGLINE, muted())));
    f.render_widget(Paragraph::new(lines).alignment(Alignment::Center), area);
}

fn draw_agents_screen(f: &mut ratatui::Frame<'_>, app: &AppState) {
    let main = centered_frame(f.area(), 104, 2, 1);
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .split(main);

    let version = Span::styled(format!("v{}", env!("CARGO_PKG_VERSION")), muted());
    draw_top_bar(f, app, root[0], vec![version]);

    // Table: blank, header, one row per agent, blank, path, note.
    let table_h = u16::try_from(2 + AGENT_ORDER.len() + 3).unwrap_or(u16::MAX);
    let free_h = root[1].height.saturating_sub(table_h);
    let body = if let Some(logo) = pick_banner(root[1].width, free_h) {
        let parts = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(banner_height(logo)),
                Constraint::Min(0),
            ])
            .split(root[1]);
        draw_xcode_banner(f, parts[1], logo);
        parts[2]
    } else {
        root[1]
    };

    let mut constraints = vec![Constraint::Length(1); usize::from(table_h)];
    constraints.push(Constraint::Min(0));
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(body);

    draw_agent_header(f, rows[1]);
    for (idx, harness) in AGENT_ORDER.iter().enumerate() {
        draw_agent_row(f, app, idx, *harness, rows[2 + idx]);
    }
    let after = 2 + AGENT_ORDER.len();
    draw_selected_agent_details(f, app, rows[after + 1], rows[after + 2]);

    let exit = if app.active_label.is_some() {
        "return"
    } else {
        "quit"
    };
    let hints = [
        ("↑↓", "select"),
        ("enter", "open"),
        ("1-5", "jump"),
        ("r", "refresh"),
        ("q", exit),
    ];
    draw_footer(f, app, root[2], None, &hints);
}

fn table_prefix_width() -> usize {
    COL_MARKER + COL_NUM + COL_NAME + COL_VERSION + COL_COMPAT
}

fn draw_agent_header(f: &mut ratatui::Frame<'_>, area: Rect) {
    let left = format!(
        "{:w$}{:<n$}{:<v$}{:<c$}",
        "",
        "AGENT",
        "VERSION",
        "COMPAT",
        w = COL_MARKER + COL_NUM,
        n = COL_NAME,
        v = COL_VERSION,
        c = COL_COMPAT,
    );
    let right = format!("SESSIONS {}", session_counts("here", "all"));
    let total = usize::from(area.width);
    let mut spans = vec![Span::styled(left, muted().add_modifier(Modifier::BOLD))];
    if total > table_prefix_width() + right.chars().count() {
        let gap = total - table_prefix_width() - right.chars().count();
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(right, muted().add_modifier(Modifier::BOLD)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Fixed-width `here / all` cell so the `/` lines up across rows and the header.
fn session_counts(here: impl std::fmt::Display, all: impl std::fmt::Display) -> String {
    format!("{here:>4} / {all:<4}")
}

fn compat_label(compat: Compat) -> (&'static str, Style) {
    match compat {
        Compat::Verified => ("✓ verified", Style::default().fg(SUCCESS)),
        Compat::Untested => ("↑ untested", Style::default().fg(WARN)),
        Compat::Outdated => ("⚠ outdated", bold(WARN)),
        Compat::Unknown => ("? unknown", muted()),
        Compat::NotInstalled => ("✗ not installed", muted()),
    }
}

fn draw_agent_row(
    f: &mut ratatui::Frame<'_>,
    app: &AppState,
    idx: usize,
    harness: HarnessId,
    area: Rect,
) {
    let selected = idx == app.agent_idx;
    let info = app.agent_info(harness);
    let compat = info.map_or(Compat::NotInstalled, AgentInfo::compat);
    let version = info.and_then(AgentInfo::short_version).unwrap_or_else(|| {
        if compat == Compat::NotInstalled {
            "—".to_string()
        } else {
            "?".to_string()
        }
    });
    let coming_soon = is_coming_soon(harness);
    let (compat_text, compat_style) = if coming_soon {
        ("coming soon", muted().add_modifier(Modifier::ITALIC))
    } else {
        compat_label(compat)
    };

    let name_style = if selected {
        bold(TEXT)
    } else if coming_soon || compat == Compat::NotInstalled {
        muted()
    } else {
        Style::default().fg(SUBTEXT)
    };
    let value_style = Style::default().fg(if selected { TEXT } else { SUBTEXT });

    let mut spans = vec![
        Span::styled(
            if selected { "▌ " } else { "  " },
            Style::default().fg(ACCENT),
        ),
        Span::styled(format!("{:<w$}", idx + 1, w = COL_NUM), muted()),
        Span::styled(
            format!("{:<w$}", harness.display_name(), w = COL_NAME),
            name_style,
        ),
        Span::styled(
            format!(
                "{:<w$}",
                truncate_str(&version, COL_VERSION - 1),
                w = COL_VERSION
            ),
            value_style,
        ),
        Span::styled(format!("{compat_text:<COL_COMPAT$}"), compat_style),
    ];

    let counts = info.filter(|_| !coming_soon).map_or_else(String::new, |a| {
        session_counts(a.session_count_cwd, a.session_count_all)
    });
    let total = usize::from(area.width);
    let counts_w = counts.chars().count();
    if !counts.is_empty() && total > table_prefix_width() + counts_w {
        spans.push(Span::raw(
            " ".repeat(total - table_prefix_width() - counts_w),
        ));
        spans.push(Span::styled(
            counts,
            Style::default().fg(if selected { SUBTEXT } else { MUTED }),
        ));
    }

    let row_style = if selected {
        Style::default().bg(ROW_HIGHLIGHT_BG)
    } else {
        Style::default()
    };
    f.render_widget(Paragraph::new(Line::from(spans)).style(row_style), area);
}

fn draw_selected_agent_details(
    f: &mut ratatui::Frame<'_>,
    app: &AppState,
    path_area: Rect,
    note_area: Rect,
) {
    let harness = AGENT_ORDER[app.agent_idx];
    let info = app.agent_info(harness);
    let compat = info.map_or(Compat::NotInstalled, AgentInfo::compat);
    let indent = " ".repeat(COL_MARKER + COL_NUM);
    let budget = usize::from(path_area.width).saturating_sub(indent.len());

    if is_coming_soon(harness) {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(
                    "{indent}{}",
                    truncate_str(
                        &format!("{} support is coming soon.", harness.display_name()),
                        budget
                    )
                ),
                muted(),
            ))),
            path_area,
        );
        return;
    }
    let path = info
        .filter(|a| a.available)
        .and_then(|a| a.resolved_path.as_deref())
        .map_or_else(
            || format!("{} is not installed on PATH", harness.display_name()),
            |p| tilde_path(&p.display().to_string()),
        );
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!("{indent}{}", truncate_str(&path, budget)),
            muted(),
        ))),
        path_area,
    );

    let note = match compat {
        Compat::Untested => Some(format!(
            "Verified up to {}; newer releases may change the session format.",
            harness.verified_version()
        )),
        Compat::Outdated => Some(format!(
            "Requires {} or newer for reliable native resume.",
            harness.min_version()
        )),
        _ => None,
    };
    if let Some(note) = note {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("{indent}{}", truncate_str(&note, budget)),
                Style::default().fg(WARN),
            ))),
            note_area,
        );
    }
}

// ---------------------------------------------------------------------------
// Sessions screen
// ---------------------------------------------------------------------------

fn draw_sessions_screen(f: &mut ratatui::Frame<'_>, app: &mut AppState, preview: &PreviewSnapshot) {
    let main = centered_frame(f.area(), 144, 2, 1);
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(main);

    draw_top_bar(f, app, root[0], sessions_top_right(app));
    draw_sessions_body(f, app, preview, root[1]);
    draw_sessions_footer(f, app, root[2]);
}

fn sessions_top_right(app: &AppState) -> Vec<Span<'static>> {
    let target = app.selected_agent;
    let scope = if app.show_all { "all dirs" } else { "this dir" };
    vec![
        Span::styled("target ", muted()),
        Span::styled(target.short_badge(), bold(badge_color(target))),
        Span::styled(" (1-5)", muted()),
        Span::styled("   scope ", muted()),
        Span::styled(scope, Style::default().fg(TEXT)),
        Span::styled(" (tab)", muted()),
    ]
}

fn draw_sessions_body(
    f: &mut ratatui::Frame<'_>,
    app: &mut AppState,
    preview: &PreviewSnapshot,
    area: Rect,
) {
    let (list_area, preview_area) = if area.width >= PREVIEW_MIN_WIDTH {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(44),
                Constraint::Length(3),
                Constraint::Min(10),
            ])
            .split(area);
        draw_v_divider(f, cols[1]);
        (cols[0], Some(cols[2]))
    } else {
        (area, None)
    };

    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(list_area);
    draw_list_header(f, app, parts[0]);

    // The highlight symbol takes 2 columns.
    let list_w = usize::from(parts[2].width).saturating_sub(2);
    let list = List::new(build_session_list_items(app, list_w))
        .highlight_style(
            Style::default()
                .bg(ROW_HIGHLIGHT_BG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▌ ");
    f.render_stateful_widget(list, parts[2], &mut app.list_state);

    if let Some(preview_area) = preview_area {
        draw_preview_pane(f, app, preview, preview_area);
    }
}

fn draw_list_header(f: &mut ratatui::Frame<'_>, app: &AppState, area: Rect) {
    let mut spans = vec![
        Span::styled(
            format!("SESSIONS {}", app.filtered_indices.len()),
            muted().add_modifier(Modifier::BOLD),
        ),
        Span::raw("   "),
    ];
    if app.search_focused || !app.query.is_empty() {
        let prompt = if app.search_focused {
            bold(ACCENT)
        } else {
            muted()
        };
        spans.push(Span::styled("/ ", prompt));
        spans.push(Span::styled(app.query.clone(), Style::default().fg(TEXT)));
        if app.search_focused {
            spans.push(Span::styled("█", Style::default().fg(ACCENT)));
        }
    } else {
        spans.push(Span::styled("/ filter", muted()));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn build_preview_header_lines(
    app: &AppState,
    sel: &LocalSession,
    preview: &PreviewSnapshot,
    inner_w: usize,
) -> Vec<Line<'static>> {
    let title = sanitize_session_title(sel.meta.title.as_deref().unwrap_or_default());
    let title_line = Line::from(Span::styled(truncate_words(&title, inner_w), bold(TEXT)));

    let target = app.selected_agent;
    let (mode_text, mode_color) = if sel.harness == target {
        ("● native".to_string(), SUCCESS)
    } else {
        (
            format!(
                "⇄ convert {} → {}",
                sel.harness.short_badge(),
                target.short_badge()
            ),
            ACCENT,
        )
    };
    let turns = preview.turn_count;
    let approx = if preview.turns_estimated { "~" } else { "" };
    let turns_part = if turns == 1 {
        format!("{approx}1 turn")
    } else {
        format!("{approx}{turns} turns")
    };
    let rel = format_relative_time(sel.updated_at.unwrap_or(sel.meta.timestamp));
    let mut suffix_parts = Vec::new();
    if let Some(model) = preview.model.as_deref().filter(|m| !m.is_empty()) {
        suffix_parts.push(model.to_string());
    }
    suffix_parts.push(turns_part);
    suffix_parts.push(rel);
    let suffix_budget = inner_w.saturating_sub(mode_text.chars().count());
    let suffix = truncate_str(&format!(" · {}", suffix_parts.join(" · ")), suffix_budget);

    let meta_line = Line::from(vec![
        Span::styled(mode_text, Style::default().fg(mode_color)),
        Span::styled(suffix, muted()),
    ]);

    let mut header_lines = vec![title_line, meta_line];
    if app.show_all
        && let Some(cwd) = preview.cwd.as_deref()
    {
        header_lines.push(Line::from(Span::styled(
            truncate_str(&tilde_path(cwd), inner_w),
            muted(),
        )));
    }
    header_lines.push(Line::from(Span::styled("─".repeat(inner_w), muted())));
    header_lines
}

fn build_preview_body_lines(
    entries: &[PreviewEntry],
    inner_w: usize,
    body_h: usize,
) -> Vec<Line<'static>> {
    let last_user_idx = entries.iter().rposition(|e| e.role == Role::User);
    let latest_threshold = last_user_idx.unwrap_or_else(|| entries.len().saturating_sub(1));
    let mut rev_lines: Vec<Line<'static>> = Vec::with_capacity(body_h);

    for (idx, entry) in entries.iter().enumerate().rev() {
        if rev_lines.len() >= body_h {
            break;
        }
        let is_latest = idx >= latest_threshold;
        let line = match entry.role {
            Role::User => {
                let text_style = if is_latest {
                    bold(TEXT)
                } else {
                    Style::default().fg(SUBTEXT)
                };
                Line::from(vec![
                    Span::styled("› ", Style::default().fg(ACCENT)),
                    Span::styled(
                        truncate_words(&entry.text, inner_w.saturating_sub(2)),
                        text_style,
                    ),
                ])
            }
            Role::Assistant => {
                let text_color = if entry.is_tool_fallback {
                    SUBTEXT
                } else if is_latest {
                    TEXT
                } else {
                    MUTED
                };
                Line::from(vec![
                    Span::styled("  ↳ ", muted()),
                    Span::styled(
                        truncate_words(&entry.text, inner_w.saturating_sub(4)),
                        Style::default().fg(text_color),
                    ),
                ])
            }
        };
        rev_lines.push(line);

        if entry.role == Role::User && idx > 0 && rev_lines.len() + 1 < body_h {
            rev_lines.push(Line::from(""));
        }
    }

    rev_lines.reverse();
    rev_lines
}

fn draw_preview_pane(
    f: &mut ratatui::Frame<'_>,
    app: &AppState,
    preview: &PreviewSnapshot,
    area: Rect,
) {
    let Some(sel) = app.selected_session() else {
        f.render_widget(
            Paragraph::new(build_new_session_lines(app)).wrap(Wrap { trim: false }),
            area,
        );
        return;
    };

    let inner_w = usize::from(area.width).max(1);
    let header_lines = build_preview_header_lines(app, sel, preview, inner_w);
    let header_h = u16::try_from(header_lines.len()).unwrap_or(u16::MAX);
    let panes = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(header_h), Constraint::Min(1)])
        .split(area);
    f.render_widget(Paragraph::new(header_lines), panes[0]);

    let body = if let Some(err) = &preview.error {
        Paragraph::new(Line::from(Span::styled(
            err.clone(),
            Style::default().fg(DANGER),
        )))
        .wrap(Wrap { trim: false })
    } else if preview.entries.is_empty() {
        Paragraph::new(Line::from(Span::styled("(no messages yet)", muted())))
    } else {
        let body_h = usize::from(panes[1].height).max(1);
        Paragraph::new(build_preview_body_lines(&preview.entries, inner_w, body_h))
    };
    f.render_widget(body, panes[1]);
}

fn strip_xml_tags_raw(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some(next) = bytes.get(i + 1).copied()
            && (next == b'/' || next.is_ascii_alphabetic())
        {
            let search_end = (i + 64).min(bytes.len());
            if let Some(rel_gt) = bytes[i + 1..search_end].iter().position(|&b| b == b'>')
                && !bytes[i + 1..i + 1 + rel_gt].contains(&b'<')
            {
                if !cleaned.ends_with(' ') && !cleaned.ends_with('\n') {
                    cleaned.push(' ');
                }
                i = i + 2 + rel_gt;
                continue;
            }
        }
        if let Some(ch) = raw[i..].chars().next() {
            cleaned.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    cleaned
}

fn strip_xml_tags(raw: &str) -> String {
    strip_xml_tags_raw(raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

const UNTITLED: &str = "(untitled session)";

fn sanitize_session_title(raw: &str) -> String {
    let collapsed = strip_xml_tags(raw);
    if collapsed.is_empty() {
        UNTITLED.to_string()
    } else {
        collapsed
    }
}

fn build_session_list_items(app: &AppState, width: usize) -> Vec<ListItem<'static>> {
    let target = app.selected_agent;
    let mut items = Vec::with_capacity(app.filtered_indices.len() + 1);
    items.push(ListItem::new(Line::from(vec![
        Span::styled("+ ", bold(ACCENT)),
        Span::styled(
            format!("New {} session", target.display_name()),
            Style::default().fg(TEXT),
        ),
    ])));

    for &idx in &app.filtered_indices {
        let s = &app.all_sessions[idx];
        let is_active = app.active_session_id.as_deref() == Some(s.meta.id.as_str());
        let active_tag = if is_active { "● " } else { "" };
        let time = format!(
            "{:>TIME_W$}",
            format_relative_short(s.updated_at.unwrap_or(s.meta.timestamp))
        );

        // In "all dirs" scope, show which project each session belongs to.
        let dir = if app.show_all {
            s.meta.cwd.as_deref().map_or_else(String::new, |c| {
                format!("{}  ", truncate_str(&project_name(c), 16))
            })
        } else {
            String::new()
        };

        let clean_title = sanitize_session_title(s.meta.title.as_deref().unwrap_or_default());
        let title_style = Style::default().fg(if clean_title == UNTITLED { MUTED } else { TEXT });
        let fixed =
            BADGE_W + active_tag.chars().count() + dir.chars().count() + 1 + time.chars().count();
        let title = truncate_str(&clean_title, width.saturating_sub(fixed));
        let gap = width
            .saturating_sub(fixed + title.chars().count())
            .saturating_add(1);

        items.push(ListItem::new(Line::from(vec![
            Span::styled(
                format!("{:<BADGE_W$}", s.harness.short_badge()),
                Style::default().fg(badge_color(s.harness)),
            ),
            Span::styled(title, title_style),
            Span::raw(" ".repeat(gap)),
            Span::styled(dir, muted()),
            Span::styled(active_tag, Style::default().fg(SUCCESS)),
            Span::styled(time, muted()),
        ])));
    }

    items
}

fn build_new_session_lines(app: &AppState) -> Vec<Line<'static>> {
    let target = app.selected_agent;
    let info = app.agent_info(target);
    let bin_path = info
        .and_then(|a| a.resolved_path.as_deref())
        .map_or_else(|| "-".to_string(), |p| tilde_path(&p.display().to_string()));
    let cwd_str = app
        .repo_cwd
        .as_deref()
        .map_or_else(|| "-".to_string(), |p| tilde_path(&p.display().to_string()));
    let hint = if app.filtered_indices.is_empty() && !app.show_all {
        "No sessions in this directory. Press enter to start one, or tab to show all directories."
    } else {
        "Press enter to start a fresh session, or ↓ to pick an existing one."
    };
    vec![
        Line::from(Span::styled(
            format!("New {} session", target.display_name()),
            bold(TEXT),
        )),
        Line::from(Span::styled("─".repeat(24), muted())),
        Line::from(vec![
            Span::styled("binary  ", muted()),
            Span::styled(bin_path, Style::default().fg(SUBTEXT)),
        ]),
        Line::from(vec![
            Span::styled("cwd     ", muted()),
            Span::styled(cwd_str, Style::default().fg(SUBTEXT)),
        ]),
        Line::from(""),
        Line::from(Span::styled(hint, muted())),
    ]
}

fn delete_confirm_line(app: &AppState, width: usize) -> Option<Line<'static>> {
    let sess = app.all_sessions.get(app.pending_delete_index()?)?;
    let title = sanitize_session_title(sess.meta.title.as_deref().unwrap_or_default());
    let tail = "?  y delete · any other key cancel";
    let head = format!("Delete {} session ", sess.harness.short_badge());
    let budget = width.saturating_sub(head.chars().count() + tail.chars().count() + 2);
    Some(Line::from(vec![
        Span::styled(head, bold(DANGER)),
        Span::styled(
            format!("\"{}\"", truncate_str(&title, budget)),
            Style::default().fg(TEXT),
        ),
        Span::styled("?  ", bold(DANGER)),
        Span::styled("y", bold(DANGER)),
        Span::styled(" delete · any other key cancel", muted()),
    ]))
}

fn draw_sessions_footer(f: &mut ratatui::Frame<'_>, app: &AppState, area: Rect) {
    let confirm = delete_confirm_line(app, usize::from(area.width));
    let back_to_agents = app.origin_screen == Screen::Agents && app.active_label.is_none();
    let exit = if app.active_label.is_some() {
        "return"
    } else {
        "quit"
    };

    let hints: Vec<(&'static str, &'static str)> = if app.search_focused {
        vec![
            ("type", "filter"),
            ("enter", "open"),
            ("↑↓", "select"),
            ("esc", "clear"),
        ]
    } else {
        let mut hints = vec![
            ("↑↓", "select"),
            ("enter", "open"),
            ("/", "filter"),
            ("tab", "scope"),
            ("1-5", "target"),
            ("d/del", "delete"),
        ];
        if back_to_agents {
            hints.extend([("esc", "back"), ("q", "quit")]);
        } else {
            hints.push(("esc", exit));
        }
        // Least important last: `hint_line` drops trailing hints on narrow terminals.
        hints.push(("r", "refresh"));
        hints
    };
    draw_footer(f, app, area, confirm, &hints);
}

fn badge_color(harness: HarnessId) -> Color {
    match harness {
        HarnessId::ClaudeCode => Color::Magenta,
        HarnessId::Codex => Color::Green,
        HarnessId::OpenCode => Color::Cyan,
        HarnessId::CommandCode => Color::Yellow,
        HarnessId::Antigravity => Color::LightBlue,
    }
}

fn format_tool_summary(tool: &Tool) -> String {
    match tool {
        Tool::Write { file_path, .. } => format!("⚙ Write {file_path}"),
        Tool::Edit { file_path, .. } | Tool::MultiEdit { file_path, .. } => {
            format!("⚙ Edit {file_path}")
        }
        Tool::Patch { files, .. } => format!("⚙ Patch {}", files.join(", ")),
        Tool::Bash { command, .. } => format!("⚙ Bash `{command}`"),
        Tool::Read { file_path, .. } => format!("⚙ Read {file_path}"),
        Tool::WebSearch { query } => format!("⚙ WebSearch `{query}`"),
        Tool::WebFetch { url, .. } => format!("⚙ WebFetch {url}"),
        Tool::Todo { items } => format!("⚙ Todo ({} items)", items.len()),
        Tool::Question { questions } => match questions.as_slice() {
            [single] => format!("⚙ Question {}", single.question),
            many => format!("⚙ Question ({} questions)", many.len()),
        },
        Tool::Other { name, .. } => format!("⚙ {name}"),
    }
}

fn strip_markdown_inline(raw: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for line in raw.lines() {
        let mut s = line.trim_start();
        loop {
            if let Some(rest) = s.strip_prefix("> ") {
                s = rest.trim_start();
            } else if let Some(rest) = s
                .strip_prefix("- ")
                .or_else(|| s.strip_prefix("* "))
                .or_else(|| s.strip_prefix("+ "))
            {
                s = rest.trim_start();
            } else if s.starts_with('#') {
                let after_hashes = s.trim_start_matches('#');
                if after_hashes.starts_with(' ') || after_hashes.is_empty() {
                    s = after_hashes.trim_start();
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        let cleaned = s.replace("**", "").replace("__", "").replace('`', "");
        for word in cleaned.split_whitespace() {
            parts.push(word.to_string());
        }
    }
    parts.join(" ")
}

fn extract_preview_entries(body: &[x_code_core::Message], max_entries: usize) -> Vec<PreviewEntry> {
    let mut entries: Vec<PreviewEntry> = Vec::new();

    for msg in body {
        let joined = msg
            .content
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let cleaned = strip_markdown_inline(&strip_xml_tags_raw(&joined));

        match msg.role {
            Role::User => {
                if !cleaned.is_empty() {
                    entries.push(PreviewEntry {
                        role: Role::User,
                        text: cleaned,
                        is_tool_fallback: false,
                    });
                } else if msg.content.iter().any(|b| matches!(b, Block::Image { .. })) {
                    entries.push(PreviewEntry {
                        role: Role::User,
                        text: "[image]".to_string(),
                        is_tool_fallback: false,
                    });
                }
            }
            Role::Assistant => {
                if !cleaned.is_empty() {
                    let next = PreviewEntry {
                        role: Role::Assistant,
                        text: cleaned,
                        is_tool_fallback: false,
                    };
                    if let Some(last) = entries.last_mut()
                        && last.role == Role::Assistant
                    {
                        *last = next;
                    } else {
                        entries.push(next);
                    }
                } else if let Some(tool) = msg.content.iter().find_map(|b| match b {
                    Block::ToolUse { tool, .. } => Some(tool),
                    _ => None,
                }) {
                    let next = PreviewEntry {
                        role: Role::Assistant,
                        text: format_tool_summary(tool),
                        is_tool_fallback: true,
                    };
                    if let Some(last) = entries.last_mut()
                        && last.role == Role::Assistant
                    {
                        if last.is_tool_fallback {
                            *last = next;
                        }
                    } else {
                        entries.push(next);
                    }
                }
            }
        }
    }

    let cut = entries.len().saturating_sub(max_entries);
    entries.split_off(cut)
}

/// Q/A entries shown in the preview pane.
const MAX_PREVIEW_ENTRIES: usize = 30;

/// Loads just enough of the end of `session` to fill the preview pane.
///
/// Starts with the last `PREVIEW_INITIAL_MESSAGES` messages and widens the
/// window while tool-heavy turns leave too few Q/A entries, so long sessions are
/// never parsed in full just to show their last lines.
fn load_preview_snapshot(session: &LocalSession, policy: &HandoffPolicy) -> PreviewSnapshot {
    const PREVIEW_INITIAL_MESSAGES: usize = 120;
    const PREVIEW_MAX_MESSAGES: usize = 7_680;

    let mut limit = PREVIEW_INITIAL_MESSAGES;
    loop {
        let preview = match session.load_preview(policy, limit) {
            Ok(preview) => preview,
            Err(err) => {
                return PreviewSnapshot {
                    error: Some(format!("Failed to parse preview: {err}")),
                    ..PreviewSnapshot::default()
                };
            }
        };
        let snapshot = render_preview_snapshot(&preview);
        let loaded_everything = preview.transcript.body.len() < limit;
        if snapshot.entries.len() >= MAX_PREVIEW_ENTRIES
            || loaded_everything
            || limit >= PREVIEW_MAX_MESSAGES
        {
            return snapshot;
        }
        limit = limit.saturating_mul(4);
    }
}

fn render_preview_snapshot(preview: &Preview) -> PreviewSnapshot {
    let transcript = &preview.transcript;
    PreviewSnapshot {
        model: transcript.meta.model.clone(),
        turn_count: preview.total_messages,
        turns_estimated: preview.total_is_estimate,
        cwd: transcript.meta.cwd.clone(),
        entries: extract_preview_entries(&transcript.body, MAX_PREVIEW_ENTRIES),
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_str_handles_ascii_unicode_and_zero() {
        assert_eq!(truncate_str("hello", 10), "hello");
        assert_eq!(truncate_str("hello world", 5), "hell…");
        assert_eq!(truncate_str("tiếng việt dài", 6), "tiếng…");
        assert_eq!(truncate_str("abc", 1), "…");
        assert_eq!(truncate_str("abc", 0), "");
    }

    #[test]
    fn padded_horizontal_clamps_narrow_areas() {
        let wide = Rect::new(0, 0, 80, 24);
        assert_eq!(padded_horizontal(wide, 2), Rect::new(2, 0, 76, 24));

        let narrow = Rect::new(0, 0, 4, 10);
        assert_eq!(padded_horizontal(narrow, 2), Rect::new(0, 0, 4, 10));
    }

    #[test]
    fn centered_frame_balances_wide_standard_and_narrow_terminals() {
        // Ultra-wide terminal: centers at max_width with vertical padding.
        let wide = Rect::new(0, 0, 180, 40);
        assert_eq!(centered_frame(wide, 104, 2, 1), Rect::new(38, 1, 104, 38));

        // Standard terminal: respects horizontal + vertical padding.
        let std_rect = Rect::new(0, 0, 100, 28);
        assert_eq!(centered_frame(std_rect, 144, 2, 1), Rect::new(2, 1, 96, 26));

        // Narrow/short terminal: drops vertical padding and clamps gracefully.
        let narrow = Rect::new(0, 0, 44, 16);
        assert_eq!(centered_frame(narrow, 104, 2, 1), Rect::new(0, 0, 44, 16));
    }

    #[test]
    fn sanitize_session_title_strips_xml_tags_and_preserves_plain_text() {
        assert_eq!(
            sanitize_session_title("<command-message>superresume</command-message>"),
            "superresume"
        );
        assert_eq!(
            sanitize_session_title(
                "<command-message>x</command-message><command-name>/x-resume</command-name>"
            ),
            "x /x-resume"
        );
        assert_eq!(
            sanitize_session_title("fix x < 5 comparison"),
            "fix x < 5 comparison"
        );
        assert_eq!(
            sanitize_session_title("   <tag></tag>   "),
            "(untitled session)"
        );
        assert_eq!(
            sanitize_session_title("hello   world\nnext"),
            "hello world next"
        );
    }

    #[test]
    fn render_preview_snapshot_extracts_single_line_qa_pairs() {
        let now = Utc::now();
        let meta = x_code_core::Meta {
            id: "sess-preview-test".to_string(),
            source_harness: Some(HarnessId::ClaudeCode),
            timestamp: now,
            cwd: Some("/repo".to_string()),
            git_branch: None,
            title: Some("Test session".to_string()),
            model: None,
            cli_version: None,
        };
        let mut body = Vec::new();
        for idx in 0..34 {
            body.push(x_code_core::Message {
                role: if idx % 2 == 0 {
                    Role::User
                } else {
                    Role::Assistant
                },
                content: vec![Block::Text {
                    text: format!("msg-{idx}"),
                }],
                timestamp: now,
                model: None,
                stop_reason: None,
            });
        }
        body.push(x_code_core::Message {
            role: Role::User,
            content: vec![Block::Text {
                text: "<command-message>fix</command-message>\nline two".to_string(),
            }],
            timestamp: now,
            model: None,
            stop_reason: None,
        });
        body.push(x_code_core::Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "call_1".to_string(),
                tool: Tool::Read {
                    file_path: "src/main.rs".to_string(),
                    offset: None,
                    limit: None,
                },
            }],
            timestamp: now,
            model: None,
            stop_reason: None,
        });
        body.push(x_code_core::Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                tool_use_id: "call_1".to_string(),
                content: x_code_core::ToolOutput::Text("ok".to_string()),
                is_error: false,
            }],
            timestamp: now,
            model: None,
            stop_reason: None,
        });
        body.push(x_code_core::Message {
            role: Role::Assistant,
            content: vec![Block::Text {
                text: "### **first** `line`\n- second line".to_string(),
            }],
            timestamp: now,
            model: None,
            stop_reason: None,
        });

        let transcript = x_code_core::Transcript::new(meta, body);
        let snap = render_preview_snapshot(&Preview::from_full(transcript, usize::MAX));
        assert!(snap.entries.len() <= 30);
        assert_eq!(snap.turn_count, 38);

        let last_two = &snap.entries[snap.entries.len() - 2..];
        assert_eq!(last_two[0].role, Role::User);
        assert_eq!(last_two[0].text, "fix line two");
        assert!(!last_two[0].text.contains('\n'));
        assert_eq!(last_two[1].role, Role::Assistant);
        assert_eq!(last_two[1].text, "first line second line");
        assert!(!last_two[1].is_tool_fallback);
        assert!(!last_two[1].text.contains('\n'));
    }

    #[test]
    fn truncate_words_prefers_clean_word_boundaries() {
        assert_eq!(truncate_words("hello world", 20), "hello world");
        assert_eq!(truncate_words("hiển thị màn hình", 10), "hiển thị…");
        assert_eq!(truncate_words("superlongsingleword", 8), "superlo…");
        assert_eq!(truncate_words("abc", 1), "…");
        assert_eq!(truncate_words("abc", 0), "");
    }

    #[test]
    fn strip_markdown_inline_cleans_headings_bold_code_and_lists() {
        assert_eq!(
            strip_markdown_inline("### **Heading**\n- Use `cargo build` now\n> quote"),
            "Heading Use cargo build now quote"
        );
        assert_eq!(strip_markdown_inline("Issue #42 fixed"), "Issue #42 fixed");
    }

    #[test]
    fn project_name_keeps_only_the_last_component() {
        assert_eq!(project_name("/repo/app"), "app");
        assert_eq!(project_name("/repo/app/"), "app");
        assert_eq!(project_name("relative"), "relative");
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            assert_eq!(project_name(&home.to_string_lossy()), "~");
        }
    }

    #[test]
    fn agent_order_lists_every_agent_once_with_coming_soon_last() {
        assert_eq!(AGENT_ORDER.len(), HarnessId::ALL.len());
        for harness in HarnessId::ALL {
            assert!(AGENT_ORDER.contains(&harness));
        }
        let first_soon = AGENT_ORDER.iter().position(|h| is_coming_soon(*h));
        if let Some(first_soon) = first_soon {
            assert!(AGENT_ORDER[first_soon..].iter().all(|h| is_coming_soon(*h)));
        }
        assert_eq!(harness_for_digit('4'), Some(HarnessId::Antigravity));
        assert_eq!(harness_for_digit('5'), Some(HarnessId::CommandCode));
        assert_eq!(harness_for_digit('0'), None);
        assert_eq!(harness_for_digit('6'), None);
    }

    #[test]
    fn banner_shrinks_then_hides_as_the_terminal_gets_smaller() {
        assert_eq!(pick_banner(120, 20).map(<[_]>::len), Some(LOGO_LARGE.len()));
        assert_eq!(pick_banner(120, 7).map(<[_]>::len), Some(LOGO_LARGE.len()));
        assert_eq!(pick_banner(120, 6).map(<[_]>::len), Some(LOGO_SMALL.len()));
        assert_eq!(pick_banner(120, 4).map(<[_]>::len), Some(LOGO_SMALL.len()));
        assert_eq!(pick_banner(45, 20).map(<[_]>::len), Some(LOGO_SMALL.len()));
        assert_eq!(pick_banner(120, 3), None);
        assert_eq!(pick_banner(30, 20), None);
    }

    #[test]
    fn coming_soon_agents_cannot_be_selected() {
        let mut app = AppState::new(
            Vec::new(),
            Vec::new(),
            DashboardConfig {
                repo_cwd: None,
                initial_all: false,
                initial_screen: InitialScreen::Agents,
                initial_agent: None,
                policy: HandoffPolicy::default(),
                active_label: None,
                active_session_id: None,
                use_alt_screen: false,
            },
        );
        let before = app.selected_agent;
        assert!(!select_target_agent(&mut app, HarnessId::CommandCode));
        assert_eq!(app.selected_agent, before);
        assert_eq!(
            app.status_text(),
            Some("Command Code support is coming soon.")
        );
    }

    #[test]
    fn delete_confirm_accepts_only_plain_y() {
        assert!(is_delete_confirm(KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::NONE
        )));
        assert!(is_delete_confirm(KeyEvent::new(
            KeyCode::Char('Y'),
            KeyModifiers::SHIFT
        )));
        assert!(!is_delete_confirm(KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::CONTROL
        )));
        assert!(!is_delete_confirm(KeyEvent::new(
            KeyCode::Char('n'),
            KeyModifiers::NONE
        )));
        assert!(!is_delete_confirm(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE
        )));
    }

    #[test]
    fn format_relative_short_uses_compact_units() {
        let now = Utc::now();
        assert_eq!(format_relative_short(now), "now");
        assert_eq!(
            format_relative_short(now - chrono::Duration::minutes(5)),
            "5m"
        );
        assert_eq!(
            format_relative_short(now - chrono::Duration::hours(3)),
            "3h"
        );
        assert_eq!(format_relative_short(now - chrono::Duration::days(2)), "2d");
    }

    #[test]
    fn hint_line_drops_hints_that_do_not_fit() {
        let hints = [("↑↓", "select"), ("enter", "open"), ("q", "quit")];
        let full: String = hint_line(&hints, 80)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(full, "↑↓ select · enter open · q quit");
        let narrow: String = hint_line(&hints, 15)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(narrow, "↑↓ select");
    }

    #[test]
    fn transient_footer_timers_expire_at_deadline() {
        let mut app = AppState::new(
            Vec::new(),
            Vec::new(),
            DashboardConfig {
                repo_cwd: None,
                initial_all: false,
                initial_screen: InitialScreen::Sessions,
                initial_agent: None,
                policy: HandoffPolicy::default(),
                active_label: None,
                active_session_id: None,
                use_alt_screen: false,
            },
        );
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t0 + Duration::from_secs(3);

        app.status_msg = Some(("Delete cancelled.".to_string(), t1));
        app.pending_delete = Some((0, t2));
        assert_eq!(app.next_timer_deadline(), Some(t1));

        app.expire_timers(t0);
        assert_eq!(app.status_text(), Some("Delete cancelled."));
        assert_eq!(app.pending_delete_index(), Some(0));

        app.expire_timers(t1);
        assert_eq!(app.status_text(), None);
        assert_eq!(app.pending_delete_index(), Some(0));
        assert_eq!(app.next_timer_deadline(), Some(t2));

        app.expire_timers(t2);
        assert_eq!(app.status_text(), None);
        assert_eq!(app.pending_delete_index(), None);
        assert_eq!(app.next_timer_deadline(), None);
    }

    #[test]
    fn delete_key_triggers_session_delete_request() {
        let mut app = AppState::new(
            Vec::new(),
            Vec::new(),
            DashboardConfig {
                repo_cwd: None,
                initial_all: false,
                initial_screen: InitialScreen::Sessions,
                initial_agent: None,
                policy: HandoffPolicy::default(),
                active_label: None,
                active_session_id: None,
                use_alt_screen: false,
            },
        );
        let action =
            handle_sessions_key(&mut app, KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert!(action.is_none());
        assert_eq!(app.status_text(), Some("Select a session to delete."));

        app.status_msg = None;
        let ctrl_del = handle_sessions_key(
            &mut app,
            KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL),
        );
        assert!(ctrl_del.is_none());
        assert_eq!(app.status_text(), None);
    }
}
