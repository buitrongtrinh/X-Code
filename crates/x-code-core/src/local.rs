//! Unified multi-agent discovery, resolution, native writing, resume commands,
//! and Markdown export across all 4 local stores.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::error::{Error, Result};
use crate::handoff::{self, HandoffPolicy};
use crate::harness::HarnessId;
use crate::harness::antigravity::AntigravityStore;
use crate::harness::claude_code::ClaudeStore;
use crate::harness::codex::CodexStore;
use crate::harness::command_code::CommandCodeStore;
use crate::harness::opencode::OpenCodeStore;
use crate::ir::{Block, Meta, Role, Tool};
use crate::traits::{Common, SessionReader, SessionWriter, Transcript};

/// One session discovered on the local machine across any supported harness.
#[derive(Debug, Clone)]
pub struct LocalSession {
    pub harness: HarnessId,
    pub meta: Meta,
    pub updated_at: Option<DateTime<Utc>>,
    locator: Locator,
}

#[derive(Debug, Clone)]
enum Locator {
    ClaudeCode(PathBuf),
    Codex(PathBuf),
    OpenCode {
        db_path: PathBuf,
        session_id: String,
    },
    CommandCode(PathBuf),
    Antigravity(PathBuf),
}

/// The tail of a session, as loaded by [`LocalSession::load_preview`].
#[derive(Debug, Clone)]
pub struct Preview {
    /// Session metadata plus only the last messages.
    pub transcript: Transcript<Common>,
    /// Message count of the whole session (after [`HandoffPolicy`]).
    pub total_messages: usize,
    /// `true` when `total_messages` was extrapolated from the tail instead of counted.
    pub total_is_estimate: bool,
}

/// Scales the messages found in `read` records up to `total` records.
fn estimate_total(messages_in_tail: usize, read: usize, total: usize) -> usize {
    if read == 0 {
        return messages_in_tail;
    }
    let scaled = (u128::from(messages_in_tail as u64) * u128::from(total as u64)
        + u128::from(read as u64) / 2)
        / u128::from(read as u64);
    usize::try_from(scaled).unwrap_or(usize::MAX)
}

impl Preview {
    /// Keeps the last `max_messages` messages of an already fully loaded transcript.
    #[must_use]
    pub fn from_full(mut transcript: Transcript<Common>, max_messages: usize) -> Self {
        let total_messages = transcript.body.len();
        let skip = total_messages.saturating_sub(max_messages);
        transcript.body.drain(..skip);
        Self {
            transcript,
            total_messages,
            total_is_estimate: false,
        }
    }
}

/// Summary of a newly written native target session.
#[derive(Debug, Clone)]
pub struct WrittenSession {
    pub target: HarnessId,
    pub id: String,
    pub location: String,
    pub cwd: Option<String>,
    pub resume_cmd: (String, Vec<String>),
}

impl WrittenSession {
    /// Formats the native resume command as a shell-ready string for display.
    #[must_use]
    pub fn display_command(&self) -> String {
        let (bin, args) = &self.resume_cmd;
        if args.is_empty() {
            bin.clone()
        } else {
            let quoted: Vec<String> = args
                .iter()
                .map(|a| {
                    if a.contains(char::is_whitespace) {
                        format!("'{a}'")
                    } else {
                        a.clone()
                    }
                })
                .collect();
            format!("{bin} {}", quoted.join(" "))
        }
    }
}

impl LocalSession {
    /// Human-friendly location string (file path or `opencode:<id>`).
    #[must_use]
    pub fn location_display(&self) -> String {
        match &self.locator {
            Locator::ClaudeCode(p)
            | Locator::Codex(p)
            | Locator::CommandCode(p)
            | Locator::Antigravity(p) => p.display().to_string(),
            Locator::OpenCode { session_id, .. } => format!("opencode:{session_id}"),
        }
    }

