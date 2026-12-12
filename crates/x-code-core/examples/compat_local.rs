//! Local compatibility smoke test against **real** sessions on this machine.
//!
//! For the newest `--limit` sessions of every harness:
//! 1. load + parse into canonical IR (`load_common`); sessions with no
//!    messages are skipped (agents create files before the first prompt), but
//!    a sample where *every* session parses empty counts as a failure;
//! 2. round-trip IR → native text → IR with the same codec and make sure no
//!    text / tool blocks are lost.
//!
//! Prints a JSON report on stdout. Error details stay local; the report only
//! carries an error *kind* in `kind` so it is safe to paste into a public issue.
//!
//! ```text
//! cargo run -q -p x-code-core --example compat_local -- [--limit N]
//! ```

use std::collections::BTreeMap;
use std::process::ExitCode;

use serde_json::{Value, json};
use x_code_core::harness::antigravity::Antigravity;
use x_code_core::harness::claude_code::ClaudeCode;
use x_code_core::harness::codex::Codex;
use x_code_core::harness::command_code::CommandCode;
use x_code_core::harness::opencode::OpenCode;
use x_code_core::{
    Block, Common, Error, FromCommon, HarnessId, LocalSession, TextParser, TextSerializer,
    ToCommon, Transcript, discover_all,
};

const DEFAULT_LIMIT: usize = 20;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Tally {
    messages: usize,
    text: usize,
    thinking: usize,
    tool_use: usize,
    tool_result: usize,
    image: usize,
}

impl Tally {
    fn of(t: &Transcript<Common>) -> Self {
        let mut out = Self {
            messages: t.body.len(),
            ..Self::default()
        };
        for block in t.body.iter().flat_map(|m| &m.content) {
            match block {
                Block::Text { .. } => out.text += 1,
                Block::Thinking { .. } => out.thinking += 1,
                Block::ToolUse { .. } => out.tool_use += 1,
                Block::ToolResult { .. } => out.tool_result += 1,
                Block::Image { .. } => out.image += 1,
            }
        }
        out
    }

    /// Names of block kinds whose count dropped from `self` to `after`.
    fn lost(self, after: Self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if after.text < self.text {
            out.push("text");
        }
        if after.tool_use < self.tool_use {
            out.push("tool_use");
        }
        if after.tool_result < self.tool_result {
            out.push("tool_result");
        }
        if after.image < self.image {
            out.push("image");
        }
        out
    }
}

const fn error_kind(e: &Error) -> &'static str {
    match e {
        Error::Io { .. } => "io",
        Error::Parse { .. } => "parse",
        Error::Serialize { .. } => "serialize",
        Error::Sqlite { .. } => "sqlite",
        Error::ExternalCommand { .. } => "external_command",
        Error::NotFound(_) => "not_found",
        Error::AmbiguousPrefix { .. } => "ambiguous_prefix",
        Error::UnknownHarness(_) => "unknown_harness",
        Error::InvalidInput(_) => "invalid_input",
    }
}

fn roundtrip_with<H>(t: &Transcript<Common>) -> x_code_core::Result<Transcript<Common>>
where
    H: FromCommon + TextSerializer + TextParser + ToCommon,
{
    let native = H::from_common(t)?;
    let text = H::to_text(&native)?;
    let reparsed = H::from_text(&text)?;
    H::to_common(&reparsed)
}

fn roundtrip(
    harness: HarnessId,
    t: &Transcript<Common>,
) -> x_code_core::Result<Transcript<Common>> {
    match harness {
        HarnessId::ClaudeCode => roundtrip_with::<ClaudeCode>(t),
        HarnessId::Codex => roundtrip_with::<Codex>(t),
        HarnessId::OpenCode => roundtrip_with::<OpenCode>(t),
        HarnessId::CommandCode => roundtrip_with::<CommandCode>(t),
        HarnessId::Antigravity => roundtrip_with::<Antigravity>(t),
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(12).collect()
}

enum Outcome {
    Ok,
    Empty,
    Failed(Value),
}

fn check(session: &LocalSession, versions: &mut BTreeMap<String, usize>) -> Outcome {
    let id = short_id(&session.meta.id);
    let fail = |stage: &str, kind: &str, detail: String| {
        eprintln!("  ✗ {} {id} [{stage}/{kind}] {detail}", session.harness);
        Outcome::Failed(json!({ "session": id, "stage": stage, "kind": kind }))
    };

    let loaded = match session.load_common() {
        Ok(t) => t,
        Err(e) => return fail("load", error_kind(&e), e.to_string()),
    };
    if let Some(v) = loaded.meta.cli_version.as_deref().filter(|v| !v.is_empty()) {
        *versions.entry(v.to_string()).or_default() += 1;
    }
    let before = Tally::of(&loaded);
    if before.messages == 0 {
        return Outcome::Empty;
    }

    let after = match roundtrip(session.harness, &loaded) {
        Ok(t) => Tally::of(&t),
        Err(e) => return fail("roundtrip", error_kind(&e), e.to_string()),
    };
    let lost = before.lost(after);
    if !lost.is_empty() {
        return fail(
            "roundtrip",
            "lost_blocks",
            format!("lost {} ({before:?} -> {after:?})", lost.join(", ")),
        );
    }
    Outcome::Ok
}

fn main() -> ExitCode {
    let mut limit = DEFAULT_LIMIT;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--limit" | "-n" => {
                let Some(n) = args.next().and_then(|v| v.parse().ok()) else {
                    eprintln!("--limit needs a number");
                    return ExitCode::from(2);
                };
                limit = n;
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let sessions = discover_all();
    let mut report = Vec::new();
    let mut any_failure = false;

    for harness in HarnessId::ALL {
        let mut sample: Vec<&LocalSession> =
            sessions.iter().filter(|s| s.harness == harness).collect();
        sample.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        sample.truncate(limit);

        let mut versions = BTreeMap::new();
        let (mut ok, mut empty, mut failures) = (0_usize, 0_usize, Vec::<Value>::new());
        for s in &sample {
            match check(s, &mut versions) {
                Outcome::Ok => ok += 1,
                Outcome::Empty => empty += 1,
                Outcome::Failed(v) => failures.push(v),
            }
        }
        if !sample.is_empty() && empty == sample.len() {
            eprintln!("  ✗ {harness}: every sampled session parsed to 0 messages");
            failures.push(json!({ "session": "*", "stage": "load", "kind": "all_empty" }));
        }
        any_failure |= !failures.is_empty();
        eprintln!(
            "{harness}: {ok} ok, {empty} empty (skipped), {} failed of {}",
            failures.len(),
            sample.len()
        );

        report.push(json!({
            "harness": harness.as_str(),
            "variant": format!("{harness:?}"),
            "verified_version": harness.verified_version(),
            "session_versions": versions,
            "tested": sample.len(),
            "ok": ok,
            "empty": empty,
            "failures": failures,
        }));
    }

    match serde_json::to_string_pretty(&report) {
        Ok(s) => println!("{s}"),
        Err(e) => {
            eprintln!("failed to render report: {e}");
            return ExitCode::FAILURE;
        }
    }
    if any_failure {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
