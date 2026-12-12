#!/usr/bin/env python3
"""Run the local real-session compatibility test and file GitHub issues on failure.

Runs `cargo run -p x-code-core --example compat_local`, which parses and
round-trips the newest sessions of every agent on this machine. For every
agent with failures, opens (or updates) one issue labelled `agent-compat`.

Issues only contain: agent, agent versions seen in session files, short
session ids, failing stage and error *kind*. No session content, no paths:
the repository is public. Full error details are printed locally.

Usage:
    scripts/compat_local.py              # test + open issues on failure
    scripts/compat_local.py --dry-run    # test only, print what would be filed
    scripts/compat_local.py --limit 50   # sample size per agent (default 20)
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LABELS = ["agent-compat", "compat-break", "local-test"]


def gh(*args: str) -> str:
    out = subprocess.run(["gh", *args], text=True, capture_output=True, cwd=ROOT)
    if out.returncode != 0:
        raise RuntimeError(f"gh {' '.join(args)} failed: {out.stderr.strip()}")
    return out.stdout


def body_for(entry: dict) -> str:
    versions = ", ".join(f"`{v}` ×{n}" for v, n in sorted(entry["session_versions"].items())) or "(unknown)"
    rows = "\n".join(
        f"| `{f['session']}` | {f['stage']} | `{f['kind']}` |" for f in entry["failures"][:50]
    )
    return (
        f"The local real-session test failed for **{entry['variant']}** "
        f"({len(entry['failures'])}/{entry['tested']} sessions).\n\n"
        f"- Current `verified_version`: `{entry['verified_version']}`\n"
        f"- Agent versions recorded in the tested sessions: {versions}\n\n"
        f"| Session | Stage | Error kind |\n|---|---|---|\n{rows}\n\n"
        "Re-run locally to see full error details (they are never uploaded):\n\n"
        "```sh\ncargo run -q -p x-code-core --example compat_local -- --limit 20\n```\n\n"
        f"<!-- compat-local:{entry['variant']} -->"
    )


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--dry-run", action="store_true", help="do not touch GitHub")
    ap.add_argument("--limit", type=int, default=20)
    args = ap.parse_args()

    proc = subprocess.run(
        ["cargo", "run", "-q", "-p", "x-code-core", "--example", "compat_local", "--", "--limit", str(args.limit)],
        cwd=ROOT, text=True, stdout=subprocess.PIPE,
    )
    try:
        report = json.loads(proc.stdout)
    except json.JSONDecodeError:
        print("compat_local did not produce a JSON report (build failed?)", file=sys.stderr)
        return 2

    failing = [e for e in report if e["failures"]]
    if not failing:
        print("All agents passed.")
        return 0

    if not args.dry_run:
        for name, color in zip(LABELS, ["1d76db", "d93f0b", "5319e7"]):
            subprocess.run(["gh", "label", "create", name, "--color", color, "--force"],
                           cwd=ROOT, capture_output=True)
        open_issues = json.loads(gh("issue", "list", "--label", "local-test", "--state", "open",
                                    "--limit", "100", "--json", "number,body"))

    for entry in failing:
        title = f"compat(local): {entry['variant']} fails on real sessions"
        body = body_for(entry)
        if args.dry_run:
            print(f"--- would file: {title}\n{body}\n")
            continue
        marker = f"compat-local:{entry['variant']} -->"
        existing = next((i for i in open_issues if marker in (i.get("body") or "")), None)
        if existing:
            gh("issue", "edit", str(existing["number"]), "--body", body)
            gh("issue", "comment", str(existing["number"]), "--body", "Local test re-run still fails; the table in the description has been updated.")
            print(f"updated issue #{existing['number']}: {title}")
        else:
            url = gh("issue", "create", "--title", title, "--label", ",".join(LABELS), "--body", body).strip()
            print(f"opened {url}")
    return 1


if __name__ == "__main__":
    sys.exit(main())
