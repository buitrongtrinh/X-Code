//! Unified Interactive Dashboard TUI:
//! - Vertical Agent Launcher Screen (choose `[1]`-`[5]` with `↑`/`↓` + `Enter` or `1`-`5` to open Sessions)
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
use ratatui::widgets::{
    Block as UiBlock, BorderType, Borders, Clear, List, ListItem, ListState, Padding, Paragraph,
    Wrap,
};
use x_code_core::{Block, HandoffPolicy, HarnessId, LocalSession, Role, Tool};

use crate::agents::{AgentInfo, refresh_agent_counts};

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
const DELETE_CONFIRM_TTL: Duration = Duration::from_secs(3);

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
                .find(|a| a.available)
                .map_or(HarnessId::ClaudeCode, |a| a.harness)
        });
        let initial_agent_idx = HarnessId::ALL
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

        let snapshot = match session.load_for_handoff(&self.policy) {
            Ok(transcript) => render_preview_snapshot(&transcript),
            Err(err) => PreviewSnapshot {
                error: Some(format!("Failed to parse preview: {err}")),
                ..PreviewSnapshot::default()
            },
        };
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
                    if is_alt_d(key) {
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
    if app.is_agent_available(target) {
        return true;
    }
    app.set_status(format!(
        "{} is not installed on PATH.",
        target.display_name()
    ));
    false
}

fn is_alt_d(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('d' | 'D'))
        && key.modifiers.contains(KeyModifiers::ALT)
        && !key.modifiers.contains(KeyModifiers::CONTROL)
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
    if let Some(idx) = HarnessId::ALL.iter().position(|h| *h == target) {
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
    let len = HarnessId::ALL.len();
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
            open_sessions_for_agent(app, HarnessId::ALL[app.agent_idx]);
            None
        }
        KeyCode::Char('r') => {
            app.refresh();
            None
        }
        _ => None,
    }
}

const fn harness_for_digit(ch: char) -> Option<HarnessId> {
    match ch {
        '1' => Some(HarnessId::ClaudeCode),
        '2' => Some(HarnessId::Codex),
        '3' => Some(HarnessId::OpenCode),
        '4' => Some(HarnessId::CommandCode),
        '5' => Some(HarnessId::Antigravity),
        _ => None,
    }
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
        KeyCode::Char('d' | 'D') if is_alt_d(key) => {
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

const ROW_HIGHLIGHT_BG: Color = Color::Rgb(36, 40, 52);
const MUTED: Color = Color::DarkGray;
const TEXT: Color = Color::White;
const SUBTEXT: Color = Color::Gray;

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

fn compact_cwd(path: &str) -> String {
    let parts: Vec<&str> = path.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    if parts.len() <= 2 {
        path.to_string()
    } else {
        format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    }
}

fn draw_h_divider(f: &mut ratatui::Frame<'_>, area: Rect) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let line = "─".repeat(usize::from(area.width));
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(line, Style::default().fg(MUTED)))),
        area,
    );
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

fn draw_ui(f: &mut ratatui::Frame<'_>, app: &mut AppState, preview: &PreviewSnapshot) {
    f.render_widget(Clear, f.area());
    match app.screen {
        Screen::Agents => draw_agents_screen(f, app),
        Screen::Sessions => draw_sessions_screen(f, app, preview),
    }
}

