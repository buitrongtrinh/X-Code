//! Agent binary registry, `$PATH` health check, version probing, and per-agent session counts.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;
use x_code_core::{HarnessId, LocalSession};

/// Runtime health & capability summary for one supported local coding agent.
#[derive(Debug, Clone, Serialize)]
pub struct AgentInfo {
    pub harness: HarnessId,
    pub binary: String,
    pub resolved_path: Option<PathBuf>,
    pub version: Option<String>,
    pub min_version: &'static str,
    pub verified_version: &'static str,
    pub version_ok: Option<bool>,
    pub available: bool,
    pub session_count_cwd: usize,
    pub session_count_all: usize,
}

/// How the installed agent version relates to what `X-Code` has verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compat {
    /// Binary not found on `$PATH`.
    NotInstalled,
    /// Installed, but `--version` was not probed or could not be parsed.
    Unknown,
    /// Older than [`HarnessId::min_version`]; native read/write may break.
    Outdated,
    /// Between `min_version` and `verified_version` (inclusive).
    Verified,
    /// Newer than [`HarnessId::verified_version`]; not covered by compat checks yet.
    Untested,
}

impl AgentInfo {
    /// Classifies the detected version against `min_version` / `verified_version`.
    #[must_use]
    pub fn compat(&self) -> Compat {
        if !self.available {
            return Compat::NotInstalled;
        }
        let Some(version) = self.version.as_deref() else {
            return Compat::Unknown;
        };
        match (
            meets_min_version(version, self.min_version),
            meets_min_version(self.verified_version, version),
        ) {
            (Some(false), _) => Compat::Outdated,
            (Some(true), Some(true)) => Compat::Verified,
            (Some(true), Some(false)) => Compat::Untested,
            _ => Compat::Unknown,
        }
    }

    /// Detected version reduced to `MAJOR.MINOR.PATCH` (e.g. `codex-cli 0.173.0` → `0.173.0`),
    /// falling back to the raw `--version` line when it holds no semver triple.
    #[must_use]
    pub fn short_version(&self) -> Option<String> {
        let raw = self.version.as_deref()?;
        Some(
            extract_semver(raw).map_or_else(|| raw.to_string(), |(a, b, c)| format!("{a}.{b}.{c}")),
        )
    }
}

/// Candidate executable names ordered by preference for a given harness.
#[must_use]
pub const fn candidate_binaries(harness: HarnessId) -> &'static [&'static str] {
    match harness {
        HarnessId::ClaudeCode => &["claude"],
        HarnessId::Codex => &["codex"],
        HarnessId::OpenCode => &["opencode"],
        HarnessId::CommandCode => &["cmd", "cmdc", "command-code"],
        HarnessId::Antigravity => &["agy", "antigravity"],
    }
}

/// Probes all 4 coding agents in parallel and attaches session counts for `cwd`.
#[must_use]
pub fn detect_all_agents(sessions: &[LocalSession], cwd: Option<&Path>) -> Vec<AgentInfo> {
    detect_all_agents_with_progress(sessions, cwd, |_| {})
}

/// Probes all 4 coding agents in parallel, invoking `on_agent_done` as each completes.
#[must_use]
pub fn detect_all_agents_with_progress<F>(
    sessions: &[LocalSession],
    cwd: Option<&Path>,
    on_agent_done: F,
) -> Vec<AgentInfo>
where
    F: Fn(HarnessId) + Sync,
{
    let callback = &on_agent_done;
    std::thread::scope(|scope| {
        let handles: Vec<_> = HarnessId::ALL
            .iter()
            .map(|&harness| {
                scope.spawn(move || {
                    let info = detect_one(harness, sessions, cwd, true);
                    callback(harness);
                    info
                })
            })
            .collect();

        handles
            .into_iter()
            .zip(HarnessId::ALL.iter().copied())
            .map(|(handle, harness)| {
                handle
                    .join()
                    .unwrap_or_else(|_| missing_agent(harness, sessions, cwd))
            })
            .collect()
    })
}

