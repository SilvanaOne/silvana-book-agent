#!/usr/bin/env -S python3 -I
"""Checks, allows and updates the crates.io crates of a Cargo.lock: make update, make allow and the release checks.
Rules and usage: python3 -I scripts/ci/crates.py --help"""

from __future__ import annotations

import argparse
import concurrent.futures
import datetime as dt
import glob
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field

try:
    import tomllib
except ModuleNotFoundError:
    print("crates: needs Python 3.11 or newer (tomllib)", file=sys.stderr)
    sys.exit(2)

MIN_AGE_DAYS = 7
MAX_ALLOW_DAYS = 30
DENY_TIMEOUT_S = 900
CARGO_TIMEOUT_S = 900
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
AGE_FILTER = ["--config", f'registry.global-min-publish-age="{MIN_AGE_DAYS} days"', "--config", 'resolver.incompatible-publish-age="deny"']
ENVIRONMENT = {**os.environ, "GIT_TERMINAL_PROMPT": "0"}
HEADER = f"""# Crates that a release or a mainnet build may use although they are fresh (younger than {MIN_AGE_DAYS} days) or vulnerable.
# make allow and make update write this file; every build prints it.
"""
RULES = f"""rules:
  A crate version is fresh until {MIN_AGE_DAYS} days after its publication on crates.io, and vulnerable while
  cargo-deny reports an advisory of type vulnerability for it, ignored by the policy or not.
  check stops (exit 1) on every fresh or vulnerable version that the allow file does not list, and
  prints every version it lets through. A fresh entry never covers a vulnerability. A vulnerable
  entry covers the advisories it names, for at most {MAX_ALLOW_DAYS} days, and with `via` only while every path
  to the crate goes through one of those crates (a trailing * matches a name prefix).
exit status: 0 done; 1 stopped or refused; 2 cannot check."""


class Cannot(Exception):
    pass


class Refused(Exception):
    pass


def say(message: str) -> None:
    print(f"crates: {message}", flush=True)


# ---- the allow file


@dataclass
class Allowed:
    kind: str
    crate: str
    version: str
    until: dt.date
    reason: str
    advisories: list[str] = field(default_factory=list)
    via: list[str] = field(default_factory=list)

    @property
    def key(self) -> tuple[str, str, str]:
        return self.kind, self.crate, self.version


def load_allowed(path: str) -> list[Allowed]:
    try:
        with open(path, "rb") as fh:
            doc = tomllib.load(fh)
    except (OSError, tomllib.TOMLDecodeError) as exc:
        raise Cannot(f"read {path}: {exc}") from exc
    if set(doc) - {"fresh", "vulnerable"}:
        raise Cannot(f"read {path}: only [[fresh]] and [[vulnerable]] tables are allowed")
    out, seen = [], set()
    for kind in ("vulnerable", "fresh"):
        needs = {"crate", "version", "until", "reason"} | ({"advisories"} if kind == "vulnerable" else set())
        for number, entry in enumerate(doc.get(kind, []), 1):
            where = f"read {path}: {kind} entry {number}"
            if not isinstance(entry, dict) or not needs <= set(entry) or set(entry) - needs - ({"via"} if kind == "vulnerable" else set()):
                raise Cannot(f"{where} must have {', '.join(sorted(needs))}" + (" and may have via" if kind == "vulnerable" else ""))
            try:
                until = dt.date.fromisoformat(str(entry["until"]))
            except ValueError as exc:
                raise Cannot(f"{where}: until must be a YYYY-MM-DD date") from exc
            lists = {k: entry.get(k, []) for k in ("advisories", "via")}
            texts = [entry["crate"], entry["version"], entry["reason"]]
            if not all(isinstance(t, str) and t.strip() for t in texts) or not all(
                isinstance(v, list) and all(isinstance(i, str) and i.strip("*-") for i in v) for v in lists.values()
            ):
                raise Cannot(f"{where}: crate, version and reason are texts; advisories and via are lists of texts")
            if kind == "vulnerable" and not lists["advisories"]:
                raise Cannot(f"{where} names no advisory")
            item = Allowed(kind, entry["crate"], entry["version"], until, entry["reason"].strip(), lists["advisories"], lists["via"])
            if item.key in seen:
                raise Cannot(f"{where}: {item.crate} {item.version} is listed twice")
            seen.add(item.key)
            out.append(item)
    return out


def write_text(path: str, text: str) -> None:
    folder = os.path.dirname(os.path.abspath(path))
    try:
        mode = os.stat(path).st_mode & 0o7777 if os.path.exists(path) else 0o644
        fd, tmp = tempfile.mkstemp(dir=folder, prefix=f".{os.path.basename(path)}.")
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                fh.write(text)
            os.chmod(tmp, mode)
            os.replace(tmp, path)
        except BaseException:
            os.unlink(tmp)
            raise
    except OSError as exc:
        raise Cannot(f"write {path}: {exc}") from exc