fn draw_top_bar(f: &mut ratatui::Frame<'_>, app: &AppState, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(area);

    let agents_active = app.screen == Screen::Agents;
    let scope_val = if app.show_all {
        "all dirs"
    } else {
        "current dir"
    };
    let right_text = if agents_active {
        "Launcher".to_string()
    } else {
        format!("Scope: {scope_val} (Tab)")
    };
    let right_width = u16::try_from(right_text.chars().count()).unwrap_or(u16::MAX);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(10), Constraint::Length(right_width)])
        .split(rows[0]);

    let active_suffix = app
        .active_label
        .as_deref()
        .map_or_default(|lbl| format!("  ● {lbl}"));
    let cwd_raw = app
        .repo_cwd
        .as_deref()
        .map_or_else(|| "-".to_string(), |p| p.display().to_string());
    let reserved = "X-Code".chars().count() + 2 + active_suffix.chars().count() + 2;
    let max_cwd = usize::from(cols[0].width).saturating_sub(reserved);
    let cwd_display = truncate_str(&cwd_raw, max_cwd);

    let mut left_spans = vec![
        Span::styled(
            "X-Code",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(cwd_display, Style::default().fg(MUTED)),
    ];
    if let Some(lbl) = &app.active_label {
        left_spans.push(Span::styled(
            format!("  ● {lbl}"),
            Style::default().fg(Color::Green),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(left_spans)), cols[0]);

    let right_spans = if agents_active {
        vec![Span::styled("Launcher", Style::default().fg(MUTED))]
    } else {
        vec![
            Span::styled("Scope: ", Style::default().fg(MUTED)),
            Span::styled(
                scope_val,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" (Tab)", Style::default().fg(MUTED)),
        ]
    };
    f.render_widget(Paragraph::new(Line::from(right_spans)), cols[1]);
    draw_h_divider(f, rows[1]);
}

fn draw_xcode_banner(f: &mut ratatui::Frame<'_>, area: Rect) {
    const LOGO_ROWS: [(&str, &str, &str); 4] = [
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

    let x_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let dash_style = Style::default().fg(MUTED);
    let code_style = Style::default().fg(TEXT).add_modifier(Modifier::BOLD);

    let mut lines: Vec<Line<'static>> = LOGO_ROWS
        .iter()
        .map(|&(x_part, dash_part, code_part)| {
            Line::from(vec![
                Span::styled(x_part, x_style),
                Span::styled(dash_part, dash_style),
                Span::styled(code_part, code_style),
            ])
        })
        .collect();
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Cross-Agent Coding Launcher · /x-resume",
        Style::default().fg(MUTED),
    )));

    f.render_widget(Paragraph::new(lines).alignment(Alignment::Center), area);
}

fn draw_agents_screen(f: &mut ratatui::Frame<'_>, app: &AppState) {
    let main = centered_frame(f.area(), 104, 2, 1);
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(9),
            Constraint::Length(2),
        ])
        .split(main);

    draw_top_bar(f, app, root[0]);

    let body = root[1];
    let (card_area, path_area) = if body.width >= 58 && body.height >= 16 {
        let top_pad = body.height.saturating_sub(16) / 3;
        let sections = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(top_pad),
                Constraint::Length(6),
                Constraint::Length(2),
                Constraint::Length(7),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(body);
        draw_xcode_banner(f, sections[1]);
        (sections[3], sections[4])
    } else {
        let sections = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(7),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(body);
        (sections[1], sections[2])
    };

    let card = UiBlock::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(MUTED))
        .padding(Padding::horizontal(1))
        .title(Span::styled(
            " CODING AGENTS ",
            Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
        ));
    let card_inner = card.inner(card_area);
    f.render_widget(card, card_area);

    let agent_constraints = vec![Constraint::Length(1); HarnessId::ALL.len()];
    let agent_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(agent_constraints)
        .split(card_inner);
    for (idx, harness) in HarnessId::ALL.iter().enumerate() {
        draw_agent_row(f, app, idx, *harness, agent_rows[idx]);
    }

    draw_selected_agent_path(f, app, path_area);
    draw_agents_footer(f, app, root[2]);
}