/// Probes `$PATH` availability and session counts for all 4 coding agents without
/// spawning `--version` subprocesses.
#[must_use]
pub fn detect_all_agents_fast(sessions: &[LocalSession], cwd: Option<&Path>) -> Vec<AgentInfo> {
    HarnessId::ALL
        .iter()
        .map(|&harness| detect_one(harness, sessions, cwd, false))
        .collect()
}

/// Refreshes per-agent session counts in-place while preserving cached paths and versions.
pub fn refresh_agent_counts(
    agents: &mut [AgentInfo],
    sessions: &[LocalSession],
    cwd: Option<&Path>,
) {
    for agent in agents {
        let (cwd_count, all_count) = count_sessions(agent.harness, sessions, cwd);
        agent.session_count_cwd = cwd_count;
        agent.session_count_all = all_count;
    }
}

fn detect_one(
    harness: HarnessId,
    sessions: &[LocalSession],
    cwd: Option<&Path>,
    probe_versions: bool,
) -> AgentInfo {
    let candidates = candidate_binaries(harness);
    let default_bin = candidates.first().copied().unwrap_or_default().to_string();
    let (session_count_cwd, session_count_all) = count_sessions(harness, sessions, cwd);

    let (binary, resolved_path) = match find_in_path(candidates) {
        Some((bin, path)) => (bin, Some(path)),
        None => (default_bin, None),
    };

    let version = if probe_versions {
        resolved_path.as_deref().and_then(probe_version)
    } else {
        None
    };
    let available = resolved_path.is_some();
    let min_version = harness.min_version();
    let verified_version = harness.verified_version();
    let version_ok = version
        .as_deref()
        .and_then(|v| meets_min_version(v, min_version));

    AgentInfo {
        harness,
        binary,
        resolved_path,
        version,
        min_version,
        verified_version,
        version_ok,
        available,
        session_count_cwd,
        session_count_all,
    }
}

fn missing_agent(harness: HarnessId, sessions: &[LocalSession], cwd: Option<&Path>) -> AgentInfo {
    let (session_count_cwd, session_count_all) = count_sessions(harness, sessions, cwd);
    let binary = candidate_binaries(harness)
        .first()
        .copied()
        .unwrap_or_default()
        .to_string();
    AgentInfo {
        harness,
        binary,
        resolved_path: None,
        version: None,
        min_version: harness.min_version(),
        verified_version: harness.verified_version(),
        version_ok: None,
        available: false,
        session_count_cwd,
        session_count_all,
    }
}

fn count_sessions(
    harness: HarnessId,
    sessions: &[LocalSession],
    cwd: Option<&Path>,
) -> (usize, usize) {
    let mut cwd_count = 0usize;
    let mut all_count = 0usize;
    for s in sessions {
        if s.harness == harness {
            all_count += 1;
            if cwd.is_none_or(|dir| s.matches_cwd(dir)) {
                cwd_count += 1;
            }
        }
    }
    (cwd_count, all_count)
}

