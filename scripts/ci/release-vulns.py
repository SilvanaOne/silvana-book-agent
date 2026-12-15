#!/usr/bin/env -S python3 -I
"""Refuses a release while a known vulnerability is in a workspace's dependency graph.
Usage and rules: python3 -I scripts/ci/release-vulns.py --help"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import subprocess
import sys

try:
    import tomllib
except ModuleNotFoundError:
    print("release-vulns: needs Python 3.11 or newer (tomllib)", file=sys.stderr)
    sys.exit(2)

MAX_DAYS = 30
DENY_TIMEOUT_S = 900


class CannotCheck(Exception):
    pass


def say(message: str) -> None:
    print(f"release-vulns: {message}", flush=True)


def load_exceptions(path: str, today: dt.date) -> tuple[list[dict], list[str]]:
    try:
        with open(path, "rb") as fh:
            doc = tomllib.load(fh)
    except (OSError, tomllib.TOMLDecodeError) as exc:
        raise CannotCheck(f"cannot read {path}: {exc}") from exc
    entries = doc.get("exception", [])
    if not isinstance(entries, list) or set(doc) - {"exception"}:
        raise CannotCheck(f"{path}: only [[exception]] tables are allowed")
    problems, out, seen = [], [], set()
    latest = today + dt.timedelta(days=MAX_DAYS)
    for number, entry in enumerate(entries, 1):
        where = f"{path}: exception {number}"
        if not isinstance(entry, dict) or set(entry) != {"id", "crate", "via", "reason", "expiry"}:
            raise CannotCheck(f"{where} must have exactly id, crate, via, reason and expiry")
        ident, crate, via, reason, expiry = (entry[k] for k in ("id", "crate", "via", "reason", "expiry"))
        if not (isinstance(ident, str) and ident.startswith("RUSTSEC-")) or ident in seen:
            raise CannotCheck(f"{where}: id {ident!r} is not a RUSTSEC id or is listed twice")
        seen.add(ident)
        if not isinstance(crate, str) or not crate:
            raise CannotCheck(f"{where}: crate must name the vulnerable crate")
        if not isinstance(via, list) or not via or not all(isinstance(v, str) and v.strip("*-") for v in via):
            raise CannotCheck(f"{where}: via must list the crates every path to {crate} goes through")
        if not isinstance(reason, str) or not reason.strip():
            raise CannotCheck(f"{where}: reason is empty")
        if isinstance(expiry, str):
            try:
                expiry = dt.date.fromisoformat(expiry)
            except ValueError:
                expiry = None
        if not isinstance(expiry, dt.date) or isinstance(expiry, dt.datetime):
            raise CannotCheck(f"{where}: expiry must be a YYYY-MM-DD date")
        if expiry < today:
            problems.append(f"{ident}: the exception expired on {expiry}; upgrade, or review and renew it")
        elif expiry > latest:
            problems.append(f"{ident}: the exception's expiry {expiry} is more than {MAX_DAYS} days ahead (latest {latest})")
        out.append({"id": ident, "crate": crate, "via": via, "reason": reason.strip(), "expiry": expiry})
    return out, problems


def run_deny(deny: str, config: str, manifest: str, offline: bool) -> list[dict]:
    cmd = [deny, "--log-level", "info", "--color", "never", "--format", "json",
           "--config", config, "--manifest-path", manifest, "--all-features",
           "--frozen" if offline else "--locked", "check", "advisories"]
    try:
        proc = subprocess.run(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=subprocess.PIPE, timeout=DENY_TIMEOUT_S, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise CannotCheck(f"cannot run {deny}: {exc}") from exc
    records, errors, summary = [], [], False
    for line in proc.stderr.decode("utf-8", "replace").splitlines():
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(record, dict):
            continue
        fields = record.get("fields") or {}
        if record.get("type") == "log" and fields.get("level") == "ERROR":
            errors.append(str(fields.get("message", "")).strip())
        elif record.get("type") == "summary" and "advisories" in fields:
            summary = True
        elif record.get("type") == "diagnostic":
            records.append(fields)
    if errors or not summary:
        detail = "; ".join(errors) or f"no advisories summary (exit {proc.returncode})"
        raise CannotCheck(f"cargo-deny on {manifest} did not finish: {detail}")
    return records


def node_key(node: dict) -> tuple[str, str]:
    krate = node.get("Krate") or {}
    return str(krate.get("name", "?")), str(krate.get("version", "?"))


def parent_map(graph: dict) -> dict[tuple[str, str], set]:
    parents: dict[tuple[str, str], set] = {}
    stack = [graph]
    while stack:
        node = stack.pop()
        key = node_key(node)
        parents.setdefault(key, set())
        for parent in node.get("parents") or []:
            parents[key].add(node_key(parent))
            parents.setdefault(node_key(parent), set())
            stack.append(parent)
    return parents


def matches(name: str, patterns: list[str]) -> bool:
    return any(name == p or (p.endswith("*") and name.startswith(p[:-1])) for p in patterns)


def path_without_via(graph: dict, via: list[str]) -> list[tuple[str, str]] | None:
    parents = parent_map(graph)
    start = node_key(graph)
    stack, seen = [(start, [start])], {start}
    while stack:
        key, path = stack.pop()
        if key != start and matches(key[0], via):
            continue
        if not parents.get(key):
            return path
        for parent in sorted(parents[key]):
            if parent not in seen:
                seen.add(parent)
                stack.append((parent, path + [parent]))
    return None


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description="Run `cargo-deny check advisories` (JSON) for each POLICY:MANIFEST pair and refuse "
        "(exit 1) every vulnerability in the graph, ignored by the policy or not, unless the "
        "exceptions file lists it. An exception is itself refused when it is no longer found, "
        f"has expired, expires more than {MAX_DAYS} days ahead, or when its crate is reached "
        "from a workspace crate by a path that avoids all of its `via` crates (a trailing * "
        "matches a name prefix). Exit 2: cargo-deny or a file cannot be read. Set CARGO_DENY "
        "to choose the cargo-deny binary.")
    parser.add_argument("exceptions", help="TOML file of [[exception]] tables: id, crate, via, reason, expiry")
    parser.add_argument("pairs", nargs="+", metavar="POLICY:MANIFEST", help="e.g. deny.toml:Cargo.toml")
    parser.add_argument("--today", help="today's date, YYYY-MM-DD (default: today in UTC)")
    parser.add_argument("--offline", action="store_true", help="use the cached advisory database and crates")
    args = parser.parse_args(argv)
    try:
        today = dt.date.fromisoformat(args.today) if args.today else dt.datetime.now(dt.timezone.utc).date()
        exceptions, problems = load_exceptions(args.exceptions, today)
        deny = os.environ.get("CARGO_DENY") or "cargo-deny"
        found: dict[str, list[dict]] = {}
        for pair in args.pairs:
            config, sep, manifest = pair.partition(":")
            if not sep or not config or not manifest:
                raise CannotCheck(f"{pair!r} is not POLICY:MANIFEST")
            count = 0
            for fields in run_deny(deny, config, manifest, args.offline):
                advisory = fields.get("advisory") or {}
                if fields.get("code") != "vulnerability" or not advisory.get("id"):
                    continue
                for graph in fields.get("graphs") or [{}]:
                    name, version = node_key(graph)
                    found.setdefault(advisory["id"], []).append(
                        {"manifest": manifest, "crate": name, "version": version, "graph": graph,
                         "title": str(advisory.get("title", "")).strip()})
                    count += 1
            say(f"{manifest}: {count} vulnerable crate version(s) in the graph")
    except CannotCheck as exc:
        say(f"cannot check: {exc}")
        return 2

    by_id = {e["id"]: e for e in exceptions}
    for ident, hits in sorted(found.items()):
        exception = by_id.get(ident)
        for hit in hits:
            where = f"{hit['crate']} {hit['version']} in {hit['manifest']}"
            if exception is None:
                problems.append(f"{ident} ({hit['title']}): {where}; upgrade it to a fixed version")
                continue
            if hit["crate"] != exception["crate"]:
                problems.append(f"{ident}: {where}, but the exception is for {exception['crate']}")
                continue
            path = path_without_via(hit["graph"], exception["via"])
            if path is not None:
                chain = " <- ".join(f"{n} {v}" for n, v in path)
                problems.append(f"{ident}: {chain} avoids {', '.join(exception['via'])}; upgrade that path")
    for exception in exceptions:
        if exception["id"] not in found:
            problems.append(f"{exception['id']}: no longer in any graph; remove the exception")
        else:
            say(f"excepted until {exception['expiry']}: {exception['id']} ({exception['crate']}, only "
                f"through {', '.join(exception['via'])}): {exception['reason']}")
    if problems:
        for problem in problems:
            say(f"refused: {problem}")
        say(f"{len(problems)} problem(s): a release may not carry a known vulnerability")
        return 1
    say("ok: no known vulnerability beyond the listed exceptions")
    return 0


if __name__ == "__main__":
    sys.exit(main())