fn draw_agent_row(
    f: &mut ratatui::Frame<'_>,
    app: &AppState,
    idx: usize,
    harness: HarnessId,
    area: Rect,
) {
    const PREFIX_W: usize = 2 + 3 + 15 + 2;

    let selected = idx == app.agent_idx;
    let info = app.agent_info(harness);
    let available = info.is_some_and(|a| a.available);
    let version = info
        .and_then(|a| a.version.as_deref())
        .unwrap_or("installed");
    let cwd_count = info.map_or(0, |a| a.session_count_cwd);
    let all_count = info.map_or(0, |a| a.session_count_all);

    let full_counts = format!("{cwd_count} here · {all_count} all");
    let compact_counts = format!("{cwd_count} here");
    let total_w = usize::from(area.width);
    let counts_text = if total_w >= PREFIX_W + 12 + 2 + full_counts.chars().count() {
        full_counts
    } else if total_w > PREFIX_W + compact_counts.chars().count() + 4 {
        compact_counts
    } else {
        String::new()
    };
    let counts_len = counts_text.chars().count();
    let max_status_w = total_w.saturating_sub(PREFIX_W + counts_len + 2);

    let row_style = if selected {
        Style::default().bg(ROW_HIGHLIGHT_BG)
    } else {
        Style::default()
    };

    let marker = if selected { "▌ " } else { "  " };
    let marker_style = if selected {
        Style::default()
            .fg(badge_color(harness))
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(MUTED)
    };
    let num_style = if selected {
        Style::default().fg(TEXT).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(MUTED)
    };
    let name_style = if selected {
        Style::default().fg(TEXT).add_modifier(Modifier::BOLD)
    } else if available {
        Style::default().fg(SUBTEXT)
    } else {
        Style::default().fg(MUTED)
    };

    let version_ok = info.is_some_and(|a| a.version_ok != Some(false));
    let (status_dot, status_text, dot_color, ver_style) = if available && !version_ok {
        let warn_raw = format!(
            "{} (req >={})",
            truncate_str(version, 15),
            harness.min_version()
        );
        (
            "⚠ ",
            truncate_str(&warn_raw, max_status_w.min(30)),
            Color::Yellow,
            Style::default().fg(Color::Yellow),
        )
    } else if available {
        (
            "✓ ",
            truncate_str(version, max_status_w.min(28)),
            Color::Green,
            if selected {
                Style::default().fg(TEXT)
            } else {
                Style::default().fg(SUBTEXT)
            },
        )
    } else {
        (
            "✗ ",
            truncate_str("not installed", max_status_w),
            Color::Red,
            Style::default().fg(MUTED),
        )
    };

    let counts_style = if selected {
        Style::default().fg(SUBTEXT)
    } else {
        Style::default().fg(MUTED)
    };

    let left_prefix_len = PREFIX_W + status_text.chars().count();
    let gap = total_w.saturating_sub(left_prefix_len + counts_len).max(1);

    let mut spans = vec![
        Span::styled(marker, marker_style),
        Span::styled(format!("{}  ", idx + 1), num_style),
        Span::styled(format!("{:<15}", harness.display_name()), name_style),
        Span::styled(status_dot, Style::default().fg(dot_color)),
        Span::styled(status_text, ver_style),
    ];
    if !counts_text.is_empty() {
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(counts_text, counts_style));
    }

    f.render_widget(Paragraph::new(Line::from(spans)).style(row_style), area);
}

fn draw_selected_agent_path(f: &mut ratatui::Frame<'_>, app: &AppState, area: Rect) {
    let harness = HarnessId::ALL[app.agent_idx];
    let info = app.agent_info(harness);
    let msg = if info.is_some_and(|a| a.available) {
        let path_str = info
            .and_then(|a| a.resolved_path.as_deref())
            .map_or_else(|| "-".to_string(), |p| p.display().to_string());
        let max_len = usize::from(area.width).saturating_sub(9);
        format!("   Path: {}", truncate_str(&path_str, max_len))
    } else {
        "   Not installed on PATH".to_string()
    };

    f.render_widget(
        Paragraph::new(Line::from(Span::styled(msg, Style::default().fg(MUTED)))),
        area,
    );
}

fn draw_sessions_screen(f: &mut ratatui::Frame<'_>, app: &mut AppState, preview: &PreviewSnapshot) {
    let main = centered_frame(f.area(), 144, 2, 1);
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(3),
            Constraint::Min(6),
            Constraint::Length(2),
        ])
        .split(main);

    draw_top_bar(f, app, root[0]);
    draw_target_and_filter_bar(f, app, root[1]);
    draw_sessions_and_preview(f, app, preview, root[2]);
    draw_sessions_footer(f, app, root[3]);
}