def toml_text(value: str) -> str:
    return json.dumps(value, ensure_ascii=False)


def save_allowed(path: str, entries: list[Allowed]) -> None:
    parts = [HEADER]
    for e in sorted(entries, key=lambda e: (e.kind != "vulnerable", e.crate, e.version)):
        lines = [f"[[{e.kind}]]", f"crate = {toml_text(e.crate)}", f"version = {toml_text(e.version)}"]
        if e.kind == "vulnerable":
            lines.append(f"advisories = [{', '.join(map(toml_text, e.advisories))}]")
        if e.via:
            lines.append(f"via = [{', '.join(map(toml_text, e.via))}]")
        lines += [f"until = {toml_text(e.until.isoformat())}", f"reason = {toml_text(e.reason)}"]
        parts.append("\n".join(lines) + "\n")
    write_text(path, "\n".join(parts))


# ---- Cargo.lock and the crates.io index


def lock_path(manifest: str) -> str:
    folder = os.path.dirname(os.path.abspath(manifest))
    while not os.path.isfile(os.path.join(folder, "Cargo.lock")):
        parent = os.path.dirname(folder)
        if parent == folder:
            raise Cannot(f"find the Cargo.lock of {manifest}")
        folder = parent
    return os.path.join(folder, "Cargo.lock")


def locked(path: str) -> set[tuple[str, str]]:
    try:
        with open(path, "rb") as fh:
            packages = tomllib.load(fh).get("package", [])
    except (OSError, tomllib.TOMLDecodeError) as exc:
        raise Cannot(f"read {path}: {exc}") from exc
    return {(p["name"], p["version"]) for p in packages if p.get("source") == CRATES_IO}


def place(crate: tuple[str, str], locks: list[str]) -> str:
    """Nothing for a crate of the first lock, else the lock it comes from: another one may need another update."""
    for number, path in enumerate(locks):
        if crate in locked(path):
            near = os.path.relpath(path)
            return f" (only in {near if not near.startswith('..') else os.path.join('...', *path.split(os.sep)[-3:])})" if number else ""
    return ""


class Index:
    """The versions, publication times and yanked marks of crates, from the crates.io index."""

    def __init__(self, url: str, now: dt.datetime):
        self.url, self.now, self.crates = url.rstrip("/"), now, {}

    def load(self, names) -> None:
        wanted = sorted(set(names) - set(self.crates))
        with concurrent.futures.ThreadPoolExecutor(16) as pool:
            for name, versions in zip(wanted, pool.map(self._fetch, wanted)):
                self.crates[name] = versions

    def _fetch(self, name: str) -> dict[str, tuple[dt.datetime | None, bool]]:
        low = name.lower()
        folder = {1: "1", 2: "2", 3: f"3/{low[0]}"}.get(len(low), f"{low[:2]}/{low[2:4]}")
        for attempt in range(4):
            try:
                with urllib.request.urlopen(f"{self.url}/{folder}/{low}", timeout=30) as reply:
                    body = reply.read()
                break
            except (OSError, urllib.error.URLError) as exc:
                if attempt == 3 or (isinstance(exc, urllib.error.HTTPError) and exc.code in (404, 410, 451)):
                    raise Cannot(f"read {name} from {self.url}: {exc}") from exc
                time.sleep(2**attempt)
        out = {}
        for line in body.splitlines():
            try:
                v = json.loads(line)
                when = v.get("pubtime")
                out[v["vers"]] = (dt.datetime.fromisoformat(when.replace("Z", "+00:00")) if when else None, bool(v.get("yanked")))
            except (ValueError, KeyError, AttributeError) as exc:
                raise Cannot(f"read {name} from {self.url}: {exc}") from exc
        return out

    def published(self, name: str, version: str) -> dt.datetime:
        when = self.crates.get(name, {}).get(version, (None, False))[0]
        if when is None:
            raise Cannot(f"find the publication date of {name} {version} in {self.url}")
        return when

    def age_days(self, name: str, version: str) -> float:
        return (self.now - self.published(name, version)).total_seconds() / 86400

    def fresh(self, name: str, version: str) -> bool:
        return self.age_days(name, version) < MIN_AGE_DAYS

    def old_at(self, name: str, version: str) -> dt.datetime:
        return self.published(name, version) + dt.timedelta(days=MIN_AGE_DAYS)


