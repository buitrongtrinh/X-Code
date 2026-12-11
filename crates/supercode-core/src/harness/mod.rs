//! Harness-specific codecs and local session stores.

pub mod antigravity;
pub mod claude_code;
pub mod codex;
pub mod command_code;
pub mod opencode;

use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::error::{Error, Result};

/// Runtime identifier for supported coding-agent harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessId {
    ClaudeCode,
    Codex,
    OpenCode,
    CommandCode,
    Antigravity,
}

impl HarnessId {
    pub const ALL: [Self; 5] = [
        Self::ClaudeCode,
        Self::Codex,
        Self::OpenCode,
        Self::CommandCode,
        Self::Antigravity,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::CommandCode => "command_code",
            Self::Antigravity => "antigravity",
        }
    }

    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex CLI",
            Self::OpenCode => "OpenCode",
            Self::CommandCode => "Command Code",
            Self::Antigravity => "Antigravity",
        }
    }

    #[must_use]
    pub const fn short_badge(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::CommandCode => "cmd",
            Self::Antigravity => "agy",
        }
    }

    /// Minimum supported agent CLI version for reliable native read/write.
    #[must_use]
    pub const fn min_version(self) -> &'static str {
        match self {
            Self::ClaudeCode => "2.1.0",
            Self::Codex => "0.149.0",
            Self::OpenCode => "2.0.0",
            Self::CommandCode => "1.93.5",
            Self::Antigravity => "1.5.0",
        }
    }

    /// Latest agent CLI version verified against `SuperCode` codecs & stores.
    #[must_use]
    pub const fn verified_version(self) -> &'static str {
        match self {
            Self::ClaudeCode => "2.1.335",
            Self::Codex => "0.173.0",
            Self::OpenCode => "2.4.4",
            Self::CommandCode => "1.94.0",
            Self::Antigravity => "1.5.27",
        }
    }
}

impl fmt::Display for HarnessId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HarnessId {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude_code" | "claude-code" | "claudecode" => Ok(Self::ClaudeCode),
            "codex" | "codex_cli" | "codex-cli" => Ok(Self::Codex),
            "opencode" | "open_code" | "open-code" => Ok(Self::OpenCode),
            "command_code" | "command-code" | "commandcode" | "cmd" | "cmdc" => {
                Ok(Self::CommandCode)
            }
            "antigravity" | "agy" | "anti_gravity" | "anti-gravity" => Ok(Self::Antigravity),
            other => Err(Error::UnknownHarness(other.to_string())),
        }
    }
}

/// Encodes a working directory path into a sanitized project folder name
/// (`/home/alice/src/app` → `-home-alice-src-app`), matching Claude Code and
/// Command Code conventions.
#[must_use]
pub fn encode_project_slug(cwd: &str) -> String {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return "root".to_string();
    }
    let slug: String = trimmed
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    if slug.is_empty() {
        "root".to_string()
    } else {
        slug
    }
}

/// Atomically writes `bytes` to `dest` via a temporary sibling file + rename.
pub(crate) fn atomic_write(dest: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|source| Error::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let tmp_path = parent.join(format!(".superresume-tmp-{}", Uuid::new_v4()));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(source) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(Error::Io {
            path: tmp_path,
            source,
        });
    }

    if let Err(source) = std::fs::rename(&tmp_path, dest) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(Error::Io {
            path: dest.to_path_buf(),
            source,
        });
    }
    Ok(())
}

/// Deterministic `UUIDv5` helper for stable internal entry/message IDs.
#[must_use]
pub(crate) fn det_uuid(session_id: &str, namespace_tag: &str, idx: usize) -> Uuid {
    const NS: Uuid = Uuid::from_bytes([
        0x73, 0x75, 0x70, 0x65, 0x72, 0x72, 0x65, 0x73, 0x75, 0x6d, 0x65, 0x2d, 0x69, 0x72, 0x2d,
        0x31,
    ]);
    Uuid::new_v5(
        &NS,
        format!("{namespace_tag}:{session_id}:{idx}").as_bytes(),
    )
}

/// Parses an ISO-8601 / RFC-3339 timestamp string or Unix epoch (ms or sec) JSON value.
#[must_use]
pub(crate) fn parse_timestamp(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(s) = value.as_str() {
        return DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.with_timezone(&Utc));
    }
    if let Some(n) = value.as_i64() {
        if n.abs() >= 1_000_000_000_000 {
            return Utc.timestamp_millis_opt(n).single();
        }
        return Utc.timestamp_opt(n, 0).single();
    }
    None
}

/// Returns the user's home directory from environment variables (`HOME` / `USERPROFILE`).
#[must_use]
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Reads file modification time as UTC, if available.
#[must_use]
pub(crate) fn file_mtime(path: &Path) -> Option<DateTime<Utc>> {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .map(DateTime::<Utc>::from)
}

/// Recursively collects regular files under `root`, skipping symlinked directories
/// and any directory name listed in `skip_dirs`.
pub(crate) fn walk_files(root: &Path, skip_dirs: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            let name = entry.file_name();
            if name.to_str().is_some_and(|n| skip_dirs.contains(&n)) {
                continue;
            }
            walk_files(&path, skip_dirs, out);
        } else if ft.is_file() || (ft.is_symlink() && path.is_file()) {
            out.push(path);
        }
    }
}

/// Extracts a `data:<media_type>;base64,<data>` URL into `(media_type, data)`.
#[must_use]
pub(crate) fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (header, data) = rest.split_once(',')?;
    let media_type = header.strip_suffix(";base64")?;
    if media_type.is_empty() || data.is_empty() {
        return None;
    }
    Some((media_type.to_string(), data.to_string()))
}