fn draw_agents_footer(f: &mut ratatui::Frame<'_>, app: &AppState, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(area);
    draw_h_divider(f, rows[0]);

    if let Some(msg) = app.status_text() {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                msg,
                Style::default().fg(Color::Yellow),
            ))),
            rows[1],
        );
        return;
    }

    let esc_label = if app.active_label.is_some() {
        "return"
    } else {
        "quit"
    };
    let mut spans = Vec::new();
    push_hint(&mut spans, "↑↓", Color::Cyan, "select");
    push_hint(&mut spans, "Enter/1-5", TEXT, "sessions");
    push_hint(&mut spans, "r", Color::Cyan, "refresh");
    push_hint(&mut spans, "q", Color::Red, esc_label);
    f.render_widget(Paragraph::new(Line::from(spans)), rows[1]);
}

fn draw_target_and_filter_bar(f: &mut ratatui::Frame<'_>, app: &AppState, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(area);

    let mut target_spans = vec![Span::styled("Target: ", Style::default().fg(MUTED))];
    for (idx, &harness) in HarnessId::ALL.iter().enumerate() {
        let num = idx + 1;
        let badge = harness.short_badge();
        if harness == app.selected_agent {
            target_spans.push(Span::styled(
                format!(" [{num}] {badge} "),
                Style::default()
                    .fg(badge_color(harness))
                    .bg(ROW_HIGHLIGHT_BG)
                    .add_modifier(Modifier::BOLD),
            ));
            target_spans.push(Span::raw(" "));
        } else if app.is_agent_available(harness) {
            target_spans.push(Span::styled(
                format!("[{num}] {badge}  "),
                Style::default().fg(SUBTEXT),
            ));
        } else {
            target_spans.push(Span::styled(
                format!("[{num}] {badge}  "),
                Style::default().fg(MUTED).add_modifier(Modifier::DIM),
            ));
        }
    }
    f.render_widget(Paragraph::new(Line::from(target_spans)), rows[0]);

    let match_count = if app.query.trim().is_empty() {
        String::new()
    } else if app.filtered_indices.len() == 1 {
        "1 match".to_string()
    } else {
        format!("{} matches", app.filtered_indices.len())
    };
    let count_w = u16::try_from(match_count.chars().count()).unwrap_or(u16::MAX);
    let search_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(10), Constraint::Length(count_w)])
        .split(rows[1]);

    let prompt_style = if app.search_focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(MUTED)
    };
    let mut left_spans = vec![Span::styled("/ ", prompt_style)];
    if app.query.is_empty() && !app.search_focused {
        left_spans.push(Span::styled(
            "press / to filter sessions…",
            Style::default().fg(MUTED),
        ));
    } else {
        left_spans.push(Span::styled(&app.query, Style::default().fg(TEXT)));
        if app.search_focused {
            left_spans.push(Span::styled("█", Style::default().fg(Color::Cyan)));
        }
    }
    f.render_widget(Paragraph::new(Line::from(left_spans)), search_cols[0]);
    if !match_count.is_empty() {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                match_count,
                Style::default().fg(Color::Cyan),
            ))),
            search_cols[1],
        );
    }
    draw_h_divider(f, rows[2]);
}