    /// Loads and parses this session into raw canonical [`Transcript<Common>`].
    pub fn load_common(&self) -> Result<Transcript<Common>> {
        match &self.locator {
            Locator::ClaudeCode(path) => {
                let store = ClaudeStore::new(path.parent().unwrap_or_else(|| Path::new(".")));
                store.load_common(path)
            }
            Locator::Codex(path) => {
                let store = CodexStore::new(path.parent().unwrap_or_else(|| Path::new(".")));
                store.load_common(path)
            }
            Locator::OpenCode {
                db_path,
                session_id,
            } => {
                let store = OpenCodeStore::new(db_path);
                store.load_common(session_id)
            }
            Locator::CommandCode(path) => {
                let store = CommandCodeStore::new(path.parent().unwrap_or_else(|| Path::new(".")));
                store.load_common(path)
            }
            Locator::Antigravity(path) => {
                let store = AntigravityStore::new(path.parent().unwrap_or_else(|| Path::new(".")));
                let mut loaded = store.load_common(path)?;
                if loaded.meta.id.trim().is_empty() {
                    loaded.meta.id.clone_from(&self.meta.id);
                }
                if loaded
                    .meta
                    .cwd
                    .as_deref()
                    .is_none_or(|c| c.trim().is_empty())
                {
                    loaded.meta.cwd.clone_from(&self.meta.cwd);
                }
                if loaded
                    .meta
                    .title
                    .as_deref()
                    .is_none_or(|t| t.trim().is_empty())
                {
                    loaded.meta.title.clone_from(&self.meta.title);
                }
                Ok(loaded)
            }
        }
    }

    /// Loads this session and applies [`HandoffPolicy`] for clean cross-agent resume.
    pub fn load_for_handoff(&self, policy: &HandoffPolicy) -> Result<Transcript<Common>> {
        let common = self.load_common()?;
        Ok(handoff::apply(&common, policy))
    }

    /// Loads only what a preview needs: the last `max_messages` messages (after
    /// [`HandoffPolicy`]) plus the total message count.
    ///
    /// Cheaper than [`Self::load_for_handoff`] on long sessions because harnesses
    /// with a tail reader skip parsing the older history. Falls back to a full
    /// load when no tail reader exists or it fails.
    pub fn load_preview(&self, policy: &HandoffPolicy, max_messages: usize) -> Result<Preview> {
        // Read extra records: the handoff policy may drop some (e.g. non-core tool calls).
        const OVERSCAN: usize = 4;
        if let Locator::ClaudeCode(path) = &self.locator {
            let store = ClaudeStore::new(path.parent().unwrap_or_else(|| Path::new(".")));
            if let Ok(tail) = store.load_tail_common(path, max_messages.saturating_mul(OVERSCAN)) {
                let mut preview =
                    Preview::from_full(handoff::apply(&tail.transcript, policy), max_messages);
                if tail.records_read < tail.records_total {
                    // Only the tail was parsed: extrapolate its records-per-message ratio.
                    preview.total_messages = estimate_total(
                        preview.total_messages,
                        tail.records_read,
                        tail.records_total,
                    );
                    preview.total_is_estimate = true;
                }
                return Ok(preview);
            }
        }
        let full = self.load_for_handoff(policy)?;
        Ok(Preview::from_full(full, max_messages))
    }

    /// Converts this session and persists a brand-new native session into `target`.
    pub fn translate_to(
        &self,
        target: HarnessId,
        policy: &HandoffPolicy,
    ) -> Result<WrittenSession> {
        let handoff = self.load_for_handoff(policy)?;
        write_to_harness(&handoff, target)
    }

    /// Builds a [`WrittenSession`] pointing directly to this existing native session
    /// without converting or writing anything to disk.
    #[must_use]
    pub fn native_resume_session(&self) -> WrittenSession {
        let path_ref = match &self.locator {
            Locator::ClaudeCode(p) | Locator::Codex(p) | Locator::CommandCode(p) => {
                Some(p.as_path())
            }
            Locator::OpenCode { .. } | Locator::Antigravity(_) => None,
        };
        let resume_cmd = resume_command(self.harness, &self.meta.id, path_ref);
        WrittenSession {
            target: self.harness,
            id: self.meta.id.clone(),
            location: self.location_display(),
            cwd: self.meta.cwd.clone(),
            resume_cmd,
        }
    }

