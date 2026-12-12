//! Checks and measures the tail-only session preview on **real** local sessions.
//!
//! ```text
//! # correctness: preview tail == last messages of the full load, for every session
//! cargo run -q --release -p x-code-core --example preview_bench -- check
//!
//! # cost of one session in a fresh process (peak RSS is per process)
//! cargo run -q --release -p x-code-core --example preview_bench -- measure <full|tail> <id-prefix>
//! ```
//!
//! `measure` prints `ms` and the process peak RSS (`VmHWM`, Linux only).

use std::fs;
use std::process::ExitCode;
use std::time::Instant;

use x_code_core::{HandoffPolicy, LocalSession, discover_all};

/// Messages kept by the preview (matches the TUI).
const PREVIEW_MESSAGES: usize = 120;

fn peak_rss_kb() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

fn check(sessions: &[LocalSession], policy: &HandoffPolicy) -> ExitCode {
    let (mut ok, mut mismatched) = (0, 0);
    for s in sessions {
        let Ok(full) = s.load_for_handoff(policy) else {
            continue;
        };
        let Ok(preview) = s.load_preview(policy, PREVIEW_MESSAGES) else {
            println!("{}:{} preview failed", s.harness, s.meta.id);
            mismatched += 1;
            continue;
        };
        let expected = &full.body[full.body.len().saturating_sub(PREVIEW_MESSAGES)..];
        let total_ok = if preview.total_is_estimate {
            // Estimates must stay within 25% of the real count.
            preview.total_messages.abs_diff(full.body.len()) * 4 <= full.body.len()
        } else {
            preview.total_messages == full.body.len()
        };
        if preview.transcript.body == expected && total_ok {
            if preview.total_is_estimate {
                println!(
                    "{}:{} estimated {} for {} messages",
                    s.harness,
                    s.meta.id,
                    preview.total_messages,
                    full.body.len()
                );
            }
            ok += 1;
        } else {
            mismatched += 1;
            println!(
                "{}:{} mismatch: total {} vs {}, tail {} vs {} messages, same content: {}",
                s.harness,
                s.meta.id,
                preview.total_messages,
                full.body.len(),
                preview.transcript.body.len(),
                expected.len(),
                preview.transcript.body == expected
            );
        }
    }
    println!("{ok} sessions match, {mismatched} differ");
    if mismatched == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn measure(
    sessions: &[LocalSession],
    policy: &HandoffPolicy,
    mode: &str,
    prefix: &str,
) -> ExitCode {
    let Some(s) = sessions.iter().find(|s| s.meta.id.starts_with(prefix)) else {
        eprintln!("no session with id prefix {prefix}");
        return ExitCode::FAILURE;
    };
    let base = peak_rss_kb();
    let t = Instant::now();
    let messages = if mode == "full" {
        s.load_for_handoff(policy).map(|t| t.body.len())
    } else {
        s.load_preview(policy, PREVIEW_MESSAGES)
            .map(|p| p.transcript.body.len())
    };
    let ms = t.elapsed().as_millis();
    let peak_mb = peak_rss_kb().saturating_sub(base) / 1024;
    match messages {
        Ok(n) => {
            println!("{mode}: {ms} ms, +{peak_mb} MB peak, {n} messages");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{mode}: failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let policy = HandoffPolicy::default();
    let sessions = discover_all();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["check"] => check(&sessions, &policy),
        ["measure", mode @ ("full" | "tail"), prefix] => measure(&sessions, &policy, mode, prefix),
        _ => {
            eprintln!("usage: preview_bench check | measure <full|tail> <id-prefix>");
            ExitCode::FAILURE
        }
    }
}