fn draw_sessions_and_preview(
    f: &mut ratatui::Frame<'_>,
    app: &mut AppState,
    preview: &PreviewSnapshot,
    area: Rect,
) {
    let show_preview = area.width >= 88;
    let (left_area, right_area) = if show_preview {
        let body_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(44),
                Constraint::Length(1),
                Constraint::Percentage(56),
            ])
            .split(area);
        (body_chunks[0], Some(body_chunks[2]))
    } else {
        (area, None)
    };

    let left_block = UiBlock::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(MUTED))
        .padding(Padding::horizontal(1))
        .title(Span::styled(
            format!(" SESSIONS ({}) ", app.filtered_indices.len()),
            Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
        ));
    let left_inner = left_block.inner(left_area);
    f.render_widget(left_block, left_area);

    let list_w = usize::from(left_inner.width);
    let items = build_session_list_items(app, list_w);
    let list = List::new(items)
        .highlight_style(
            Style::default()
                .bg(ROW_HIGHLIGHT_BG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▌ ");
    f.render_stateful_widget(list, left_inner, &mut app.list_state);

    if let Some(preview_area) = right_area {
        draw_preview_pane(f, app, preview, preview_area);
    }
}

fn build_preview_header_lines(
    app: &AppState,
    sel: &LocalSession,
    preview: &PreviewSnapshot,
    inner_w: usize,
) -> Vec<Line<'static>> {
    let title = sanitize_session_title(sel.meta.title.as_deref().unwrap_or_default());
    let title_line = Line::from(Span::styled(
        truncate_words(&title, inner_w),
        Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
    ));

    let target = app.selected_agent;
    let (mode_text, mode_color) = if sel.harness == target {
        ("● Native".to_string(), Color::Green)
    } else {
        (
            format!(
                "⇄ Convert {} → {}",
                sel.harness.short_badge(),
                target.short_badge()
            ),
            Color::Cyan,
        )
    };
    let turns = preview.turn_count;
    let turns_part = if turns == 1 {
        "1 turn".to_string()
    } else {
        format!("{turns} turns")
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
        Span::styled(
            mode_text,
            Style::default().fg(mode_color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(suffix, Style::default().fg(MUTED)),
    ]);

    let mut header_lines = vec![title_line, meta_line];
    if app.show_all
        && let Some(cwd) = preview.cwd.as_deref()
    {
        header_lines.push(Line::from(Span::styled(
            format!("CWD: {}", truncate_str(cwd, inner_w.saturating_sub(5))),
            Style::default().fg(MUTED),
        )));
    }
    header_lines.push(Line::from(Span::styled(
        "─".repeat(inner_w),
        Style::default().fg(MUTED),
    )));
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
                let prefix_style = if is_latest {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Cyan)
                };
                let text_style = if is_latest {
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(SUBTEXT)
                };
                Line::from(vec![
                    Span::styled("› ", prefix_style),
                    Span::styled(
                        truncate_words(&entry.text, inner_w.saturating_sub(2)),
                        text_style,
                    ),
                ])
            }
            Role::Assistant => {
                let prefix_color = if entry.is_tool_fallback {
                    Color::Yellow
                } else {
                    Color::Green
                };
                let text_color = if entry.is_tool_fallback {
                    Color::Yellow
                } else if is_latest {
                    TEXT
                } else {
                    MUTED
                };
                Line::from(vec![
                    Span::styled("  ↳ ", Style::default().fg(prefix_color)),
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
    preview_area: Rect,
) {
    let sel = app.selected_session();
    let right_title = if sel.is_some() {
        " PREVIEW "
    } else {
        " NEW SESSION "
    };

    let right_block = UiBlock::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(MUTED))
        .padding(Padding::horizontal(1))
        .title(Span::styled(
            right_title,
            Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
        ));
    let right_inner = right_block.inner(preview_area);
    f.render_widget(right_block, preview_area);

    let Some(sel) = sel else {
        let info_lines = build_new_session_lines(app);
        f.render_widget(
            Paragraph::new(info_lines).wrap(Wrap { trim: false }),
            right_inner,
        );
        return;
    };

    let inner_w = usize::from(right_inner.width).max(1);
    let header_lines = build_preview_header_lines(app, sel, preview, inner_w);
    let header_h = u16::try_from(header_lines.len()).unwrap_or(u16::MAX);
    let panes = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(header_h), Constraint::Min(1)])
        .split(right_inner);

    f.render_widget(Paragraph::new(header_lines), panes[0]);

    if let Some(err) = &preview.error {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                err.clone(),
                Style::default().fg(Color::Red),
            )))
            .wrap(Wrap { trim: false }),
            panes[1],
        );
        return;
    }

    if preview.entries.is_empty() {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "(no messages yet)",
                Style::default().fg(MUTED),
            ))),
            panes[1],
        );
        return;
    }

    let body_h = usize::from(panes[1].height).max(1);
    let lines = build_preview_body_lines(&preview.entries, inner_w, body_h);
    f.render_widget(Paragraph::new(lines), panes[1]);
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