    /// Returns `true` when this session belongs to `target_cwd`, matching either
    /// its recorded `meta.cwd` or (for Claude Code / Command Code) its project folder slug.
    #[must_use]
    pub fn matches_cwd(&self, target_cwd: &Path) -> bool {
        if cwd_matches(self.meta.cwd.as_deref(), target_cwd) {
            return true;
        }
        let path = match &self.locator {
            Locator::ClaudeCode(p) | Locator::CommandCode(p) => p,
            Locator::Codex(_) | Locator::OpenCode { .. } | Locator::Antigravity(_) => return false,
        };
        let Some(folder_slug) = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        else {
            return false;
        };
        let raw_slug = crate::harness::encode_project_slug(&target_cwd.to_string_lossy());
        if folder_slug == raw_slug {
            return true;
        }
        std::fs::canonicalize(target_cwd).is_ok_and(|canon| {
            folder_slug == crate::harness::encode_project_slug(&canon.to_string_lossy())
        })
    }

    /// Opens this session in `target`: resumes natively without duplication when
    /// `self.harness == target`, otherwise converts via Clean Handoff.
    /// Returns `(WrittenSession, converted)`.
    pub fn open_in(
        &self,
        target: HarnessId,
        policy: &HandoffPolicy,
    ) -> Result<(WrittenSession, bool)> {
        if self.harness == target {
            Ok((self.native_resume_session(), false))
        } else {
            let written = self.translate_to(target, policy)?;
            Ok((written, true))
        }
    }

    /// Permanently removes this local session from its backing harness store.
    pub fn delete(&self) -> Result<()> {
        match &self.locator {
            Locator::ClaudeCode(path) => ClaudeStore::delete_session(path),
            Locator::Codex(path) => CodexStore::delete_session(path, &self.meta.id),
            Locator::OpenCode {
                db_path,
                session_id,
            } => OpenCodeStore::new(db_path).delete_session(session_id),
            Locator::CommandCode(path) => CommandCodeStore::delete_session(path),
            Locator::Antigravity(path) => AntigravityStore::delete_session(path, &self.meta.id),
        }
    }
}

/// Discovers local sessions across all 4 default harness stores, newest first.
#[must_use]
pub fn discover_all() -> Vec<LocalSession> {
    let mut out = Vec::new();

    if let Some(store) = ClaudeStore::default_root()
        && let Ok(items) = store.discover()
    {
        for item in items {
            out.push(LocalSession {
                harness: item.harness,
                meta: item.meta,
                updated_at: item.updated_at,
                locator: Locator::ClaudeCode(item.reference),
            });
        }
    }

    if let Some(store) = CodexStore::default_root()
        && let Ok(items) = store.discover()
    {
        for item in items {
            out.push(LocalSession {
                harness: item.harness,
                meta: item.meta,
                updated_at: item.updated_at,
                locator: Locator::Codex(item.reference),
            });
        }
    }

    if let Some(store) = OpenCodeStore::default_db()
        && let Ok(items) = store.discover()
    {
        let db_path = store.db_path().to_path_buf();
        for item in items {
            out.push(LocalSession {
                harness: item.harness,
                meta: item.meta,
                updated_at: item.updated_at,
                locator: Locator::OpenCode {
                    db_path: db_path.clone(),
                    session_id: item.reference,
                },
            });
        }
    }

    if let Some(store) = CommandCodeStore::default_root()
        && let Ok(items) = store.discover()
    {
        for item in items {
            out.push(LocalSession {
                harness: item.harness,
                meta: item.meta,
                updated_at: item.updated_at,
                locator: Locator::CommandCode(item.reference),
            });
        }
    }

    if let Some(store) = AntigravityStore::default_root()
        && let Ok(items) = store.discover()
    {
        for item in items {
            out.push(LocalSession {
                harness: item.harness,
                meta: item.meta,
                updated_at: item.updated_at,
                locator: Locator::Antigravity(item.reference),
            });
        }
    }

    out.sort_by(|a, b| {
        let ta = a.updated_at.unwrap_or(a.meta.timestamp);
        let tb = b.updated_at.unwrap_or(b.meta.timestamp);
        tb.cmp(&ta)
    });
    out
}