def numbers(version: str) -> tuple[int, int, int] | None:
    m = re.fullmatch(r"(\d+)(?:\.(\d+))?(?:\.(\d+))?(?:\+.*)?", version.strip())
    return (int(m[1]), int(m[2] or 0), int(m[3] or 0)) if m else None


def series(v: tuple[int, int, int]) -> tuple:
    return (v[0],) if v[0] else ((0, v[1]) if v[1] else v)


def satisfies(v: tuple[int, int, int], requirement: str) -> bool:
    """Whether a release meets a requirement such as ">=1.2.3, <2" or "^0.3.24 OR >=0.4.16"."""
    for alternative in requirement.split(" OR "):
        ok = True
        for part in filter(None, (p.strip() for p in alternative.split(","))):
            m = re.fullmatch(r"(>=|<=|>|<|=|\^|~)?\s*([0-9][0-9A-Za-z.+-]*)", part)
            bound = numbers(re.sub(r"-.*", "", m[2])) if m else None
            if not m or bound is None:
                return False
            op = m[1] or "^"
            ok = ok and {
                ">=": v >= bound, ">": v > bound, "<": v < bound, "<=": v <= bound, "=": v == bound,
                "^": v >= bound and series(v) == series(bound), "~": v >= bound and v[:2] == bound[:2],
            }[op]
        if ok:
            return True
    return False


# ---- cargo-deny


@dataclass
class Hit:
    advisory: str
    title: str
    fix: str
    crate: str
    version: str
    policy: str
    manifest: str
    graph: dict


def deny_findings(policy: str, manifest: str) -> list[dict]:
    """Every advisory finding of cargo-deny, ignored ones included; stops when cargo-deny did not finish."""
    deny = os.environ.get("CARGO_DENY") or "cargo-deny"
    cmd = [deny, "--log-level", "info", "--color", "never", "--format", "json", "--config", policy,
           "--manifest-path", manifest, "--all-features", "--locked", "check", "advisories"]
    try:
        proc = subprocess.run(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                              env=ENVIRONMENT, timeout=DENY_TIMEOUT_S, check=False)
    except FileNotFoundError as exc:
        raise Cannot(f"run {deny}: install it with cargo install cargo-deny --version 0.22.3 --locked") from exc
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise Cannot(f"run {deny}: {exc}") from exc
    findings, errors, reasons, summary = [], [], [], False
    for line in proc.stderr.decode("utf-8", "replace").splitlines():
        try:
            record = json.loads(line)
        except ValueError:
            continue
        if not isinstance(record, dict):
            continue
        fields = record.get("fields") or {}
        if record.get("type") == "log" and fields.get("level") == "ERROR":
            errors.append(str(fields.get("message", "")).strip())
        elif record.get("type") == "summary" and "advisories" in fields:
            summary = True
        elif record.get("type") == "diagnostic" and (fields.get("advisory") or {}).get("id"):
            findings.append(fields)
        elif record.get("type") == "diagnostic" and fields.get("severity") == "error":
            reasons.append(str(fields.get("message", "")).strip())
    if errors or not summary:
        why = "; ".join([*errors, *reasons]) or f"no summary (exit {proc.returncode})"
        raise Cannot(f"check {manifest}: cargo-deny did not finish: {why}")
    return findings


def run_deny(policy: str, manifest: str) -> list[Hit]:
    hits = []
    for fields in deny_findings(policy, manifest):
        if fields.get("code") != "vulnerability":
            continue
        advisory = fields["advisory"]
        fix = next((m[1] for n in fields.get("notes") or [] if (m := re.match(r"Solution: Upgrade to (.+?) \(try ", str(n)))), "")
        for graph in fields.get("graphs") or [{}]:
            name, version = node_key(graph)
            hits.append(Hit(advisory["id"], str(advisory.get("title", "")).strip(), fix, name, version, policy, manifest, graph))
    return hits


def patched(hit: Hit) -> str:
    """The fixed versions: from cargo-deny, else from its copy of the advisory database (for messages)."""
    if hit.fix:
        return hit.fix
    home = os.environ.get("CARGO_HOME") or os.path.expanduser("~/.cargo")
    for path in glob.glob(os.path.join(glob.escape(home), "advisory-dbs", "*", "crates", hit.crate, f"{hit.advisory}.md")):
        try:
            with open(path, encoding="utf-8") as fh:
                m = re.search(r"(?m)^patched\s*=\s*\[(.*?)\]", fh.read(), re.S)
            return " OR ".join(re.findall(r'"([^"]+)"', m[1])) if m else ""
        except OSError:
            continue
    return ""


def node_key(node: dict) -> tuple[str, str]:
    krate = node.get("Krate") or {}
    return str(krate.get("name", "?")), str(krate.get("version", "?"))