fn sanitize_session_title(raw: &str) -> String {
    let collapsed = strip_xml_tags(raw);
    if collapsed.is_empty() {
        "(untitled session)".to_string()
    } else {
        collapsed
    }
}

fn build_session_list_items(app: &AppState, list_w: usize) -> Vec<ListItem<'static>> {
    let target = app.selected_agent;
    let new_item = ListItem::new(vec![
        Line::from(vec![
            Span::styled(
                "+ ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("Start new {} session", target.display_name()),
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(Span::styled(
            "  Fresh conversation in current directory",
            Style::default().fg(MUTED),
        )),
    ]);

    let mut items = Vec::with_capacity(app.filtered_indices.len() + 1);
    items.push(new_item);

    for &idx in &app.filtered_indices {
        let s = &app.all_sessions[idx];
        let rel = format_relative_time(s.updated_at.unwrap_or(s.meta.timestamp));
        let clean_title = sanitize_session_title(s.meta.title.as_deref().unwrap_or_default());
        let is_active = app.active_session_id.as_deref() == Some(s.meta.id.as_str());
        let active_reserve = if is_active { 10 } else { 0 };
        let title = truncate_str(&clean_title, list_w.saturating_sub(14 + active_reserve));

        let mut title_spans = vec![
            Span::styled(
                format!("{:<9} ", s.harness.short_badge()),
                Style::default()
                    .fg(badge_color(s.harness))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(title, Style::default().fg(TEXT)),
        ];
        if is_active {
            title_spans.push(Span::styled(
                "  ● active",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        let short_id: String = s.meta.id.chars().take(10).collect();
        let (mode_tag, mode_color) = if s.harness == target {
            ("native", Color::Green)
        } else {
            ("convert", Color::Cyan)
        };
        let prefix_meta = format!("  {rel} · ");
        let tail_raw = if app.show_all {
            let cwd_short = s
                .meta
                .cwd
                .as_deref()
                .map_or_else(|| "-".to_string(), compact_cwd);
            format!(" · {short_id} · {cwd_short}")
        } else {
            format!(" · {short_id}")
        };
        let tail_budget =
            list_w.saturating_sub(2 + prefix_meta.chars().count() + mode_tag.chars().count());
        let tail = truncate_str(&tail_raw, tail_budget);

        items.push(ListItem::new(vec![
            Line::from(title_spans),
            Line::from(vec![
                Span::styled(prefix_meta, Style::default().fg(MUTED)),
                Span::styled(mode_tag, Style::default().fg(mode_color)),
                Span::styled(tail, Style::default().fg(MUTED)),
            ]),
        ]));
    }

    items
}

fn build_new_session_lines(app: &AppState) -> Vec<Line<'static>> {
    let target = app.selected_agent;
    let info = app.agent_info(target);
    let bin_path = info
        .and_then(|a| a.resolved_path.as_deref())
        .map_or_else(|| "-".to_string(), |p| p.display().to_string());
    let cwd_str = app
        .repo_cwd
        .as_deref()
        .map_or_else(|| "-".to_string(), |p| p.display().to_string());
    let hint = if app.filtered_indices.is_empty() && !app.show_all {
        "No sessions in current dir. Press Enter to start, or Tab for all dirs."
    } else {
        "Press Enter to launch a fresh session, or ↓ to pick an existing session."
    };
    vec![
        Line::from(vec![
            Span::styled("Agent: ", Style::default().fg(MUTED)),
            Span::styled(
                target.display_name(),
                Style::default()
                    .fg(badge_color(target))
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("Binary: ", Style::default().fg(MUTED)),
            Span::raw(bin_path),
        ]),
        Line::from(vec![
            Span::styled("CWD: ", Style::default().fg(MUTED)),
            Span::raw(cwd_str),
        ]),
        Line::from(""),
        Line::from(Span::styled(hint, Style::default().fg(SUBTEXT))),
    ]
}

fn push_hint(spans: &mut Vec<Span<'static>>, key: &'static str, color: Color, desc: &'static str) {
    if !spans.is_empty() {
        spans.push(Span::styled("  ", Style::default().fg(MUTED)));
    }
    spans.push(Span::styled(
        key,
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(format!(" {desc}"), Style::default().fg(MUTED)));
}

fn draw_sessions_footer(f: &mut ratatui::Frame<'_>, app: &AppState, area: Rect) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(area);
    draw_h_divider(f, rows[0]);

    if let Some(idx) = app.pending_delete_index()
        && let Some(sess) = app.all_sessions.get(idx)
    {
        let title = sanitize_session_title(sess.meta.title.as_deref().unwrap_or_default());
        let max_title = usize::from(rows[1].width).saturating_sub(48);
        let confirm = Line::from(vec![
            Span::styled(
                "Alt+d",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" again to delete [{}] ", sess.harness.short_badge()),
                Style::default().fg(Color::Red),
            ),
            Span::styled(
                format!("\"{}\"  ", truncate_str(&title, max_title)),
                Style::default().fg(TEXT),
            ),
            Span::styled(
                "Esc",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" cancel", Style::default().fg(MUTED)),
        ]);
        f.render_widget(Paragraph::new(confirm), rows[1]);
        return;
    }

    if let Some(msg) = app.status_text() {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                msg,
                Style::default().fg(Color::Yellow),
            ))),
            rows[1],
        );
        return;
    }

    let mut spans = Vec::new();
    if app.search_focused {
        push_hint(&mut spans, "type", Color::Cyan, "filter");
        push_hint(&mut spans, "Enter", TEXT, "open");
        push_hint(&mut spans, "Esc", Color::Red, "clear/exit");
        push_hint(&mut spans, "↑↓", Color::Cyan, "select");
    } else {
        push_hint(&mut spans, "↑↓", Color::Cyan, "select");
        push_hint(&mut spans, "Enter", TEXT, "open");
        push_hint(&mut spans, "Alt+d×2", Color::Red, "delete");
        push_hint(&mut spans, "/", Color::Cyan, "search");
        push_hint(&mut spans, "Tab", Color::Cyan, "scope");
        push_hint(&mut spans, "1-5", Color::Cyan, "target");
        if app.origin_screen == Screen::Agents && app.active_label.is_none() {
            push_hint(&mut spans, "Esc", Color::Yellow, "back");
            push_hint(&mut spans, "q", Color::Red, "quit");
        } else {
            let exit_label = if app.active_label.is_some() {
                "return"
            } else {
                "quit"
            };
            push_hint(&mut spans, "Esc/q", Color::Red, exit_label);
        }
    }

    f.render_widget(Paragraph::new(Line::from(spans)), rows[1]);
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

fn render_preview_snapshot(
    transcript: &x_code_core::Transcript<x_code_core::Common>,
) -> PreviewSnapshot {
    const MAX_PREVIEW_ENTRIES: usize = 30;

    PreviewSnapshot {
        model: transcript.meta.model.clone(),
        turn_count: transcript.body.len(),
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
    fn compact_cwd_keeps_short_paths_and_trims_deep_paths() {
        assert_eq!(compact_cwd("/repo"), "/repo");
        assert_eq!(
            compact_cwd("/home/user/projects/SuperCode"),
            "…/projects/SuperCode"
        );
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
        let snap = render_preview_snapshot(&transcript);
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
    fn alt_d_predicate_matches_only_alt_d() {
        assert!(is_alt_d(KeyEvent::new(
            KeyCode::Char('d'),
            KeyModifiers::ALT
        )));
        assert!(is_alt_d(KeyEvent::new(
            KeyCode::Char('D'),
            KeyModifiers::ALT | KeyModifiers::SHIFT
        )));
        assert!(!is_alt_d(KeyEvent::new(
            KeyCode::Char('d'),
            KeyModifiers::NONE
        )));
        assert!(!is_alt_d(KeyEvent::new(
            KeyCode::Char('d'),
            KeyModifiers::ALT | KeyModifiers::CONTROL
        )));
        assert!(!is_alt_d(KeyEvent::new(KeyCode::Delete, KeyModifiers::ALT)));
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
}