/// Returns `true` when `session_cwd` refers to the exact same directory as `target_cwd`.
/// Neither parent directories nor subdirectories match.
#[must_use]
pub fn cwd_matches(session_cwd: Option<&str>, target_cwd: &Path) -> bool {
    let Some(raw) = session_cwd.filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    let target = std::fs::canonicalize(target_cwd).unwrap_or_else(|_| target_cwd.to_path_buf());
    let p = Path::new(raw);
    let norm = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    norm == target
}

/// Discovers local sessions whose recorded `cwd` matches `cwd` exactly.
#[must_use]
pub fn discover_for_cwd(cwd: &Path) -> Vec<LocalSession> {
    discover_all()
        .into_iter()
        .filter(|session| session.matches_cwd(cwd))
        .collect()
}

/// Resolves `"latest"`, an exact session ID, or an unambiguous ID prefix from `sessions`.
pub fn resolve_session<'a>(
    selector: &str,
    sessions: &'a [LocalSession],
) -> Result<&'a LocalSession> {
    let needle = selector.trim();
    if needle.is_empty() {
        return Err(Error::InvalidInput("empty session selector".into()));
    }
    if needle.eq_ignore_ascii_case("latest") {
        return sessions
            .first()
            .ok_or_else(|| Error::NotFound("no sessions found".into()));
    }
    if let Some(exact) = sessions.iter().find(|s| s.meta.id == needle) {
        return Ok(exact);
    }
    let matches: Vec<&LocalSession> = sessions
        .iter()
        .filter(|s| s.meta.id.starts_with(needle))
        .collect();
    match matches.len() {
        0 => Err(Error::NotFound(needle.to_string())),
        1 => Ok(matches[0]),
        count => Err(Error::AmbiguousPrefix {
            prefix: needle.to_string(),
            count,
        }),
    }
}

/// Persists `common` as a brand-new native session in `target`'s default store.
pub fn write_to_harness(common: &Transcript<Common>, target: HarnessId) -> Result<WrittenSession> {
    let mut prepared = common.clone();
    if prepared
        .meta
        .cwd
        .as_deref()
        .is_none_or(|c| c.trim().is_empty())
        && let Ok(cwd) = std::env::current_dir()
    {
        prepared.meta.cwd = Some(cwd.to_string_lossy().into_owned());
    }

    match target {
        HarnessId::ClaudeCode => {
            let store = ClaudeStore::default_root().ok_or_else(|| {
                Error::InvalidInput("cannot resolve home directory for Claude Code store".into())
            })?;
            let saved = store.save_common(&prepared)?;
            let cmd = resume_command(target, &saved.id, Some(&saved.reference));
            Ok(WrittenSession {
                target,
                id: saved.id,
                location: saved.reference.display().to_string(),
                cwd: prepared.meta.cwd,
                resume_cmd: cmd,
            })
        }
        HarnessId::Codex => {
            let store = CodexStore::default_root().ok_or_else(|| {
                Error::InvalidInput("cannot resolve home directory for Codex store".into())
            })?;
            let saved = store.save_common(&prepared)?;
            let cmd = resume_command(target, &saved.id, Some(&saved.reference));
            Ok(WrittenSession {
                target,
                id: saved.id,
                location: saved.reference.display().to_string(),
                cwd: prepared.meta.cwd,
                resume_cmd: cmd,
            })
        }
        HarnessId::OpenCode => {
            let store = OpenCodeStore::default_db().ok_or_else(|| {
                Error::InvalidInput("cannot resolve home directory for OpenCode database".into())
            })?;
            let saved = store.save_common(&prepared)?;
            let cmd = resume_command(target, &saved.id, None);
            Ok(WrittenSession {
                target,
                id: saved.id,
                location: store.db_path().display().to_string(),
                cwd: prepared.meta.cwd,
                resume_cmd: cmd,
            })
        }
        HarnessId::CommandCode => {
            let store = CommandCodeStore::default_root().ok_or_else(|| {
                Error::InvalidInput("cannot resolve home directory for Command Code store".into())
            })?;
            let saved = store.save_common(&prepared)?;
            let cmd = resume_command(target, &saved.id, Some(&saved.reference));
            Ok(WrittenSession {
                target,
                id: saved.id,
                location: saved.reference.display().to_string(),
                cwd: prepared.meta.cwd,
                resume_cmd: cmd,
            })
        }
        HarnessId::Antigravity => {
            let store = AntigravityStore::default_root().ok_or_else(|| {
                Error::InvalidInput("cannot resolve home directory for Antigravity store".into())
            })?;
            let saved = store.save_common(&prepared)?;
            let cmd = resume_command(target, &saved.id, None);
            Ok(WrittenSession {
                target,
                id: saved.id,
                location: saved.reference.display().to_string(),
                cwd: prepared.meta.cwd,
                resume_cmd: cmd,
            })
        }
    }
}