def path_without_via(graph: dict, via: list[str]) -> list[tuple[str, str]] | None:
    """A path from the crate up to a workspace crate that meets none of `via`, or None."""
    parents: dict[tuple[str, str], set] = {}
    stack = [graph]
    while stack:
        node = stack.pop()
        known = parents.setdefault(node_key(node), set())
        for parent in node.get("parents") or []:
            known.add(node_key(parent))
            stack.append(parent)
    start = node_key(graph)
    todo, seen = [(start, [start])], {start}
    while todo:
        key, path = todo.pop()
        if key != start and any(key[0] == v or (v.endswith("*") and key[0].startswith(v[:-1])) for v in via):
            continue
        if not parents.get(key):
            return path
        for parent in sorted(parents[key] - seen):
            seen.add(parent)
            todo.append((parent, path + [parent]))
    return None


def group(hits: list[Hit]) -> dict[tuple[str, str], list[Hit]]:
    out: dict[tuple[str, str], list[Hit]] = {}
    for h in hits:
        out.setdefault((h.crate, h.version), []).append(h)
    return dict(sorted(out.items()))


def ids(hits: list[Hit]) -> list[str]:
    return sorted({h.advisory for h in hits})


def fixed_in(hits: list[Hit]) -> str:
    found = sorted({p for h in hits if (p := patched(h))})
    return f"fixed in {' and '.join(found)}" if found else "no fixed version is known"


# ---- the commands


def pairs(values: list[str]) -> list[tuple[str, str]]:
    out = []
    for value in values:
        policy, sep, manifest = value.partition(":")
        if not sep or not policy or not manifest:
            raise Cannot(f"read {value!r}: it is not POLICY:MANIFEST")
        out.append((policy, manifest))
    return out


def describe(entry: Allowed, extra: str = "") -> str:
    if entry.kind == "fresh":
        return f"ALLOWED, FRESH: {entry.crate} {entry.version}{extra}, until {entry.until}. Reason: {entry.reason}"
    through = f", only through {', '.join(entry.via)}" if entry.via else ""
    return (f"ALLOWED, VULNERABLE: {entry.crate} {entry.version} ({', '.join(entry.advisories)}{through}), until {entry.until}. "
            f"UPDATE AS SOON AS POSSIBLE{extra}. Reason: {entry.reason}")


def cmd_list(args, today: dt.date) -> int:
    entries = load_allowed(args.allow_file)
    current = [e for e in entries if e.until >= today]
    for e in current:
        say(describe(e))
    for e in entries:
        if e.until < today and e.kind == "vulnerable":
            say(f"ENDED on {e.until}, a release or mainnet build stops on it: {e.crate} {e.version} ({', '.join(e.advisories)}). Reason: {e.reason}")
    if not current and not args.quiet:
        say(f"nothing is allowed ({args.allow_file})")
    return 0


def cmd_check(args, today: dt.date) -> int:
    entries = {e.key: e for e in load_allowed(args.allow_file)}
    index = Index(args.index, args.now)
    crates, hits, locks = set(), [], []
    for policy, manifest in pairs(args.pairs):
        locks.append(lock_path(manifest))
        crates |= locked(locks[-1])
        hits += run_deny(policy, manifest)
    index.load(n for n, _ in crates)
    allowed, stopped = [], []
    for (name, version), found in group(hits).items():
        entry = entries.get(("vulnerable", name, version))
        what = f"{name} {version}{place((name, version), locks)} ({'; '.join(sorted({f'{h.advisory}: {h.title}' for h in found}))}), {fixed_in(found)}"
        redo = f'run make update, or: make allow VULNERABLE={name}@{version} REASON="why"'
        if entry is None:
            stopped.append(f"VULNERABLE: {what}: {redo}")
            continue
        new = sorted(set(ids(found)) - set(entry.advisories))
        if new:
            stopped.append(f"VULNERABLE: {what}: {', '.join(new)} is not covered by what was allowed ({', '.join(entry.advisories)}): {redo}")
        elif entry.until < today:
            stopped.append(f"VULNERABLE: {what}: the allowance ended on {entry.until}: {redo}")
        elif entry.until > today + dt.timedelta(days=MAX_ALLOW_DAYS):
            stopped.append(f"VULNERABLE: {what}: the allowance until {entry.until} is more than {MAX_ALLOW_DAYS} days ahead: {redo}")
        elif entry.via and (path := next((p for h in found if (p := path_without_via(h.graph, entry.via))), None)):
            chain = " <- ".join(f"{n} {v}" for n, v in path)
            stopped.append(f"VULNERABLE: {what}: allowed only through {', '.join(entry.via)}, but it also comes through {chain}: update that path")
        else:
            ready = " (a compatible fix exists: run make update)" if any(h.fix for h in found) else ""
            allowed.append(describe(entry, f": {fixed_in(found)}{ready}"))
    for name, version in sorted(crates):
        if not index.fresh(name, version):
            continue
        age, old_at = int(index.age_days(name, version)), index.old_at(name, version)
        entry = entries.get(("fresh", name, version))
        if entry is None:
            stopped.append(f"FRESH: {name} {version}{place((name, version), locks)}, {age} days old: wait until {old_at:%Y-%m-%d %H:%M} UTC, or run: "
                           f'make allow FRESH={name}@{version} REASON="why"')
        else:
            allowed.append(describe(entry, f", {age} days old"))
    for line in allowed:
        say(line)
    for e in entries.values():
        if e.kind == "vulnerable" and (e.crate, e.version) not in group(hits):
            say(f"no longer needed, make update removes it: the allowance of {e.crate} {e.version} ({', '.join(e.advisories)})")
    for line in stopped:
        say(f"NOT ALLOWED, {line}")
    count = f"{len(crates)} crates.io crates checked, {len(allowed)} allowed by name"
    if not stopped:
        say(f"ok: {count}")
        return 0
    if args.report:
        say(f"{count}; {len(stopped)} not allowed: this build goes on, a release or mainnet build would stop")
        return 0
    say(f"stopped: {count}, {len(stopped)} not allowed")
    return 1


