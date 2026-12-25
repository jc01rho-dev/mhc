#!/usr/bin/env python3
"""Guard the crates that restate the workspace lint set instead of inheriting it.

Cargo refuses a manifest that both inherits workspace lints and overrides one of them, so
these crates spell the workspace lint tables out with only unsafe_code relaxed to deny (their
cfg(target_os = "macos") / Win32 probes call FFI under a module-scoped allow).
This check fails when the workspace lint set gains, loses or renames a lint, or when a
crate's restatement no longer matches it apart from the unsafe_code level.

Usage: python3 scripts/check-workspace-lints.py
Exit 0 = in sync, 1 = drift, 2 = tooling error.
"""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent

# Crates whose [lints] tables restate the workspace set with unsafe_code relaxed to "deny".
RESTATING = [
    "crates/maho-cli/Cargo.toml",
    "crates/maho-tools/Cargo.toml",
    "crates/maho-tool-child/Cargo.toml",
    "crates/maho-support/Cargo.toml",
]


def lint_tables(text: str, header: str) -> dict[str, dict[str, str]]:
    tables: dict[str, dict[str, str]] = {}
    current: dict[str, str] | None = None
    for raw in text.splitlines():
        line = raw.strip()
        match = re.match(r"\[+([\w.]+)\]+", line)
        if match:
            name = match.group(1)
            current = tables.setdefault(name, {}) if name.startswith(header) else None
            continue
        if current is not None:
            pair = re.match(r'([\w-]+)\s*=\s*"([^"]+)"', line)
            if pair:
                current[pair.group(1)] = pair.group(2)
    return tables


def main() -> int:
    workspace = lint_tables((ROOT / "Cargo.toml").read_text(), "workspace.lints")
    expected = {
        "workspace.lints.rust": {"unsafe_code": "deny"},
        "workspace.lints.clippy": {"unwrap_used": "deny"},
    }
    problems: list[str] = []
    if workspace != {
        "workspace.lints.rust": {"unsafe_code": "forbid"},
        "workspace.lints.clippy": {"unwrap_used": "deny"},
    }:
        problems.append(f"workspace lint set changed: {workspace}")
    for rel in RESTATING:
        tables = lint_tables((ROOT / rel).read_text(), "lints")
        got = {name.removeprefix("lints."): vals for name, vals in tables.items()}
        want = {name.removeprefix("workspace.lints."): vals for name, vals in expected.items()}
        if got != want:
            problems.append(f"{rel} restates {got}, expected {want}")
    if problems:
        sys.stderr.write("workspace lint drift:\n" + "\n".join(f"  {p}" for p in problems) + "\n")
        return 1
    print("workspace lint restatements in sync")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
