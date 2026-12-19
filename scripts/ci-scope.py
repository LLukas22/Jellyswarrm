#!/usr/bin/env python3
"""Decide which CI jobs a pull request push needs (used by the `changes` job of ci.yml).

Outputs (to $GITHUB_OUTPUT, or stdout when run by hand):
  rust=true|false  the Rust checks and the Docker integration test
  web=true|false   the build of the web client with patches/jellyfin-web/ applied

What is compared:
  - by default, the whole pull request: the merge base with main .. the PR head;
  - on a new push to a PR, only what changed since the previous head, but only if that
    commit already had every check green (success, or skipped because that was not needed
    either), it is an ancestor of the new head and the new head contains main. So a commit
    is only skipped for a part that an earlier green run of the same PR already covered.
When in doubt (manual run, force push, previous run red or cancelled, any error) everything runs.

`rust` stays false only if every changed file is web client patches, documentation, or a
version bump in Cargo.toml / Cargo.lock (the version of the workspace crates and nothing else).
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tomllib

# Check runs that must be green on the previous head to compare against it.
GATED_CHECKS = (
    "Checks (fmt, clippy, tests)",
    "Docker integration test",
    "Web client patches (build)",
)

WEB_FILES = ("Dockerfile", "ui", "scripts/check-ui-patches.sh", "scripts/build-ui.sh")  # ui = the submodule
NOT_RUST_PREFIXES = ("patches/jellyfin-web/", "docs/")
NOT_RUST_FILES = ("LICENSE", "scripts/check-ui-patches.sh")
VERSION_FILES = ("Cargo.toml", "Cargo.lock")


def is_web(path: str) -> bool:
    return path.startswith("patches/") or path in WEB_FILES


def is_rust_neutral(path: str) -> bool:
    return (path.endswith(".md") or path in NOT_RUST_FILES
            or any(path.startswith(p) for p in NOT_RUST_PREFIXES))


def strip_workspace_versions_toml(text: str) -> dict:
    data = tomllib.loads(text)
    data.get("workspace", {}).get("package", {}).pop("version", None)
    return data


def strip_workspace_versions_lock(text: str) -> dict:
    data = tomllib.loads(text)
    for package in data.get("package", []):
        if "source" not in package:  # a crate of this workspace
            package.pop("version", None)
    return data


def version_only(old: str | None, new: str | None, name: str) -> bool:
    """True if `name` differs between old and new only in the workspace version."""
    if old is None or new is None:
        return False
    strip = strip_workspace_versions_lock if name == "Cargo.lock" else strip_workspace_versions_toml
    try:
        return strip(old) == strip(new)
    except tomllib.TOMLDecodeError:
        return False


def classify(changed: list[str], version_only_files: set[str]) -> dict[str, bool]:
    rust = any(not is_rust_neutral(p) and p not in version_only_files for p in changed)
    web = any(is_web(p) for p in changed)
    return {"rust": rust, "web": web}


# ---------------------------------------------------------------- git and GitHub helpers

def git(*args: str) -> str:
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout


def git_ok(*args: str) -> bool:
    return subprocess.run(["git", *args], capture_output=True).returncode == 0


def show(rev: str, path: str) -> str | None:
    result = subprocess.run(["git", "show", f"{rev}:{path}"], capture_output=True, text=True)
    return result.stdout if result.returncode == 0 else None


def checks_green(sha: str) -> tuple[bool, str]:
    repo = os.environ["GITHUB_REPOSITORY"]
    out = subprocess.run(
        ["gh", "api", f"repos/{repo}/commits/{sha}/check-runs?per_page=100"],
        check=True, capture_output=True, text=True).stdout
    runs = {r["name"]: r for r in json.loads(out)["check_runs"]}
    for name in GATED_CHECKS:
        run = runs.get(name)
        if run is None:
            return False, f"'{name}' did not run on {sha[:7]}"
        if run["status"] != "completed" or run["conclusion"] not in ("success", "skipped"):
            return False, f"'{name}' on {sha[:7]} is {run['status']}/{run['conclusion']}"
    return True, f"all checks green on {sha[:7]}"


def pick_base() -> tuple[str, str]:
    base = os.environ["BASE_SHA"]
    head = os.environ["HEAD_SHA"]
    since = git("merge-base", base, head).strip()
    before = os.environ.get("BEFORE_SHA", "")
    if os.environ.get("EVENT_ACTION") != "synchronize" or not before or set(before) == {"0"}:
        return since, "whole pull request"
    if not git_ok("cat-file", "-e", f"{before}^{{commit}}"):
        return since, f"previous head {before[:7]} not found (force push?): whole pull request"
    if not git_ok("merge-base", "--is-ancestor", before, head):
        return since, f"previous head {before[:7]} is not an ancestor (force push?): whole pull request"
    if not git_ok("merge-base", "--is-ancestor", base, head):
        return since, "the branch does not contain main: whole pull request"
    green, why = checks_green(before)
    if not green:
        return since, f"{why}: whole pull request"
    return before, f"{why}: only the changes since then"


def main() -> int:
    if os.environ.get("EVENT_NAME") != "pull_request":
        result, reason, changed = {"rust": True, "web": True}, "not a pull request: everything", []
    else:
        try:
            since, reason = pick_base()
            head = os.environ["HEAD_SHA"]
            changed = [p for p in git("diff", "--name-only", since, head).splitlines() if p]
            versions = {name for name in VERSION_FILES
                        if name in changed and version_only(show(since, name), show(head, name), name)}
            result = classify(changed, versions)
        except Exception as error:  # anything unexpected: run everything
            result, reason, changed = {"rust": True, "web": True}, f"error ({error}): everything", []

    lines = [f"{key}={'true' if value else 'false'}" for key, value in result.items()]
    output = os.environ.get("GITHUB_OUTPUT")
    if output:
        with open(output, "a", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
    summary = [f"**Compared:** {reason}", "",
               f"- Rust checks and Docker integration test: {'run' if result['rust'] else 'skipped'}",
               f"- Web client build with patches: {'run' if result['web'] else 'skipped'}", "",
               "Changed files:" if changed else "", *[f"- `{p}`" for p in changed[:200]]]
    step_summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if step_summary:
        with open(step_summary, "a", encoding="utf-8") as handle:
            handle.write("\n".join(summary) + "\n")
    print("\n".join(lines))
    print("\n".join(summary))
    return 0


if __name__ == "__main__":
    sys.exit(main())