def ignore_line(ident: str) -> re.Pattern:
    return re.compile(rf'(?m)^[ \t]*\{{ id = "{re.escape(ident)}",[^\n]*\}},?[ \t]*\n')


def add_ignores(policy: str, hits: list[Hit], until: dt.date, reason: str) -> None:
    """Pull requests check the policy alone, so an allowed advisory needs its ignore there, as long as it is allowed."""
    with open(policy, encoding="utf-8") as fh:
        text = old = fh.read()
    ignores = {i["id"] if isinstance(i, dict) else i: i for i in tomllib.loads(text).get("advisories", {}).get("ignore", [])}
    for advisory in ids(hits):
        if advisory not in ignores:
            users = sorted({node_key(p)[0] for h in hits if h.advisory == advisory for p in h.graph.get("parents") or []})
            line = (f"    {{ id = {toml_text(advisory)}, allow = [{', '.join(map(toml_text, users))}], "
                    f"expiry = {toml_text(until.isoformat())}, reason = {toml_text(reason)} }},\n")
            text = re.sub(r"(?m)^ignore = \[\]$", "ignore = [\n]", text)
            m = re.search(r"(?ms)^ignore = \[\n.*?^\]", text)
            if not m:
                raise Cannot(f"add the ignore for {advisory} to {policy}: it has no `ignore = [` list on lines of its own")
            text = text[:m.end() - 1] + line + text[m.end() - 1:]
            say(f"{policy}: ignore added for {advisory}, until {until}")
        elif isinstance(ignores[advisory], dict) and str(ignores[advisory].get("expiry", until)) < until.isoformat():
            found = ignore_line(advisory).findall(text)
            if len(found) == 1 and found[0].count('expiry = "') == 1:
                text = text.replace(found[0], re.sub(r'expiry = "[^"]*"', f'expiry = "{until}"', found[0]))
                say(f"{policy}: the ignore for {advisory} now holds until {until}")
            else:
                say(f"{policy}: move the expiry of the ignore for {advisory} to {until} by hand")
    if text != old:
        write_text(policy, text)


def drop_ignores(policy: str, still: set[str]) -> None:
    with open(policy, encoding="utf-8") as fh:
        text = fh.read()
    for item in tomllib.loads(text).get("advisories", {}).get("ignore", []):
        ident = item.get("id", "") if isinstance(item, dict) else str(item)
        if ident in still or not ident.startswith("RUSTSEC-"):
            continue
        if len(ignore_line(ident).findall(text)) == 1:
            text = ignore_line(ident).sub("", text)
            write_text(policy, text)
            say(f"{policy}: the ignore for {ident} is gone: no longer reported")
        else:
            say(f"{policy}: remove the ignore for {ident} by hand: no longer reported")