/// Returns `(binary, args)` to launch and resume session `id` in `harness`.
/// Honors `SUPERRESUME_<HARNESS>_CMD` template overrides (`{id}` / `{path}`).
#[must_use]
pub fn resume_command(harness: HarnessId, id: &str, path: Option<&Path>) -> (String, Vec<String>) {
    let env_key = format!("SUPERRESUME_{}_CMD", harness.as_str().to_ascii_uppercase());
    if let Ok(template) = std::env::var(&env_key)
        && let Some(parsed) = expand_cmd_template(&template, id, path)
    {
        return parsed;
    }

    match harness {
        HarnessId::ClaudeCode => ("claude".into(), vec!["--resume".into(), id.into()]),
        HarnessId::Codex => ("codex".into(), vec!["resume".into(), id.into()]),
        HarnessId::OpenCode => ("opencode".into(), vec!["-s".into(), id.into()]),
        HarnessId::CommandCode => {
            let target = path.map_or_else(|| id.to_string(), |p| p.display().to_string());
            ("cmd".into(), vec!["--session".into(), target])
        }
        HarnessId::Antigravity => ("agy".into(), vec!["--resume".into(), id.into()]),
    }
}

fn expand_cmd_template(
    template: &str,
    id: &str,
    path: Option<&Path>,
) -> Option<(String, Vec<String>)> {
    let path_str = path.map_or_else(|| id.to_string(), |p| p.display().to_string());
    let mut parts = template
        .split_whitespace()
        .map(|tok| tok.replace("{id}", id).replace("{path}", &path_str));
    let bin = parts.next()?;
    Some((bin, parts.collect()))
}

/// Renders a canonical [`Transcript<Common>`] as a concise, structured Markdown
/// handoff document (used by `superresume export` and `/superresume pull`).
#[must_use]
pub fn render_markdown(transcript: &Transcript<Common>) -> String {
    let mut out = String::new();
    let title = transcript
        .meta
        .effective_title(&transcript.body)
        .unwrap_or_else(|| transcript.meta.id.clone());

    let _ = writeln!(out, "# Session Handoff: {title}\n");
    let _ = writeln!(out, "- **Session ID:** `{}`", transcript.meta.id);
    if let Some(src) = transcript.meta.source_harness {
        let _ = writeln!(out, "- **Source Agent:** {}", src.display_name());
    }
    if let Some(cwd) = &transcript.meta.cwd {
        let _ = writeln!(out, "- **Working Directory:** `{cwd}`");
    }
    if let Some(branch) = &transcript.meta.git_branch {
        let _ = writeln!(out, "- **Git Branch:** `{branch}`");
    }
    out.push('\n');
    out.push_str("---\n\n");

    for msg in &transcript.body {
        let heading = match msg.role {
            Role::User => "### User",
            Role::Assistant => "### Assistant",
        };
        let _ = writeln!(out, "{heading}\n");
        for block in &msg.content {
            match block {
                Block::Text { text } => {
                    let _ = writeln!(out, "{text}\n");
                }
                Block::Thinking { text } => {
                    let _ = writeln!(out, "> *Thinking:* {text}\n");
                }
                Block::ToolUse { tool, .. } => {
                    let _ = writeln!(out, "{}", format_tool_summary(tool));
                }
                Block::ToolResult {
                    content, is_error, ..
                } => {
                    let text = content.as_text();
                    if !text.trim().is_empty() {
                        let status = if *is_error { "error" } else { "ok" };
                        let preview = truncate_multiline(&text, 16, 1200);
                        let _ = writeln!(out, "```text ({status})\n{preview}\n```\n");
                    }
                }
                Block::Image { media_type, .. } => {
                    let _ = writeln!(out, "*[Attached image: `{media_type}`]*\n");
                }
            }
        }
    }
    out
}

