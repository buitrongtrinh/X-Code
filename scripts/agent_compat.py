#!/usr/bin/env python3
"""Upstream compatibility watcher for the coding agents X-Code supports.

For every agent whose latest upstream release is newer than its
`verified_version` in `crates/x-code-core/src/harness/mod.rs`, run cheap,
credential-free checks:

* CLI surface: install old + new release from npm into a sandbox and make sure
  every flag/subcommand X-Code relies on still appears in `--help`.
* Storage schema (open-source agents): compare git blob SHAs of the upstream
  files that define the on-disk session format between the two release tags.
* Changelog (closed-source agents): scan release notes between the two
  versions for storage / session-format keywords.

PASS  -> bump `verified_version` (one combined auto-merge PR per run).
FAIL  -> open (or update) one GitHub issue per agent for manual review.

Usage:
    scripts/agent_compat.py                 # report only (no git / GitHub writes)
    scripts/agent_compat.py --apply         # bump mod.rs locally on PASS
    scripts/agent_compat.py --apply --github  # CI mode: push PR + open issues

Stdlib only; needs `npm` for CLI checks and `gh` + `git` for --github.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MOD_RS = ROOT / "crates/x-code-core/src/harness/mod.rs"

LABEL = "agent-compat"
BUMP_BRANCH = "compat/auto-bump"
HTTP_TIMEOUT = 30
HELP_TIMEOUT = 90

# --------------------------------------------------------------------------
# Agent registry. Keep `help_requires` in sync with the flags X-Code passes:
#   resume_command()  -> crates/x-code-core/src/local.rs
#   inject_*()        -> crates/x-code-cli/src/hook.rs
# --------------------------------------------------------------------------
AGENTS: dict[str, dict] = {
    "ClaudeCode": {
        "name": "Claude Code",
        "npm": "@anthropic-ai/claude-code",
        "bin": "claude",
        "help_requires": ["--resume", "--settings"],
        "changelog": {
            "kind": "markdown_h2",
            "url": "https://raw.githubusercontent.com/anthropics/claude-code/main/CHANGELOG.md",
        },
    },
    "Codex": {
        "name": "Codex CLI",
        "npm": "@openai/codex",
        "bin": "codex",
        "help_requires": ["resume"],
        "schema": {
            "repo": "openai/codex",
            "tag": "rust-v{v}",
            # Tables X-Code reads/writes in state_5.sqlite (see harness/codex.rs).
            "tables": ["threads"],
            "files": [
                # Only types that end up in rollout JSONL; `Op`, config, etc. are ignored.
                (r"^codex-rs/(protocol|rollout)/src/(?!.*_tests?\.rs$).*\.rs$", "shape", {"types": [
                    "RolloutItem", "RolloutLine", "SessionMeta", "SessionMetaLine",
                    "TurnContextItem", "CompactedItem", "EventMsg", "UserMessageEvent",
                    "AgentMessageEvent", "AgentReasoningEvent", "ExecCommandEndEvent",
                    "ResponseItem", "ContentItem", "ReasoningItemContent",
                    "ReasoningItemReasoningSummary", "FunctionCallOutputPayload",
                    "FunctionCallOutputBody", "FunctionCallOutputContentItem",
                    "SessionIndexEntry",
                ]}),
                (r"^codex-rs/state/migrations/", "migration"),
            ],
        },
    },
    "OpenCode": {
        "name": "OpenCode",
        "npm": "@opencode/cli",
        "bin": "opencode",
        "help_requires": ["--session", "--standalone"],
        "schema": {
            "repo": "anomalyco/opencode",
            "tag": "v{v}",
            # Tables X-Code reads/writes in opencode.db (see harness/opencode.rs).
            "tables": ["session", "session_v2", "message", "part", "project",
                       "session_message", "session_part"],
            "files": [
                (r"^packages/core/src/database/schema\.sql\.ts$", "shape"),
                (r"^packages/core/src/session/(message|schema)\.ts$", "shape"),
                (r"^packages/core/src/database/migration/\d", "migration"),
            ],
        },
    },
    "CommandCode": {
        "name": "Command Code",
        "npm": "command-code",
        "bin": "cmd",
        "help_requires": ["--session", "--mod"],
    },
    "Antigravity": {
        "name": "Antigravity CLI",
        "latest": "antigravity_changelog",
        "changelog": {
            "kind": "antigravity_cli",
            "url": "https://antigravity.google/docs/changelog.md",
        },
    },
}

# Release-note phrases that hint at on-disk session format changes.
# Deliberately narrow: hook/settings churn is constant and rarely matters.
CHANGELOG_KEYWORDS = re.compile(
    r"transcripts?\b|\.jsonl\b|protobuf|\.pb\b|sqlite|migrat|"
    r"session (files?|storage|format|ids?)\b|conversation (files?|storage|format|database)\b|"
    r"storage (format|location)|(?<![\w-])--resume\b|(?<![\w-])--settings\b",
    re.IGNORECASE,
)


# --------------------------------------------------------------------------
# helpers
# --------------------------------------------------------------------------
def log(msg: str) -> None:
    print(msg, file=sys.stderr, flush=True)


def semver(v: str) -> tuple[int, int, int]:
    m = re.search(r"(\d+)\.(\d+)\.(\d+)", v)
    if not m:
        raise ValueError(f"not a semver: {v!r}")
    return int(m[1]), int(m[2]), int(m[3])


def http_get(url: str, *, accept: str | None = None) -> str:
    headers = {"User-Agent": "x-code-agent-compat"}
    if accept:
        headers["Accept"] = accept
    token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN")
    if token and url.startswith("https://api.github.com/"):
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(req, timeout=HTTP_TIMEOUT) as resp:
        return resp.read().decode("utf-8", errors="replace")


def run(cmd: list[str], **kw) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, text=True, capture_output=True, **kw)


def read_verified_versions() -> dict[str, str]:
    src = MOD_RS.read_text()
    block = re.search(r"fn verified_version\(self\).*?\n    \}", src, re.S)
    if not block:
        raise SystemExit("cannot find verified_version() in mod.rs")
    return dict(re.findall(r'Self::(\w+) => "([^"]+)"', block[0]))


def write_verified_versions(bumps: dict[str, str]) -> None:
    src = MOD_RS.read_text()
    block = re.search(r"fn verified_version\(self\).*?\n    \}", src, re.S)
    assert block
    new_block = block[0]
    for variant, ver in bumps.items():
        new_block = re.sub(
            rf'(Self::{variant} => ")[^"]+(")', rf"\g<1>{ver}\g<2>", new_block
        )
    MOD_RS.write_text(src[: block.start()] + new_block + src[block.end() :])


# --------------------------------------------------------------------------
# upstream lookups
# --------------------------------------------------------------------------
def npm_latest(pkg: str) -> str:
    return json.loads(http_get(f"https://registry.npmjs.org/{pkg}/latest"))["version"]


def antigravity_cli_versions(text: str) -> list[tuple[str, str]]:
    """Returns [(version, notes)] for the `## Antigravity CLI` section, newest first."""
    m = re.search(r"^## Antigravity CLI\s*$(.*?)(?=^## |\Z)", text, re.S | re.M)
    if not m:
        return []
    parts = re.split(r"^### \[v(\d+\.\d+\.\d+)\]", m[1], flags=re.M)
    return [(parts[i], parts[i + 1]) for i in range(1, len(parts) - 1, 2)]


def markdown_h2_versions(text: str) -> list[tuple[str, str]]:
    parts = re.split(r"^## (\d+\.\d+\.\d+)\s*$", text, flags=re.M)
    return [(parts[i], parts[i + 1]) for i in range(1, len(parts) - 1, 2)]


def latest_version(variant: str, cfg: dict) -> str:
    if cfg.get("latest") == "antigravity_changelog":
        entries = antigravity_cli_versions(http_get(cfg["changelog"]["url"]))
        if not entries:
            raise RuntimeError("Antigravity CLI section not found in changelog")
        return max((v for v, _ in entries), key=semver)
    return npm_latest(cfg["npm"])


# --------------------------------------------------------------------------
# checks
# --------------------------------------------------------------------------
@dataclass
class Result:
    variant: str
    name: str
    verified: str
    latest: str
    failures: list[str] = field(default_factory=list)
    notes: list[str] = field(default_factory=list)

    @property
    def ok(self) -> bool:
        return not self.failures


def npm_help(pkg: str, version: str, binary: str, sandbox: Path) -> str:
    prefix = sandbox / f"{binary}-{version}"
    home = sandbox / "home"
    home.mkdir(exist_ok=True)
    env = {
        **os.environ,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "DISABLE_AUTOUPDATER": "1",
        "NO_UPDATE_NOTIFIER": "1",
        "CI": "1",
    }
    inst = run(
        ["npm", "install", "--prefix", str(prefix), "--no-audit", "--no-fund",
         "--loglevel=error", f"{pkg}@{version}"],
        env=env, timeout=600,
    )
    if inst.returncode != 0:
        raise RuntimeError(f"npm install {pkg}@{version} failed: {inst.stderr[-800:]}")
    exe = prefix / "node_modules/.bin" / binary
    out = run([str(exe), "--help"], env=env, timeout=HELP_TIMEOUT,
              stdin=subprocess.DEVNULL, cwd=str(home))
    text = (out.stdout or "") + (out.stderr or "")
    if not text.strip():
        raise RuntimeError(f"`{binary} --help` printed nothing (exit {out.returncode})")
    return text


def flag_present(help_text: str, flag: str) -> bool:
    if flag.startswith("-"):
        return re.search(rf"(?<![\w-]){re.escape(flag)}(?![\w-])", help_text) is not None
    # bare subcommand: must appear as the first word of a help line
    return re.search(rf"^\s+{re.escape(flag)}\b", help_text, re.M) is not None


def check_cli(res: Result, cfg: dict, sandbox: Path) -> None:
    if "npm" not in cfg:
        res.notes.append("CLI surface: no npm distribution, `--help` check skipped.")
        return
    if not shutil.which("npm"):
        res.failures.append("CLI surface: `npm` is not available to install the agent.")
        return
    try:
        new_help = npm_help(cfg["npm"], res.latest, cfg["bin"], sandbox)
    except Exception as e:  # noqa: BLE001
        res.failures.append(f"CLI surface: could not run `{cfg['bin']} --help` for {res.latest}: {e}")
        return
    missing = [f for f in cfg["help_requires"] if not flag_present(new_help, f)]
    if missing:
        res.failures.append(
            f"CLI surface: `{cfg['bin']} --help` in {res.latest} no longer lists {', '.join(f'`{m}`' for m in missing)}."
        )
    else:
        res.notes.append(
            f"CLI surface: still lists {', '.join(f'`{f}`' for f in cfg['help_requires'])}."
        )


def github_tree(repo: str, ref: str) -> dict[str, str]:
    data = json.loads(http_get(f"https://api.github.com/repos/{repo}/git/trees/{ref}?recursive=1"))
    if data.get("truncated"):
        raise RuntimeError(f"tree of {repo}@{ref} truncated by GitHub API")
    return {e["path"]: e["sha"] for e in data.get("tree", []) if e["type"] == "blob"}


def raw_file(repo: str, ref: str, path: str) -> str:
    try:
        return http_get(f"https://raw.githubusercontent.com/{repo}/{ref}/{path}")
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return ""
        raise


_COMMENT = re.compile(r"//.*$")


def _norm(line: str) -> str:
    return re.sub(r"\s+", " ", _COMMENT.sub("", line)).strip()


def rust_shape(src: str, types: list[str] | None = None) -> set[str]:
    """Normalized lines of every struct/enum definition (+ its attributes).

    Function bodies are ignored, so refactors don't trip the check, while any
    new/removed/renamed variant, field or `#[serde(...)]` attribute does.
    """
    out: set[str] = set()
    lines = src.splitlines()
    i = 0
    pending_attrs: list[str] = []
    while i < len(lines):
        line = _norm(lines[i])
        if line.startswith("#["):
            pending_attrs.append(line)
            i += 1
            continue
        m = re.match(r"(?:pub(?:\([^)]*\))? )?(enum|struct) (\w+)", line)
        if not m:
            if line:
                pending_attrs = []
            i += 1
            continue
        name = f"{m[1]} {m[2]}"
        keep = types is None or m[2] in types
        if keep:
            out.update(f"{name} | {a}" for a in pending_attrs)
        pending_attrs = []
        depth = line.count("{") - line.count("}")
        if keep:
            out.add(f"{name} | {line}")
        i += 1
        while depth > 0 and i < len(lines):
            body = _norm(lines[i])
            depth += body.count("{") - body.count("}")
            if keep and body and not body.startswith("///"):
                out.add(f"{name} | {body}")
            i += 1
    return out


def ts_shape(src: str) -> set[str]:
    """Object keys, table names and string literals: a rough TS schema fingerprint."""
    out: set[str] = set()
    for raw in src.splitlines():
        line = _norm(raw)
        if not line or line.startswith(("import ", "*", "/*")):
            continue
        if re.match(r"^[\w\"']+\??\s*:", line) or re.search(r"(Table|z\.(object|literal|enum|union|discriminatedUnion))\(", line):
            out.add(line)
    return out


def migration_hits(src: str, tables: list[str]) -> list[str]:
    names = "|".join(re.escape(t) for t in tables)
    pat = re.compile(
        rf"\b(CREATE|ALTER|DROP)\s+TABLE\s+(IF\s+(NOT\s+)?EXISTS\s+)?[`\"']?({names})[`\"']?(?![\w])[^;`]*",
        re.IGNORECASE,
    )
    return [re.sub(r"\s+", " ", m[0]).strip()[:200] for m in pat.finditer(src)]


def check_schema(res: Result, cfg: dict) -> None:
    sc = cfg.get("schema")
    if not sc:
        return
    repo = sc["repo"]
    old_tag, new_tag = sc["tag"].format(v=res.verified), sc["tag"].format(v=res.latest)
    compare = f"https://github.com/{repo}/compare/{old_tag}...{new_tag}"
    try:
        old, new = github_tree(repo, old_tag), github_tree(repo, new_tag)
    except Exception as e:  # noqa: BLE001
        res.failures.append(f"Schema: could not fetch the source tree of {repo} ({old_tag} / {new_tag}): {e}")
        return

    rules = [(re.compile(rule[0]), rule[1], rule[2] if len(rule) > 2 else {}) for rule in sc["files"]]
    watched: dict[str, tuple[str, dict]] = {}
    for path in sorted({*old, *new}):
        for rx, mode, opts in rules:
            if rx.search(path):
                watched[path] = (mode, opts)
                break
    if not watched:
        res.failures.append("Schema: no watched schema files found; update `files` in scripts/agent_compat.py.")
        return

    problems: list[str] = []
    benign: list[str] = []
    for path, (mode, opts) in watched.items():
        if old.get(path) == new.get(path):
            continue
        try:
            before = raw_file(repo, old_tag, path) if path in old else ""
            after = raw_file(repo, new_tag, path) if path in new else ""
        except Exception as e:  # noqa: BLE001
            problems.append(f"  - `{path}`: download failed ({e})")
            continue
        if mode == "migration":
            hits = migration_hits(after, sc["tables"]) if path not in old or before != after else []
            if path not in new:
                problems.append(f"  - `{path}`: migration removed")
            elif hits:
                problems.append(f"  - `{path}`: " + "; ".join(f"`{h}`" for h in hits[:5]))
            else:
                benign.append(path)
            continue
        if path.endswith(".rs"):
            a, b = rust_shape(before, opts.get("types")), rust_shape(after, opts.get("types"))
        else:
            a, b = ts_shape(before), ts_shape(after)
        added, removed = sorted(b - a), sorted(a - b)
        if not added and not removed:
            benign.append(path)
            continue
        detail = [f"    + {x[:160]}" for x in added[:12]] + [f"    - {x[:160]}" for x in removed[:12]]
        more = len(added) + len(removed) - len(detail)
        if more > 0:
            detail.append(f"    … and {more} more lines")
        problems.append(f"  - `{path}` (+{len(added)} / -{len(removed)} definition lines):\n```diff\n" + "\n".join(detail) + "\n```")

    if problems:
        res.failures.append(
            f"Schema: {len(problems)} format-defining file(s) changed ([compare]({compare})):\n" + "\n".join(problems)
        )
    else:
        suffix = f"; {len(benign)} file(s) edited without data-definition changes" if benign else ""
        res.notes.append(f"Schema: {len(watched)} watched file(s), no data-definition changes{suffix} ([compare]({compare})).")


# Lines about other surfaces / pure UI that never touch on-disk sessions.
CHANGELOG_IGNORE = re.compile(
    r"^\[(VSCode|JetBrains|Claude Code on the web|Desktop)\]|^Remote Control:|^Self-hosted runner:|"
    r"transcript (view|search|mode)|fullscreen transcript|/feedback",
    re.IGNORECASE,
)


def check_changelog(res: Result, cfg: dict) -> None:
    cl = cfg.get("changelog")
    if not cl:
        return
    try:
        text = http_get(cl["url"])
    except Exception as e:  # noqa: BLE001
        res.failures.append(f"Changelog: could not download {cl['url']}: {e}")
        return
    entries = antigravity_cli_versions(text) if cl["kind"] == "antigravity_cli" else markdown_h2_versions(text)
    lo, hi = semver(res.verified), semver(res.latest)
    span = [(v, body) for v, body in entries if lo < semver(v) <= hi]
    hits = []
    for v, body in span:
        for line in body.splitlines():
            text_line = line.strip().lstrip("-* ").strip()
            if CHANGELOG_KEYWORDS.search(text_line) and not CHANGELOG_IGNORE.search(text_line):
                hits.append(f"  - **{v}**: {text_line[:240]}")
    if hits:
        res.failures.append(
            f"Changelog: {len(hits)} line(s) mentioning sessions/storage across {len(span)} release(s) ({cl['url']}):\n" + "\n".join(hits[:40])
        )
    else:
        res.notes.append(f"Changelog: {len(span)} new release(s), none mention the session/storage format.")


# --------------------------------------------------------------------------
# GitHub side effects
# --------------------------------------------------------------------------
def gh(*args: str, check: bool = True) -> str:
    out = run(["gh", *args])
    if check and out.returncode != 0:
        raise RuntimeError(f"gh {' '.join(args)} failed: {out.stderr.strip()}")
    return out.stdout


def git(*args: str) -> str:
    out = run(["git", *args], cwd=ROOT)
    if out.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed: {out.stderr.strip()}")
    return out.stdout


def ensure_labels() -> None:
    for name, color, desc in [
        (LABEL, "1d76db", "Automated coding-agent compatibility tracking"),
        ("compat-break", "d93f0b", "Upstream agent change may break X-Code codecs"),
    ]:
        gh("label", "create", name, "--color", color, "--description", desc, "--force", check=False)


def issue_body(r: Result) -> str:
    fails = "\n".join(f"- {f}" for f in r.failures)
    notes = "\n".join(f"- {n}" for n in r.notes) or "- (none)"
    return (
        f"`{r.name}` released **{r.latest}**; X-Code is only verified up to **{r.verified}**.\n\n"
        f"### Needs review\n{fails}\n\n### Passed\n{notes}\n\n"
        f"After fixing the codec (if needed), bump `verified_version` for `{r.variant}` in "
        f"`crates/x-code-core/src/harness/mod.rs` to `{r.latest}` and close this issue.\n\n"
        f"<!-- agent-compat:{r.variant}:{r.latest} -->"
    )


def file_issue(r: Result) -> None:
    marker = f"agent-compat:{r.variant}:"
    issues = json.loads(gh("issue", "list", "--label", LABEL, "--state", "open",
                           "--limit", "100", "--json", "number,body"))
    existing = next((i for i in issues if marker in (i.get("body") or "")), None)
    title = f"compat: {r.name} {r.latest} needs review"
    if existing is None:
        gh("issue", "create", "--title", title, "--label", f"{LABEL},compat-break", "--body", issue_body(r))
        log(f"  -> opened issue: {title}")
    elif f"{marker}{r.latest} -->" in existing["body"]:
        log(f"  -> issue #{existing['number']} already tracks {r.latest}")
    else:
        gh("issue", "edit", str(existing["number"]), "--title", title, "--body", issue_body(r))
        gh("issue", "comment", str(existing["number"]), "--body", f"Upstream moved to **{r.latest}**; the issue description has been updated.")
        log(f"  -> updated issue #{existing['number']} to {r.latest}")


def open_bump_pr(passed: list[Result]) -> None:
    git("config", "user.name", "x-code-compat-bot")
    git("config", "user.email", "41898282+github-actions[bot]@users.noreply.github.com")
    git("checkout", "-B", BUMP_BRANCH)
    git("add", str(MOD_RS.relative_to(ROOT)))
    summary = ", ".join(f"{r.name} {r.verified} → {r.latest}" for r in passed)
    git("commit", "-m", f"chore(compat): bump verified agent versions\n\n{summary}")
    git("push", "--force", "origin", BUMP_BRANCH)

    body = "Opened automatically by `.github/workflows/agent-compat.yml`. This PR only changes `verified_version`.\n\n"
    for r in passed:
        body += f"### {r.name}: {r.verified} → {r.latest}\n" + "\n".join(f"- {n}" for n in r.notes) + "\n\n"
    prs = json.loads(gh("pr", "list", "--head", BUMP_BRANCH, "--state", "open", "--json", "number"))
    title = "chore(compat): bump verified agent versions"
    if prs:
        num = str(prs[0]["number"])
        gh("pr", "edit", num, "--title", title, "--body", body)
    else:
        gh("pr", "create", "--base", "main", "--head", BUMP_BRANCH, "--title", title,
           "--label", LABEL, "--body", body)
        num = str(json.loads(gh("pr", "list", "--head", BUMP_BRANCH, "--state", "open", "--json", "number"))[0]["number"])
    merged = run(["gh", "pr", "merge", num, "--auto", "--squash", "--delete-branch"])
    if merged.returncode != 0:
        log(f"  -> PR #{num} opened, but auto-merge not enabled: {merged.stderr.strip()}")
    else:
        log(f"  -> PR #{num} set to auto-merge")


# --------------------------------------------------------------------------
def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--apply", action="store_true", help="bump verified_version in mod.rs for PASS agents")
    ap.add_argument("--github", action="store_true", help="push PR / open issues (implies --apply)")
    ap.add_argument("--only", action="append", help="limit to these enum variants (e.g. Codex)")
    ap.add_argument("--json", action="store_true", help="print machine-readable results to stdout")
    args = ap.parse_args()
    if args.github:
        args.apply = True

    verified = read_verified_versions()
    results: list[Result] = []
    with tempfile.TemporaryDirectory(prefix="agent-compat-") as tmp:
        sandbox = Path(tmp)
        for variant, cfg in AGENTS.items():
            if args.only and variant not in args.only:
                continue
            cur = verified.get(variant)
            if not cur:
                log(f"[{variant}] missing in verified_version(); skipped")
                continue
            try:
                latest = latest_version(variant, cfg)
            except Exception as e:  # noqa: BLE001
                log(f"[{variant}] cannot resolve latest version: {e}")
                r = Result(variant, cfg["name"], cur, "?", failures=[f"Could not resolve the latest version: {e}"])
                results.append(r)
                continue
            if semver(latest) <= semver(cur):
                log(f"[{variant}] up to date ({cur}, upstream {latest})")
                continue
            log(f"[{variant}] {cur} -> {latest}: checking…")
            r = Result(variant, cfg["name"], cur, latest)
            check_cli(r, cfg, sandbox)
            check_schema(r, cfg)
            check_changelog(r, cfg)
            log(f"[{variant}] {'PASS' if r.ok else 'NEEDS REVIEW'}")
            for line in r.failures:
                log("  ✗ " + line.replace("\n", "\n    "))
            for line in r.notes:
                log("  ✓ " + line)
            results.append(r)

    passed = [r for r in results if r.ok]
    failed = [r for r in results if not r.ok and r.latest != "?"]

    if args.json:
        print(json.dumps([r.__dict__ | {"ok": r.ok} for r in results], ensure_ascii=False, indent=2))

    if args.apply and passed:
        write_verified_versions({r.variant: r.latest for r in passed})
        log(f"bumped mod.rs: {', '.join(f'{r.variant}={r.latest}' for r in passed)}")

    if args.github:
        ensure_labels()
        for r in failed:
            file_issue(r)
        if passed:
            open_bump_pr(passed)

    return 0


if __name__ == "__main__":
    sys.exit(main())