def cmd_allow(args, today: dt.date) -> int:
    if args.fresh and args.vulnerable:
        raise Refused("allow a crate as FRESH or as VULNERABLE, one at a time: neither covers the other")
    if not args.fresh and not args.vulnerable:
        return cmd_list(args, today)
    kind, spec = ("fresh", args.fresh) if args.fresh else ("vulnerable", args.vulnerable)
    m = re.fullmatch(r"([A-Za-z0-9_-]+)@([0-9][0-9A-Za-z.+-]*)", spec.strip())
    if not m:
        raise Refused(f"{spec!r} is not a crate with its exact version, such as ecdsa@0.17.1")
    name, version, reason = m[1], m[2], " ".join(args.reason.split())
    if not reason:
        raise Refused('say why: REASON="..."')
    entries = [e for e in load_allowed(args.allow_file) if e.key != (kind, name, version)]
    old = next((e for e in load_allowed(args.allow_file) if e.key == (kind, name, version)), None)
    places = [(p, mf) for p, mf in pairs(args.pairs) if (name, version) in locked(lock_path(mf))]
    if not places:
        raise Refused(f"{name} {version} is not in {', '.join(sorted({os.path.relpath(lock_path(mf)) for _, mf in pairs(args.pairs)}))}")
    if kind == "fresh":
        index = Index(args.index, args.now)
        index.load([name])
        if not index.fresh(name, version):
            raise Refused(f"{name} {version} is {int(index.age_days(name, version))} days old: it needs no allowance")
        entry = Allowed(kind, name, version, index.old_at(name, version).date(), reason)
    else:
        hits = [h for p, mf in places for h in run_deny(p, mf) if (h.crate, h.version) == (name, version)]
        if not hits:
            raise Refused(f"no known vulnerability in {name} {version}: it needs no allowance")
        entry = Allowed(kind, name, version, today + dt.timedelta(days=MAX_ALLOW_DAYS), reason, ids(hits), old.via if old else [])
        if any(h.fix for h in hits):
            say(f"note: {name} has a compatible fix ({fixed_in(hits)}); make update takes it")
        if args.edit_policies:
            for policy in sorted({h.policy for h in hits}):
                add_ignores(policy, [h for h in hits if h.policy == policy], entry.until, reason)
    save_allowed(args.allow_file, entries + [entry])
    say(describe(entry))
    say(f"written to {args.allow_file}; commit it")
    return 0


def cargo(manifest: str, arguments: list[str]) -> subprocess.CompletedProcess:
    cmd = ["cargo", "update", "--manifest-path", manifest, "--color", "never", *arguments]
    try:
        return subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                              env=ENVIRONMENT, timeout=CARGO_TIMEOUT_S, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise Cannot(f"run cargo update: {exc}") from exc


def cargo_error(proc: subprocess.CompletedProcess) -> str:
    lines = [l.rstrip() for l in proc.stderr.splitlines()]
    start = next((i for i, l in enumerate(lines) if l.startswith("error")), 0)
    return "\n".join(lines[start:start + 12])


def package_id(name: str, version: str) -> str:
    return f"{CRATES_IO.removeprefix('registry+')}#{name}@{version}"


def security_fixes(manifest: str, policy: str, index: Index) -> list[str]:
    """Takes compatible fixes that the age filter held back, each without any other fresh crate. Returns notes for `fresh` entries."""
    notes: list[str] = []
    tried: set[tuple[str, str]] = set()
    path = lock_path(manifest)
    for _ in range(20):
        todo = [(k, h) for k, h in group(run_deny(policy, manifest)).items() if k not in tried and any(x.fix for x in h)]
        if not todo:
            break
        (name, version), hits = todo[0]
        tried.add((name, version))
        current = numbers(version)
        index.load([name])
        options = sorted((n, v) for v, (_, yanked) in index.crates[name].items()
                         if not yanked and (n := numbers(v)) and current and n > current and series(n) == series(current)
                         and all(satisfies(n, h.fix) for h in hits if h.fix))
        if not options:
            continue
        fix, why = options[0][1], f"fixes {', '.join(ids(hits))}"
        with open(path, encoding="utf-8") as fh:
            old = fh.read()
        before = locked(path)

        def others() -> list[tuple[str, str]]:
            new = locked(path) - before
            index.load(n for n, _ in new)
            return sorted(c for c in new if c != (name, fix) and index.fresh(*c))

        proc = cargo(manifest, ["--precise", fix, package_id(name, version)])
        if proc.returncode != 0:
            say(f"{name} {version}: cargo cannot move it to {fix}, which {why}: {cargo_error(proc).splitlines()[0]}")
            write_text(path, old)
            continue
        if extra := others():
            # Only the fix may be fresh: the crates that came with it go to versions that are old enough.
            cargo(manifest, [*AGE_FILTER, *(package_id(*c) for c in extra)])
            if extra := others():
                write_text(path, old)
                allow = [f'make allow FRESH={name}@{fix} REASON="{why}"', *(f'make allow FRESH={n}@{v} REASON="needed by {name} {fix}"' for n, v in extra)]
                say(f"not taken: {name} {fix} {why}, but needs other crates younger than {MIN_AGE_DAYS} days: "
                    f"{', '.join(f'{n} {v}' for n, v in extra)}. To take it anyway:\n  "
                    + " && ".join([f"cargo update {name}@{version} --precise {fix}", *allow]))
                continue
        if index.fresh(name, fix):
            notes.append(f"{name}@{fix} {why}")
            say(f"security fix taken early: {name} {fix}, {int(index.age_days(name, fix))} days old: {why}")
    return notes