fn format_tool_summary(tool: &Tool) -> String {
    match tool {
        Tool::Write { file_path, .. } => format!("- **Write** `{file_path}`\n"),
        Tool::Edit { file_path, .. } | Tool::MultiEdit { file_path, .. } => {
            format!("- **Edit** `{file_path}`\n")
        }
        Tool::Patch { files, .. } => {
            if files.is_empty() {
                "- **Patch** *(files updated)*\n".into()
            } else {
                format!("- **Patch** `{}`\n", files.join("`, `"))
            }
        }
        Tool::Bash { command, .. } => format!("- **Bash** `{command}`\n"),
        Tool::Read { file_path, .. } => format!("- **Read** `{file_path}`\n"),
        Tool::WebSearch { query } => format!("- **WebSearch** `{query}`\n"),
        Tool::WebFetch { url, .. } => format!("- **WebFetch** `{url}`\n"),
        Tool::Todo { items } => format!("- **Todo** ({} items)\n", items.len()),
        Tool::Question { questions } => match questions.as_slice() {
            [single] => format!("- **Question** {}\n", single.question),
            many => format!("- **Question** ({} questions)\n", many.len()),
        },
        Tool::Other { name, .. } => format!("- **Tool** `{name}`\n"),
    }
}

fn truncate_multiline(text: &str, max_lines: usize, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, line) in text.lines().enumerate() {
        if idx >= max_lines || out.len() >= max_chars {
            out.push_str("… (truncated)");
            break;
        }
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cwd_matches_exact_directory_only() {
        let target = Path::new("/home/alice/projects/SuperCode");
        assert!(cwd_matches(Some("/home/alice/projects/SuperCode"), target));
        assert!(!cwd_matches(Some("/home/alice/projects"), target));
        assert!(!cwd_matches(Some("/home/alice"), target));
        assert!(!cwd_matches(
            Some("/home/alice/projects/SuperCode/crates/supercode-core"),
            target
        ));
        assert!(!cwd_matches(None, target));
    }

    #[test]
    fn native_resume_session_preserves_id_and_command() {
        let claude = LocalSession {
            harness: HarnessId::ClaudeCode,
            meta: Meta {
                id: "11111111-2222-3333-4444-555555555555".into(),
                source_harness: Some(HarnessId::ClaudeCode),
                timestamp: Utc::now(),
                cwd: Some("/tmp/repo".into()),
                git_branch: None,
                title: None,
                model: None,
                cli_version: None,
            },
            updated_at: None,
            locator: Locator::ClaudeCode(PathBuf::from(
                "/tmp/.claude/projects/repo/11111111-2222-3333-4444-555555555555.jsonl",
            )),
        };
        let native_claude = claude.native_resume_session();
        assert_eq!(native_claude.target, HarnessId::ClaudeCode);
        assert_eq!(native_claude.id, claude.meta.id);
        assert_eq!(
            native_claude.resume_cmd,
            (
                "claude".into(),
                vec!["--resume".into(), claude.meta.id.clone()]
            )
        );
        if let Ok((opened, converted)) =
            claude.open_in(HarnessId::ClaudeCode, &HandoffPolicy::clean_handoff())
        {
            assert!(!converted);
            assert_eq!(opened.id, claude.meta.id);
        }

        let opencode = LocalSession {
            harness: HarnessId::OpenCode,
            meta: Meta {
                id: "ses_abc123".into(),
                source_harness: Some(HarnessId::OpenCode),
                timestamp: Utc::now(),
                cwd: Some("/tmp/repo".into()),
                git_branch: None,
                title: None,
                model: None,
                cli_version: None,
            },
            updated_at: None,
            locator: Locator::OpenCode {
                db_path: PathBuf::from("/tmp/opencode.db"),
                session_id: "ses_abc123".into(),
            },
        };
        let native_oc = opencode.native_resume_session();
        assert_eq!(native_oc.target, HarnessId::OpenCode);
        assert_eq!(native_oc.id, "ses_abc123");
        assert_eq!(
            native_oc.resume_cmd,
            ("opencode".into(), vec!["-s".into(), "ses_abc123".into()])
        );
    }

    #[test]
    fn matches_cwd_falls_back_to_project_slug_with_underscores() {
        let claude = LocalSession {
            harness: HarnessId::ClaudeCode,
            meta: Meta {
                id: "7755333d-aaa3-4c75-98cf-616cdc2bcfd5".into(),
                source_harness: Some(HarnessId::ClaudeCode),
                timestamp: Utc::now(),
                cwd: Some("/home/alice/tools/tool_gpt".into()),
                git_branch: None,
                title: None,
                model: None,
                cli_version: None,
            },
            updated_at: None,
            locator: Locator::ClaudeCode(PathBuf::from(
                "/home/alice/.claude/projects/-home-alice-projects-tool-gpt/7755333d-aaa3-4c75-98cf-616cdc2bcfd5.jsonl",
            )),
        };

        assert!(claude.matches_cwd(Path::new("/home/alice/projects/tool_gpt")));
        assert!(claude.matches_cwd(Path::new("/home/alice/tools/tool_gpt")));
        assert!(!claude.matches_cwd(Path::new("/home/alice/projects/other")));
    }

    #[test]
    fn delete_removes_claude_file_and_subagents_dir()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("sc-del-claude-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("sess-1"))?;
        let jsonl = dir.join("sess-1.jsonl");
        std::fs::write(&jsonl, "{}\n")?;
        std::fs::write(dir.join("sess-1").join("sub.jsonl"), "{}\n")?;

        let local = LocalSession {
            harness: HarnessId::ClaudeCode,
            meta: Meta {
                id: "sess-1".into(),
                source_harness: Some(HarnessId::ClaudeCode),
                timestamp: Utc::now(),
                cwd: None,
                git_branch: None,
                title: None,
                model: None,
                cli_version: None,
            },
            updated_at: None,
            locator: Locator::ClaudeCode(jsonl.clone()),
        };
        local.delete()?;
        assert!(!jsonl.exists());
        assert!(!dir.join("sess-1").exists());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn delete_removes_opencode_v2_rows() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("sc-del-oc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("opencode.db");
        {
            let conn = rusqlite::Connection::open(&db_path)?;
            conn.execute_batch(
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY);
                 CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT);
                 CREATE TABLE session_part (id TEXT PRIMARY KEY, session_id TEXT);
                 INSERT INTO session_v2 (id) VALUES ('ses_del'), ('ses_keep');
                 INSERT INTO session_message (id, session_id) VALUES ('m1', 'ses_del'), ('m2', 'ses_keep');
                 INSERT INTO session_part (id, session_id) VALUES ('p1', 'ses_del'), ('p2', 'ses_keep');",
            )?;
        }

        let local = LocalSession {
            harness: HarnessId::OpenCode,
            meta: Meta {
                id: "ses_del".into(),
                source_harness: Some(HarnessId::OpenCode),
                timestamp: Utc::now(),
                cwd: None,
                git_branch: None,
                title: None,
                model: None,
                cli_version: None,
            },
            updated_at: None,
            locator: Locator::OpenCode {
                db_path: db_path.clone(),
                session_id: "ses_del".into(),
            },
        };
        local.delete()?;

        let conn = rusqlite::Connection::open(&db_path)?;
        let rem_sess: i64 = conn.query_row("SELECT COUNT(*) FROM session_v2", [], |r| r.get(0))?;
        let rem_msgs: i64 =
            conn.query_row("SELECT COUNT(*) FROM session_message", [], |r| r.get(0))?;
        let rem_parts: i64 =
            conn.query_row("SELECT COUNT(*) FROM session_part", [], |r| r.get(0))?;
        assert_eq!(rem_sess, 1);
        assert_eq!(rem_msgs, 1);
        assert_eq!(rem_parts, 1);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