/// Resolves the first existing executable matching any name in `candidates` along `$PATH`.
#[must_use]
pub fn find_in_path(candidates: &[&str]) -> Option<(String, PathBuf)> {
    let path_var = std::env::var_os("PATH")?;
    let dirs: Vec<PathBuf> = std::env::split_paths(&path_var).collect();

    for &name in candidates {
        for dir in &dirs {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some((name.to_string(), candidate));
            }
            #[cfg(windows)]
            {
                for ext in ["exe", "cmd", "bat"] {
                    let with_ext = dir.join(format!("{name}.{ext}"));
                    if is_executable_file(&with_ext) {
                        return Some((name.to_string(), with_ext));
                    }
                }
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Runs `<path> --version` cleanly and parses a compact display string.
#[must_use]
pub fn probe_version(path: &Path) -> Option<String> {
    let output = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if let Some(parsed) = parse_version_line(&stdout) {
        return Some(parsed);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    parse_version_line(&stderr)
}

/// Extracts the first non-empty line, trims it, and normalizes to <= 32 characters.
#[must_use]
pub fn parse_version_line(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut out = String::new();
    for ch in line.chars() {
        if out.chars().count() >= 32 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    Some(out)
}

/// Extracts the first `MAJOR.MINOR.PATCH` semantic version triple from `raw`
/// (ignoring optional leading prefixes such as `v` or tool names and trailing
/// pre-release/build metadata).
#[must_use]
pub fn extract_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            if let Some((triple, next_i)) = parse_semver_at(raw, start) {
                let prev_ok = start == 0
                    || !bytes[start - 1].is_ascii_alphanumeric()
                    || bytes[start - 1].eq_ignore_ascii_case(&b'v');
                let next_ok = next_i >= bytes.len()
                    || matches!(bytes[next_i], b'-' | b'+' | b' ' | b'\t' | b')' | b',');
                if prev_ok && next_ok {
                    return Some(triple);
                }
            }
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    None
}

fn parse_semver_at(raw: &str, start: usize) -> Option<((u64, u64, u64), usize)> {
    let rest = &raw[start..];
    let (major, len1) = read_u64_prefix(rest)?;
    let rest2 = rest.get(len1..)?.strip_prefix('.')?;
    let (minor, len2) = read_u64_prefix(rest2)?;
    let rest3 = rest2.get(len2..)?.strip_prefix('.')?;
    let (patch, len3) = read_u64_prefix(rest3)?;
    let total = len1 + 1 + len2 + 1 + len3;
    Some(((major, minor, patch), start + total))
}

fn read_u64_prefix(s: &str) -> Option<(u64, usize)> {
    let len = s.bytes().take_while(u8::is_ascii_digit).count();
    if len == 0 {
        return None;
    }
    let val = s[..len].parse::<u64>().ok()?;
    Some((val, len))
}

/// Returns `Some(true)` if `detected >= min`, `Some(false)` if `detected < min`,
/// or `None` if either version cannot be parsed as `MAJOR.MINOR.PATCH`.
#[must_use]
pub fn meets_min_version(detected: &str, min: &str) -> Option<bool> {
    Some(extract_semver(detected)? >= extract_semver(min)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_line_trims_and_truncates() {
        assert_eq!(parse_version_line("   \n\n  "), None);
        assert_eq!(
            parse_version_line("\n  2.1.3 (Claude Code)\nignored second line\n"),
            Some("2.1.3 (Claude Code)".to_string())
        );
        let long = "super-long-agent-version-string-exceeding-limit-cleanly";
        let parsed = parse_version_line(long);
        assert!(parsed.as_ref().is_some_and(|s| s.ends_with('…')));
        assert!(parsed.as_ref().is_some_and(|s| s.chars().count() == 33));
    }

    #[test]
    fn extract_semver_handles_all_agent_formats() {
        assert_eq!(extract_semver("2.1.335 (Claude Code)"), Some((2, 1, 335)));
        assert_eq!(extract_semver("codex-cli 0.173.0"), Some((0, 173, 0)));
        assert_eq!(extract_semver("opencode v2.4.4"), Some((2, 4, 4)));
        assert_eq!(extract_semver("1.94.0"), Some((1, 94, 0)));
        assert_eq!(extract_semver("v2.0.0-rc.1"), Some((2, 0, 0)));
        assert_eq!(extract_semver("dev"), None);
        assert_eq!(extract_semver("v2.0"), None);
    }

    #[test]
    fn meets_min_version_compares_triples() {
        assert_eq!(
            meets_min_version("2.1.335 (Claude Code)", "2.1.0"),
            Some(true)
        );
        assert_eq!(
            meets_min_version("codex-cli 0.149.0", "0.149.0"),
            Some(true)
        );
        assert_eq!(meets_min_version("opencode v1.9.9", "2.0.0"), Some(false));
        assert_eq!(meets_min_version("1.93.4", "1.93.5"), Some(false));
        assert_eq!(meets_min_version("unknown", "1.0.0"), None);
    }

    #[test]
    fn candidate_binaries_cover_all_harnesses() {
        let empty: &[&str] = &[];
        for harness in HarnessId::ALL {
            assert_ne!(candidate_binaries(harness), empty);
        }
    }

    fn info_with(version: Option<&str>, available: bool) -> AgentInfo {
        AgentInfo {
            harness: HarnessId::Codex,
            binary: "codex".into(),
            resolved_path: None,
            version: version.map(str::to_string),
            min_version: "0.149.0",
            verified_version: "0.177.3",
            version_ok: None,
            available,
            session_count_cwd: 0,
            session_count_all: 0,
        }
    }

    #[test]
    fn compat_classifies_against_min_and_verified() {
        assert_eq!(info_with(None, false).compat(), Compat::NotInstalled);
        assert_eq!(info_with(None, true).compat(), Compat::Unknown);
        assert_eq!(
            info_with(Some("codex-cli 0.100.0"), true).compat(),
            Compat::Outdated
        );
        assert_eq!(
            info_with(Some("codex-cli 0.149.0"), true).compat(),
            Compat::Verified
        );
        assert_eq!(
            info_with(Some("codex-cli 0.177.3"), true).compat(),
            Compat::Verified
        );
        assert_eq!(
            info_with(Some("codex-cli 0.178.0"), true).compat(),
            Compat::Untested
        );
        assert_eq!(info_with(Some("dev build"), true).compat(), Compat::Unknown);
    }

    #[test]
    fn short_version_strips_tool_names_and_prefixes() {
        assert_eq!(
            info_with(Some("2.1.346 (Claude Code)"), true)
                .short_version()
                .as_deref(),
            Some("2.1.346")
        );
        assert_eq!(
            info_with(Some("opencode v2.4.4"), true)
                .short_version()
                .as_deref(),
            Some("2.4.4")
        );
        assert_eq!(
            info_with(Some("nightly"), true).short_version().as_deref(),
            Some("nightly")
        );
        assert_eq!(info_with(None, true).short_version(), None);
    }

    #[test]
    fn fast_detection_skips_version_probes() {
        let agents = detect_all_agents_fast(&[], None);
        assert_eq!(agents.len(), HarnessId::ALL.len());
        for (agent, expected_harness) in agents.iter().zip(HarnessId::ALL.iter().copied()) {
            assert_eq!(agent.harness, expected_harness);
            assert_eq!(agent.version, None);
            assert_eq!(agent.version_ok, None);
        }
    }

    #[test]
    fn refresh_agent_counts_preserves_cached_metadata() {
        let mut agents = vec![AgentInfo {
            harness: HarnessId::ClaudeCode,
            binary: "claude".to_string(),
            resolved_path: Some(PathBuf::from("/usr/local/bin/claude")),
            version: Some("2.1.337 (Claude Code)".to_string()),
            min_version: "2.1.0",
            verified_version: "2.1.337",
            version_ok: Some(true),
            available: true,
            session_count_cwd: 4,
            session_count_all: 9,
        }];

        refresh_agent_counts(&mut agents, &[], Some(Path::new("/tmp")));
        assert_eq!(agents[0].session_count_cwd, 0);
        assert_eq!(agents[0].session_count_all, 0);
        assert_eq!(agents[0].version.as_deref(), Some("2.1.337 (Claude Code)"));
        assert_eq!(agents[0].version_ok, Some(true));
        assert!(agents[0].available);
        assert_eq!(
            agents[0].resolved_path.as_deref(),
            Some(Path::new("/usr/local/bin/claude"))
        );
    }
}