def direct_requirements(manifest: str) -> dict[str, set[str]]:
    root = os.path.dirname(os.path.abspath(manifest))
    with open(manifest, "rb") as fh:
        doc = tomllib.load(fh)
    files = [os.path.abspath(manifest)]
    for member in doc.get("workspace", {}).get("members", []):
        files += glob.glob(os.path.join(root, member, "Cargo.toml"))
    out: dict[str, set[str]] = {}
    for path in files:
        with open(path, "rb") as fh:
            m = tomllib.load(fh)
        tables = [m.get("workspace", {}).get("dependencies", {})]
        for holder in (m, *m.get("target", {}).values()):
            tables += [holder.get(k, {}) for k in ("dependencies", "dev-dependencies", "build-dependencies")]
        for table in tables:
            for name, spec in table.items():
                spec = {"version": spec} if isinstance(spec, str) else spec
                if "version" in spec and not {"path", "git"} & set(spec):
                    out.setdefault(spec.get("package", name), set()).add(spec["version"])
    return out


def new_majors(manifest: str, index: Index) -> list[str]:
    wanted = direct_requirements(manifest)
    index.load(wanted)
    out = []
    for name, requirements in sorted(wanted.items()):
        old = [(n, v) for v, (when, yanked) in index.crates[name].items()
               if not yanked and when and (index.now - when).days >= MIN_AGE_DAYS and (n := numbers(v))]
        have = [numbers(re.sub(r"^[^0-9]*", "", r).split(",")[0]) for r in requirements]
        if old and all(have) and series(max(old)[0]) > max(series(h) for h in have):
            out.append(f"{name} {'/'.join(sorted(requirements))} -> {max(old)[1]}")
    return out


def cmd_update(args, today: dt.date) -> int:
    index = Index(args.index, args.now)
    every = pairs(args.pairs) + pairs(args.frozen_pair)
    notes: list[str] = []
    backups: dict[str, str] = {}
    keep = [args.allow_file, *sorted({p for p, _ in every})]
    work = tempfile.mkdtemp(prefix="crates-update.")
    done = False
    try:
        for number, path in enumerate([*(lock_path(m) for _, m in pairs(args.pairs)), *keep]):
            backups[path] = shutil.copy2(path, os.path.join(work, str(number)))
        for policy, manifest in pairs(args.pairs):
            path = lock_path(manifest)
            before = locked(path)
            index.load(n for n, _ in before)
            held = sorted(c for c in before if index.fresh(*c))
            specs = [package_id(*c) for c in sorted(before) if c not in held]
            say(f"{os.path.relpath(path)}: updating {len(specs)} crates to their newest compatible version that is at least {MIN_AGE_DAYS} days old")
            proc = cargo(manifest, [*AGE_FILTER, *specs])
            if proc.returncode != 0:
                raise Refused(f"cargo update failed:\n{cargo_error(proc)}")
            new = locked(path) - before
            index.load(n for n, _ in new)
            if early := sorted(f"{n} {v}" for n, v in new if index.fresh(n, v)):
                raise Refused(f"cargo took versions younger than {MIN_AGE_DAYS} days ({', '.join(early)}): the age filter needs cargo 1.100 or newer")
            notes += security_fixes(manifest, policy, index)
            after = locked(path)
            came, gone = {}, {}
            for n, v in after - before:
                came.setdefault(n, []).append(v)
            for n, v in before - after:
                gone.setdefault(n, []).append(v)
            moved = [f"{n} {', '.join(sorted(gone[n]))} -> {', '.join(sorted(came[n]))}" for n in sorted(set(came) & set(gone))]
            say(f"{os.path.relpath(path)}: {len(moved)} crates updated, {len(set(came) - set(gone))} added, {len(set(gone) - set(came))} removed")
            wanted = direct_requirements(manifest)
            direct = [m for m in moved if m.split(" ")[0] in wanted]
            if direct:
                say(f"  used directly: {'; '.join(direct)}")
            if len(moved) > len(direct):
                say(f"  and {len(moved) - len(direct)} others: git diff {os.path.relpath(path)}")
            for n, v in held:
                if (n, v) in after:
                    say(f"  kept, already locked although fresh: {n} {v} (until {index.old_at(n, v):%Y-%m-%d %H:%M} UTC)")
            for line in new_majors(manifest, index):
                say(f"  new major version, not taken: {line}")
        hits = [(p, h) for p, m in every for h in run_deny(p, m)]
        crates = set().union(*(locked(lock_path(m)) for _, m in every))
        index.load(n for n, _ in crates)
        entries = load_allowed(args.allow_file)
        found = group([h for _, h in hits])
        kept = []
        for e in entries:
            if e.kind == "fresh" and ((e.crate, e.version) not in crates or not index.fresh(e.crate, e.version)):
                say(f"allowance removed, no longer needed: {e.crate} {e.version} (fresh)")
            elif e.kind == "vulnerable" and not set(ids(found.get((e.crate, e.version), []))) & set(e.advisories):
                say(f"allowance removed, no longer needed: {e.crate} {e.version} ({', '.join(e.advisories)})")
            else:
                kept.append(e)
        for note in notes:
            crate, _, why = note.partition(" ")
            n, _, v = crate.partition("@")
            if (n, v) in crates and ("fresh", n, v) not in {e.key for e in kept}:
                kept.append(Allowed("fresh", n, v, index.old_at(n, v).date(), why))
        if [e.key for e in kept] != [e.key for e in entries]:
            save_allowed(args.allow_file, kept)
        if args.edit_policies:
            for policy in sorted({p for p, _ in every}):
                findings = [f for p, m in every if p == policy for f in deny_findings(p, m)]
                drop_ignores(policy, {f["advisory"]["id"] for f in findings if f.get("graphs")})
        locks = [lock_path(m) for _, m in every]
        for (n, v), h in found.items():
            say(f"still vulnerable: {n} {v}{place((n, v), locks)} ({', '.join(ids(h))}), {fixed_in(h)}" + ("" if any(x.fix for x in h) else "; nothing compatible fixes it"))
        done = True
        say("done. Run the tests, then review and commit the changes")
        return 0
    finally:
        if not done:
            for path, copy in backups.items():
                shutil.copy2(copy, path)
            if backups:
                say("everything is back as it was")
        shutil.rmtree(work, ignore_errors=True)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="Checks, allows and updates the crates.io crates of a Cargo.lock.",
                                     epilog=RULES, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    commands = {
        "list": "print what is allowed (offline)",
        "check": "stop on a fresh or vulnerable crate that is not allowed",
        "allow": "allow one exact version as fresh or as vulnerable; without a version, print what is allowed",
        "update": f"move every crate to its newest compatible version that is at least {MIN_AGE_DAYS} days old",
    }
    for name, text in commands.items():
        p = sub.add_parser(name, help=text, description=text)
        p.add_argument("--today", help=argparse.SUPPRESS)
        p.add_argument("--index", default="https://index.crates.io", help=argparse.SUPPRESS)
        if name == "list":
            p.add_argument("--quiet", action="store_true", help="print nothing when nothing is allowed")
        if name == "check":
            p.add_argument("--report", action="store_true", help="print the findings, but do not stop")
        if name == "allow":
            p.add_argument("--fresh", default="", metavar="CRATE@VERSION", help=f"it is younger than {MIN_AGE_DAYS} days; ends when it is not")
            p.add_argument("--vulnerable", default="", metavar="CRATE@VERSION", help=f"it has a known vulnerability; ends after {MAX_ALLOW_DAYS} days")
            p.add_argument("--reason", default="", help="why; every build prints it")
            p.set_defaults(quiet=False)
        if name in ("allow", "update"):
            p.add_argument("--edit-policies", action="store_true", help="keep the advisory ignores of the policies in step")
        if name == "update":
            p.add_argument("--frozen-pair", action="append", default=[], metavar="POLICY:MANIFEST", help="check it, but never update its lock")
        p.add_argument("allow_file", help="the TOML file of allowed crates")
        if name != "list":
            p.add_argument("pairs", nargs="+", metavar="POLICY:MANIFEST", help="a cargo-deny policy and a Cargo.toml, e.g. deny.toml:Cargo.toml")
    args = parser.parse_args(argv)
    args.now = dt.datetime.now(dt.timezone.utc)
    if args.today:
        args.now = dt.datetime.combine(dt.date.fromisoformat(args.today), args.now.timetz())
    try:
        return {"list": cmd_list, "check": cmd_check, "allow": cmd_allow, "update": cmd_update}[args.command](args, args.now.date())
    except Refused as exc:
        say(f"refused: {exc}")
        return 1
    except Cannot as exc:
        say(f"cannot {exc}")
        if getattr(args, "report", False):
            say("not checked: this build goes on, a release or mainnet build would stop")
            return 0
        return 2
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    sys.exit(main())
