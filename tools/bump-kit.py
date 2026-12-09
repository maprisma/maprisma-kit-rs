#!/usr/bin/env python3
"""Release maprisma-kit-rs versions and move Maprisma Rust apps onto them.

The three crates of this workspace (maprisma-kit, maprisma-kit-tray,
maprisma-kit-applet) always share one version and one tag `vX.Y.Z`. Apps
depend on them by git tag:

    maprisma-kit = { git = "https://github.com/maprisma/maprisma-kit-rs", tag = "v0.5.0" }

Every command is a dry run unless `--write` is given.

    # 1. kit: all three crate versions, the internal path-dependency version
    #    pins, Cargo.lock, the README examples and a CHANGELOG stub
    #    (then edit CHANGELOG + commit yourself)
    python3 tools/bump-kit.py release 0.5.1 [--date 2026-12-09] [--write]

    # 2. kit: create the annotated tag v0.5.1 on HEAD (never pushes)
    python3 tools/bump-kit.py tag 0.5.1 [--write]

    # 3. apps: every maprisma-kit* git dependency `tag = "vA.B.C"` -> v0.5.1 in
    #    the repos' Cargo.toml files, then a minimal Cargo.lock refresh (only the
    #    kit packages move; offline unless --online)
    python3 tools/bump-kit.py consumers 0.5.1 <repo> [<repo> ...] [--online] [--write]

Path dependencies on the kit are refused in app manifests; use a dev override
(`[patch."https://github.com/maprisma/maprisma-kit-rs"]`, best in an untracked
`.cargo/config.toml`) instead. While such an override is active, Cargo.lock is
not refreshed (it would lock the local checkout).
"""

from __future__ import annotations

import argparse
import copy
import datetime as _dt
import os
import re
import stat
import subprocess
import sys
import tempfile
import tomllib
from dataclasses import dataclass
from pathlib import Path

KIT_URL = "https://github.com/maprisma/maprisma-kit-rs"
KIT_PACKAGES = ("maprisma-kit", "maprisma-kit-tray", "maprisma-kit-applet")
DEP_TABLES = ("dependencies", "dev-dependencies", "build-dependencies", "dev_dependencies", "build_dependencies")
SKIP_DIRS = {"target", "dist", "vendor", ".git", "node_modules", "build", ".dart_tool", ".flutter-previews"}
STUB_LINE = "- TODO: describe the changes."
VERSION_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)\Z")
TAG_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)\Z")
# The kit repository, whatever the host (github, a file:// mirror, ...).
KIT_REPO_RE = re.compile(r"(?:^|[/:])maprisma-kit-rs(?:\.git)?/?\Z")
HEADER_RE = re.compile(r"^[ \t]*\[(\[)?(?P<path>[^\[\]]*)\]\]?[ \t]*\Z")
_KEY = r"""(?:[A-Za-z0-9_-]+|"(?:[^"\\]|\\.)*"|'[^']*')"""
ASSIGN_RE = re.compile(rf"^[ \t]*(?P<key>{_KEY}(?:[ \t]*\.[ \t]*{_KEY})*)[ \t]*=")
TAG_VALUE_RE = re.compile(r"""(?<![\w-])(tag[ \t]*=[ \t]*)(["'])(?P<tag>[^"'\n]*)\2""")
VERSION_VALUE_RE = re.compile(r"""(?<![\w-])(version[ \t]*=[ \t]*)(["'])(?P<version>[^"'\n]*)\2""")


class BumpError(Exception):
    pass


def parse_version(text: str) -> tuple[int, int, int]:
    match = VERSION_RE.match(text)
    if not match:
        raise BumpError(f"not a plain X.Y.Z version: {text!r}")
    return (int(match[1]), int(match[2]), int(match[3]))


def parse_tag(text: str) -> tuple[int, int, int] | None:
    match = TAG_RE.match(text)
    return (int(match[1]), int(match[2]), int(match[3])) if match else None


def is_kit_url(url: object) -> bool:
    return isinstance(url, str) and bool(KIT_REPO_RE.search(url.split("?")[0].split("#")[0]))


# --- text helpers ----------------------------------------------------------


def split_eol(text: str) -> tuple[list[str], str, bool]:
    """Lines without endings, the file's line ending, and whether it ended with one."""
    eol = "\r\n" if "\r\n" in text else "\n"
    body = text.replace("\r\n", "\n")
    trailing = body.endswith("\n")
    lines = body.split("\n")
    if trailing:
        lines.pop()
    return lines, eol, trailing


def join_eol(lines: list[str], eol: str, trailing: bool) -> str:
    return eol.join(lines) + (eol if trailing else "")


def read_text(path: Path) -> str:
    try:
        return path.read_bytes().decode("utf-8")
    except (OSError, UnicodeDecodeError) as error:
        raise BumpError(f"cannot read {path}: {error}") from error


def parse_toml(text: str, where: str) -> dict:
    try:
        return tomllib.loads(text)
    except tomllib.TOMLDecodeError as error:
        raise BumpError(f"{where}: not valid TOML: {error}") from error


def atomic_write(path: Path, text: str) -> None:
    """Write via a sibling temp file + fsync + os.replace, keeping the file mode."""
    mode = stat.S_IMODE(path.stat().st_mode) if path.exists() else 0o644
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.", suffix=".tmp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="") as handle:
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(tmp, mode)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except FileNotFoundError:
            pass
        raise


def code_part(line: str) -> str:
    """The line up to a `#` comment that is outside strings."""
    quote = None
    i = 0
    while i < len(line):
        char = line[i]
        if quote == '"':
            if char == "\\":
                i += 1
            elif char == '"':
                quote = None
        elif quote == "'":
            if char == "'":
                quote = None
        elif char in "\"'":
            quote = char
        elif char == "#":
            return line[:i]
        i += 1
    return line


def split_key(text: str) -> tuple[str, ...]:
    """`target.'cfg(unix)'.dependencies` -> ('target', 'cfg(unix)', 'dependencies')."""
    parts: list[str] = []
    rest = text.strip(" \t")
    while rest:
        if rest[0] == '"':
            match = re.match(r'"((?:[^"\\]|\\.)*)"', rest)
            if not match:
                raise BumpError(f"cannot read the key {text!r}")
            parts.append(match[1].encode("utf-8").decode("unicode_escape") if "\\" in match[1] else match[1])
        elif rest[0] == "'":
            match = re.match(r"'([^']*)'", rest)
            if not match:
                raise BumpError(f"cannot read the key {text!r}")
            parts.append(match[1])
        else:
            match = re.match(r"[A-Za-z0-9_-]+", rest)
            if not match:
                raise BumpError(f"cannot read the key {text!r}")
            parts.append(match[0])
        rest = rest[match.end() :].lstrip(" \t")
        if rest.startswith("."):
            rest = rest[1:].lstrip(" \t")
        elif rest:
            raise BumpError(f"cannot read the key {text!r}")
    return tuple(parts)


def dep_table_kind(path: tuple[str, ...]) -> bool:
    """True for [dependencies]-like tables: top level, [target.X.*] and [workspace.dependencies]."""
    if not path or path[-1] not in DEP_TABLES:
        return False
    return len(path) == 1 or (len(path) == 3 and path[0] == "target") or path == ("workspace", "dependencies")


# --- finding kit dependencies ----------------------------------------------


@dataclass
class KitDep:
    table: tuple[str, ...]  # e.g. ('dependencies',) or ('target', 'cfg(unix)', 'dependencies')
    key: str  # the key in the table (may be a rename)
    package: str  # the crate name
    tag: str | None
    path: str | None
    spec: dict

    @property
    def where(self) -> str:
        return ".".join(self.table + (self.key,))


def iter_dep_tables(doc: dict):
    for name in DEP_TABLES:
        if isinstance(doc.get(name), dict):
            yield (name,), doc[name]
    workspace = doc.get("workspace")
    if isinstance(workspace, dict) and isinstance(workspace.get("dependencies"), dict):
        yield ("workspace", "dependencies"), workspace["dependencies"]
    target = doc.get("target")
    if isinstance(target, dict):
        for cfg, tables in target.items():
            if isinstance(tables, dict):
                for name in DEP_TABLES:
                    if isinstance(tables.get(name), dict):
                        yield ("target", cfg, name), tables[name]


def find_kit_deps(doc: dict, where: str) -> list[KitDep]:
    """Kit dependencies in the manifest's dependency tables; raises on unusable ones.

    Override tables ([patch.*], [replace]) are not dependency tables and are left alone.
    """
    found: list[KitDep] = []
    for table, deps in iter_dep_tables(doc):
        for key, spec in deps.items():
            if isinstance(spec, str):
                if key in KIT_PACKAGES:
                    raise BumpError(f"{where}: {'.'.join(table)}.{key} = {spec!r} is a registry dependency; the kit is only on git")
                continue
            if not isinstance(spec, dict):
                continue
            package = spec.get("package", key)
            if package not in KIT_PACKAGES and not is_kit_url(spec.get("git")):
                continue
            dep = KitDep(table, key, package, spec.get("tag"), spec.get("path"), spec)
            name = f"{where}: {dep.where}"
            if spec.get("workspace") is True:
                continue  # inherits [workspace.dependencies], which is rewritten there
            if package not in KIT_PACKAGES:
                raise BumpError(f"{name}: unknown crate {package!r} from the kit repository")
            if dep.path is not None:
                raise BumpError(
                    f"{name} is a path dependency; use a dev override "
                    f'([patch."{KIT_URL}"] in .cargo/config.toml) and keep the git tag in Cargo.toml'
                )
            if "git" not in spec:
                raise BumpError(f"{name} is not a git dependency on {KIT_URL}")
            if not is_kit_url(spec["git"]):
                raise BumpError(f"{name} points at {spec['git']!r}, not at {KIT_URL}")
            if "rev" in spec or "branch" in spec or dep.tag is None:
                raise BumpError(f'{name} is not pinned by `tag = "vX.Y.Z"` (rev/branch); switch it to a tag by hand')
            if parse_tag(dep.tag) is None:
                raise BumpError(f"{name}: tag {dep.tag!r} is not vX.Y.Z")
            found.append(dep)
    return found


def _locate_entries(lines: list[str], where: str) -> dict[tuple[tuple[str, ...], str], tuple[int, int]]:
    """(table, key) -> (first line, end line) of every entry in a dependency table.

    `[dependencies.name]` sub-tables map (('dependencies',), 'name') to the table body.
    """
    spans: dict[tuple[tuple[str, ...], str], tuple[int, int]] = {}
    table: tuple[str, ...] = ()
    open_entry: tuple[tuple[tuple[str, ...], str], int] | None = None

    def close(end: int) -> None:
        nonlocal open_entry
        if open_entry is not None:
            spans[open_entry[0]] = (open_entry[1], end)
            open_entry = None

    for i, line in enumerate(lines):
        code = code_part(line)
        header = HEADER_RE.match(code)
        if header:
            close(i)
            table = split_key(header["path"])
            if len(table) >= 2 and dep_table_kind(table[:-1]):
                open_entry = ((table[:-1], table[-1]), i + 1)
            continue
        assign = ASSIGN_RE.match(code)
        if assign and dep_table_kind(table):
            close(i)
            key = split_key(assign["key"])
            if len(key) != 1:
                continue  # dotted keys: the tomllib cross-check refuses kit entries written so
            open_entry = ((table, key[0]), i)
    close(len(lines))
    return spans


def _replace_in_span(lines: list[str], span: tuple[int, int], pattern: re.Pattern, group: str, value: str, what: str) -> bool:
    """Replace the single `pattern` value inside lines[span] (outside comments)."""
    hits = []
    for i in range(*span):
        code = code_part(lines[i])
        hits.extend((i, m) for m in pattern.finditer(code))
    if len(hits) != 1:
        raise BumpError(f"{what}: found {len(hits)} `{group} =` values; edit it by hand")
    i, match = hits[0]
    if match[group] == value:
        return False
    lines[i] = lines[i][: match.start(group)] + value + lines[i][match.end(group) :]
    return True


def rewrite_consumer(text: str, version: str, where: str, allow_downgrade: bool = False) -> tuple[str, list[str]]:
    """Return (new text, change notes) for one app Cargo.toml."""
    doc = parse_toml(text, where)
    deps = find_kit_deps(doc, where)
    if not deps:
        return text, []
    new = parse_version(version)
    tag = f"v{version}"
    lines, eol, trailing = split_eol(text)
    spans = _locate_entries(lines, where)
    expected = copy.deepcopy(doc)
    notes: list[str] = []
    for dep in deps:
        current = parse_tag(dep.tag or "")
        if current is not None and current > new and not allow_downgrade:
            raise BumpError(f"{where}: {dep.where} is at {dep.tag}, newer than {tag} (--allow-downgrade to force)")
        span = spans.get((dep.table, dep.key))
        if span is None:
            raise BumpError(f"{where}: cannot find the line(s) of {dep.where}; edit it by hand")
        if _replace_in_span(lines, span, TAG_VALUE_RE, "tag", tag, f"{where}: {dep.where}"):
            notes.append(f"{dep.where}: {dep.tag} -> {tag}")
        node = expected
        for part in dep.table:
            node = node[part]
        node[dep.key]["tag"] = tag
    new_text = join_eol(lines, eol, trailing)
    if parse_toml(new_text, where) != expected:
        raise BumpError(f"{where}: the line edit changed more than the kit tags; edit it by hand")
    return (text, []) if new_text == text else (new_text, notes)


def find_manifests(targets: list[Path], kit_root: Path) -> list[Path]:
    """Resolved, de-duplicated regular Cargo.toml files (never the kit's own)."""
    found: list[Path] = []
    kit_root = kit_root.resolve()
    for target in targets:
        if target.is_file():
            if target.name != "Cargo.toml":
                raise BumpError(f"not a Cargo.toml file: {target}")
            candidates = [target]
        elif target.is_dir():
            candidates = []
            for root, dirs, files in os.walk(target):
                dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
                if "Cargo.toml" in files:
                    manifest = Path(root) / "Cargo.toml"
                    if manifest.is_file():
                        candidates.append(manifest)
        else:
            raise BumpError(f"no such file or directory: {target}")
        for manifest in candidates:
            resolved = manifest.resolve()
            if resolved == kit_root or kit_root in resolved.parents:
                continue  # the kit's own manifests belong to `release`
            if resolved not in found:
                found.append(resolved)
    return found


# --- Cargo.lock ------------------------------------------------------------


def _run(argv: list[str], cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(argv, cwd=cwd, capture_output=True, text=True, check=False)


def workspace_root(manifest: Path) -> Path:
    """Directory of the workspace root manifest (where Cargo.lock lives)."""
    result = _run(["cargo", "locate-project", "--workspace", "--message-format", "plain", "--offline", "--manifest-path", str(manifest)], cwd=manifest.parent)
    if result.returncode == 0 and result.stdout.strip():
        return Path(result.stdout.strip()).resolve().parent
    # Fallback (cargo cannot load the workspace): the nearest folder with a Cargo.lock.
    for folder in [manifest.parent, *manifest.parent.parents]:
        if (folder / "Cargo.lock").is_file():
            return folder
    return manifest.parent


def cargo_home() -> Path:
    return Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")


def replaces_kit(key: str) -> bool:
    """A [replace] key (`name:version` or `<git url>#name:version`) that names a kit crate."""
    url, _, spec = key.rpartition("#")
    return spec.split(":")[0] in KIT_PACKAGES or (bool(url) and is_kit_url(url))


def has_kit_override(doc: dict) -> bool:
    return any(is_kit_url(url) for url in doc.get("patch") or {}) or any(replaces_kit(key) for key in doc.get("replace") or {})


def kit_overrides(root: Path) -> list[Path]:
    """Cargo config files read for `root` (cargo runs there) and its workspace manifest
    that [patch] or [replace] the kit."""
    hits: list[Path] = []
    candidates = [folder / ".cargo" / name for folder in [root, *root.parents] for name in ("config.toml", "config")]
    candidates += [cargo_home() / "config.toml", cargo_home() / "config", root / "Cargo.toml"]
    seen: set[Path] = set()
    for path in candidates:
        if not path.is_file() or path.resolve() in seen:
            continue
        seen.add(path.resolve())
        try:
            doc = tomllib.loads(path.read_text(encoding="utf-8"))
        except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError):
            continue
        if has_kit_override(doc):
            hits.append(path)
    return hits


def tag_cached(tag: str) -> bool:
    """Whether cargo's git cache already has the kit tag (an offline lock refresh can work)."""
    db = cargo_home() / "git" / "db"
    if not db.is_dir():
        return False
    for repo in db.glob("maprisma-kit-rs-*"):
        if _run(["git", "-C", str(repo), "rev-parse", "--verify", "--quiet", f"refs/remotes/origin/tags/{tag}"]).returncode == 0:
            return True
    return False


def lock_packages(text: str) -> dict[tuple[str, str, str], None]:
    doc = parse_toml(text, "Cargo.lock")
    return {(p.get("name", ""), p.get("version", ""), p.get("source", "")): None for p in doc.get("package", [])}


def lock_report(old: str, new: str, version: str) -> tuple[list[str], list[str]]:
    """(notes, problems) comparing two Cargo.lock texts after a kit move."""
    before, after = lock_packages(old), lock_packages(new)
    notes: list[str] = []
    problems: list[str] = []
    tag_re = re.compile(rf"[?&]tag=v{re.escape(version)}(?=[&#]|\Z)")
    for name, ver, source in after:
        if name not in KIT_PACKAGES:
            continue
        if not source:
            problems.append(f"{name} {ver} is locked from a local path (a dev override leaked into Cargo.lock)")
        elif not (source.startswith("git+") and is_kit_url(source[4:])):
            problems.append(f"{name} {ver} is locked from {source}, not from the kit repository")
        elif ver != version or not tag_re.search(source):
            problems.append(f"{name} {ver} is still locked from {source}")
    added = [p for p in after if p not in before]
    removed = [p for p in before if p not in after]
    for name, ver, _ in removed:
        if name not in KIT_PACKAGES:
            notes.append(f"lock: removed {name} {ver}")
    for name, ver, _ in added:
        notes.append(f"lock: {name} {ver}" if name in KIT_PACKAGES else f"lock: added {name} {ver} (new kit dependency)")
    return notes, problems


def refresh_lock(root: Path, version: str, online: bool) -> tuple[bool, list[str]]:
    """Let cargo re-resolve only what the manifests changed (the kit packages).

    `cargo update --workspace` unlocks only the workspace's own crates, keeps every
    locked package and resolves the changed kit git dependencies; it needs no crate
    sources (unlike `cargo metadata`). `cargo update -p maprisma-kit` is not used: it
    re-resolves more than the kit and fails on unrelated unpinned git dependencies.
    """
    lock = root / "Cargo.lock"
    old = read_text(lock)
    argv = ["cargo", "update", "--workspace", "--manifest-path", str(root / "Cargo.toml")]
    # cargo reads .cargo/config.toml from its working folder: run it in the workspace
    result = _run(argv + ["--offline"], cwd=root)
    if result.returncode != 0 and online:
        result = _run(argv, cwd=root)
    if result.returncode != 0:
        last = [line for line in result.stderr.strip().splitlines() if line.strip()][:3]
        hint = "rerun with --online" if not online else "see the cargo error"
        return False, [f"cargo could not refresh it ({hint}): " + " | ".join(last)]
    notes, problems = lock_report(old, read_text(lock), version)
    if problems:
        return False, problems + notes
    return True, notes


def lock_is_stale(lock: Path, version: str) -> bool:
    """Whether a Cargo.lock still holds a kit package that is not at `version`."""
    text = read_text(lock)
    return bool(lock_report(text, text, version)[1])


def cmd_consumers(args: argparse.Namespace) -> int:
    version = args.version
    parse_version(version)
    tag = f"v{version}"
    plans: list[tuple[Path, str, list[str]]] = []
    users: list[Path] = []  # every manifest with a kit dependency, changed or not
    for manifest in find_manifests(args.paths, args.kit_root):
        text = read_text(manifest)
        new_text, notes = rewrite_consumer(text, version, str(manifest), args.allow_downgrade)
        if new_text != text:
            plans.append((manifest, new_text, notes))
        if new_text != text or find_kit_deps(parse_toml(text, str(manifest)), str(manifest)):
            users.append(manifest)
    # Everything is planned (and every error raised) before the first write.
    if _run(["git", "-C", str(args.kit_root), "rev-parse", "--verify", "--quiet", f"refs/tags/{tag}"]).returncode != 0:
        print(f"Warning: the kit checkout {args.kit_root} has no tag {tag} yet.", file=sys.stderr)
    changed_roots: set[Path] = set()
    for manifest, new_text, notes in plans:
        print(f"{'Updated' if args.write else 'Would update'} {manifest}")
        for note in notes:
            print(f"    {note}")
        if args.write:
            atomic_write(manifest, new_text)
        changed_roots.add(workspace_root(manifest))
    # Locks of changed workspaces, and locks a failed earlier run left behind.
    roots: list[Path] = []
    for manifest in users:
        root = workspace_root(manifest)
        lock = root / "Cargo.lock"
        if root in roots:
            continue
        if root in changed_roots or (lock.is_file() and lock_is_stale(lock, version)):
            roots.append(root)
    if not plans and not roots:
        print("No maprisma-kit dependencies needed updating.")
        return 0
    failed = 0
    cached = tag_cached(tag)
    for root in roots:
        lock = root / "Cargo.lock"
        if not lock.is_file():
            print(f"No Cargo.lock in {root}: nothing to lock.")
            continue
        overrides = kit_overrides(root)
        if overrides:
            failed += 1 if args.write else 0
            print(f"Skipped {lock}: a kit dev override is active ({', '.join(map(str, overrides))}); "
                  "remove it, then run `cargo update --workspace` there.")
            continue
        if not args.write:
            how = "offline (tag in cargo's git cache)" if cached else "needs the network (--online): tag not in cargo's git cache"
            print(f"Would refresh {lock}: {how}")
            continue
        ok, notes = refresh_lock(root, version, args.online)
        print(f"{'Refreshed' if ok else 'Not refreshed:'} {lock}")
        for note in notes:
            print(f"    {note}")
        failed += 0 if ok else 1
    if not args.write:
        print(f"Dry run: {len(plans)} Cargo.toml file(s) and {len(roots)} Cargo.lock file(s) would change. Add --write to apply.")
    return 1 if failed else 0


# --- kit release + tag -----------------------------------------------------


@dataclass
class Member:
    name: str
    manifest: Path


def kit_members(root: Path, read=None) -> list[Member]:
    """The workspace's crates, from the root manifest's [workspace] members."""
    read = read or (lambda rel: read_text(root / rel))
    doc = parse_toml(read("Cargo.toml"), "Cargo.toml")
    members = (doc.get("workspace") or {}).get("members") or ["."]
    found: list[Member] = []
    for member in members:
        rel = Path(member) / "Cargo.toml"
        rel_str = "Cargo.toml" if member in (".", "") else rel.as_posix()
        package = parse_toml(read(rel_str), rel_str).get("package") or {}
        found.append(Member(package.get("name", ""), Path(rel_str)))
    names = sorted(m.name for m in found)
    if names != sorted(KIT_PACKAGES):
        raise BumpError(f"workspace members are {names}, expected {sorted(KIT_PACKAGES)}")
    return found


def set_package_version(text: str, version: str, where: str) -> tuple[str, str]:
    """(new text, old version) with [package] version set; internal kit path pins too."""
    doc = parse_toml(text, where)
    current = (doc.get("package") or {}).get("version")
    if not isinstance(current, str):
        raise BumpError(f"{where}: no [package] version (version.workspace is not supported)")
    lines, eol, trailing = split_eol(text)
    headers = [(i, split_key(m["path"])) for i, line in enumerate(lines) if (m := HEADER_RE.match(code_part(line)))]
    span_start = next((i + 1 for i, path in headers if path == ("package",)), None)
    if span_start is None:
        raise BumpError(f"{where}: no [package] table")
    end = next((i for i, _ in headers if i >= span_start), len(lines))
    # only the top-level `version =` key of [package] (not e.g. inside metadata)
    for j in range(span_start, end):
        assign = ASSIGN_RE.match(code_part(lines[j]))
        if assign and split_key(assign["key"]) == ("version",):
            _replace_in_span(lines, (j, j + 1), VERSION_VALUE_RE, "version", version, f"{where}: [package] version")
            break
    else:
        raise BumpError(f"{where}: no `version =` line in [package]")
    expected = copy.deepcopy(doc)
    expected["package"]["version"] = version
    # internal path dependencies on the kit crates carry `version = "X.Y.Z"` too
    spans = _locate_entries(lines, where)
    for table_path, deps in iter_dep_tables(doc):
        for key, spec in deps.items():
            if isinstance(spec, str) and key in KIT_PACKAGES:
                raise BumpError(f"{where}: {'.'.join(table_path)}.{key} = {spec!r} must be a path dependency with a version pin")
            if isinstance(spec, dict) and spec.get("package", key) in KIT_PACKAGES and "path" in spec:
                if "version" not in spec:
                    raise BumpError(f"{where}: {'.'.join(table_path)}.{key} is a path dependency without a version pin")
                span = spans.get((table_path, key))
                if span is None:
                    raise BumpError(f"{where}: cannot find the line(s) of {'.'.join(table_path)}.{key}")
                _replace_in_span(lines, span, VERSION_VALUE_RE, "version", version, f"{where}: {key} pin")
                node = expected
                for part in table_path:
                    node = node[part]
                node[key]["version"] = version
    new_text = join_eol(lines, eol, trailing)
    if parse_toml(new_text, where) != expected:
        raise BumpError(f"{where}: the line edit changed more than the versions; edit it by hand")
    return new_text, current


def set_lock_versions(text: str, version: str) -> str:
    """Cargo.lock: the workspace's own kit packages (no `source`) at `version`."""
    lines, eol, trailing = split_eol(text)
    blocks: list[tuple[int, int]] = []
    starts = [i for i, line in enumerate(lines) if line.strip() == "[[package]]"]
    for n, start in enumerate(starts):
        end = starts[n + 1] if n + 1 < len(starts) else len(lines)
        blocks.append((start, next((j for j in range(start + 1, end) if HEADER_RE.match(lines[j])), end)))
    changed = 0
    for start, end in blocks:
        body = {m[1]: (j, m[2]) for j in range(start + 1, end) if (m := re.match(r'^(\w+) = "(.*)"\Z', lines[j]))}
        if body.get("name", (0, ""))[1] in KIT_PACKAGES and "source" not in body and "version" in body:
            lines[body["version"][0]] = f'version = "{version}"'
            changed += 1
    doc_old = parse_toml(text, "Cargo.lock")
    own = [p for p in doc_old.get("package", []) if p.get("name") in KIT_PACKAGES and "source" not in p]
    if changed != len(own) or changed != len(KIT_PACKAGES):
        raise BumpError(f"Cargo.lock: found {changed} of the {len(KIT_PACKAGES)} kit packages; fix it by hand")
    return join_eol(lines, eol, trailing)


README_DEP_RE = re.compile(r"""^(?P<name>maprisma-kit(?:-tray|-applet)?)[ \t]*=[ \t]*\{.*maprisma-kit-rs""")


def readme_tags(text: str, old: str, new: str) -> str:
    """README examples: kit dependency lines at the current tag move to the new tag."""
    lines, eol, trailing = split_eol(text)
    for i, line in enumerate(lines):
        if README_DEP_RE.match(line):
            lines[i] = re.sub(rf"""(tag[ \t]*=[ \t]*")v{re.escape(old)}(")""", rf"\g<1>v{new}\g<2>", line)
    return join_eol(lines, eol, trailing)


def changelog_section(text: str, version: str) -> str | None:
    text = text.replace("\r\n", "\n")
    match = re.search(rf"^## \[{re.escape(version)}\][^\n]*\n", text, re.MULTILINE)
    if not match:
        return None
    following = re.search(r"^## \[", text[match.end() :], re.MULTILINE)
    return text[match.end() : match.end() + following.start()] if following else text[match.end() :]


def changelog_stub(text: str, version: str, date: str) -> str:
    if changelog_section(text, version) is not None:
        return text
    eol = "\r\n" if "\r\n" in text else "\n"
    stub = f"## [{version}] - {date}{eol}{eol}### Changed{eol}{eol}{STUB_LINE}{eol}{eol}"
    match = re.search(r"^## \[", text, re.MULTILINE)
    if match:
        return text[: match.start()] + stub + text[match.start() :]
    return text.rstrip("\r\n") + eol + eol + stub


def cmd_release(args: argparse.Namespace) -> int:
    version = args.version
    new = parse_version(version)
    root: Path = args.kit_root
    for rel in ("Cargo.toml", "Cargo.lock", "CHANGELOG.md"):
        if not (root / rel).is_file():
            raise BumpError(f"missing {root / rel}")
    plans: list[tuple[Path, str, str]] = []
    olds: set[str] = set()
    for member in kit_members(root):
        path = root / member.manifest
        text = read_text(path)
        new_text, current = set_package_version(text, version, str(path))
        if parse_version(current) > new:
            raise BumpError(f"{version} is older than the current {current} of {member.name}")
        olds.add(current)
        plans.append((path, text, new_text))
    lock = root / "Cargo.lock"
    text = read_text(lock)
    plans.append((lock, text, set_lock_versions(text, version)))
    readme = root / "README.md"
    if readme.is_file():
        text = read_text(readme)
        new_text = text
        for old in olds:
            new_text = readme_tags(new_text, old, version)
        plans.append((readme, text, new_text))
    date = args.date or _dt.date.today().isoformat()
    changelog = root / "CHANGELOG.md"
    text = read_text(changelog)
    plans.append((changelog, text, changelog_stub(text, version, date)))
    for path, old, new_text in plans:
        if old == new_text:
            continue
        print(f"{'Updated' if args.write else 'Would update'} {path}")
        if args.write:
            atomic_write(path, new_text)
    if not args.write:
        print("Dry run. Add --write to apply.")
    else:
        print(f"Next: edit CHANGELOG.md, commit, then `tools/bump-kit.py tag {version} --write`.")
    return 0


def _git(root: Path, *argv: str) -> subprocess.CompletedProcess[str]:
    return _run(["git", "-C", str(root), *argv])


def head_problems(root: Path, version: str) -> list[str]:
    """What in HEAD does not match `version` (crates, pins, Cargo.lock, CHANGELOG)."""
    problems: list[str] = []

    def show(rel: str) -> str:
        shown = _git(root, "show", f"HEAD:{rel}")
        if shown.returncode != 0:
            raise BumpError(f"HEAD has no {rel}")
        return shown.stdout

    try:
        members = kit_members(root, show)
    except BumpError as error:
        return [str(error)]
    for member in members:
        doc = parse_toml(show(member.manifest.as_posix()), member.manifest.as_posix())
        current = (doc.get("package") or {}).get("version")
        if current != version:
            problems.append(f"{member.name} version in HEAD is {current}, not {version}")
        for table, deps in iter_dep_tables(doc):
            for key, spec in deps.items():
                if isinstance(spec, str) and key in KIT_PACKAGES:
                    problems.append(f"{member.name}: {'.'.join(table)}.{key} = {spec!r} must be a path dependency inside the kit")
                elif isinstance(spec, dict) and spec.get("package", key) in KIT_PACKAGES:
                    if "path" not in spec:
                        problems.append(f"{member.name}: {'.'.join(table)}.{key} must be a path dependency inside the kit")
                    elif spec.get("version") != version:
                        problems.append(f"{member.name}: {'.'.join(table)}.{key} pins {spec.get('version')}, not {version}")
    try:
        lock = parse_toml(show("Cargo.lock"), "Cargo.lock")
        own = {p.get("name"): p.get("version") for p in lock.get("package", []) if p.get("name") in KIT_PACKAGES and "source" not in p}
        for name in KIT_PACKAGES:
            if name not in own:
                problems.append(f"Cargo.lock in HEAD has no {name} entry")
            elif own[name] != version:
                problems.append(f"Cargo.lock in HEAD has {name} {own[name]}, not {version}")
    except BumpError as error:
        problems.append(str(error))
    section = changelog_section(_git(root, "show", "HEAD:CHANGELOG.md").stdout, version)
    if section is None:
        problems.append(f"CHANGELOG.md in HEAD has no [{version}] section")
    elif STUB_LINE in section or not section.strip():
        problems.append(f"CHANGELOG.md [{version}] still holds the TODO stub; describe the changes")
    return problems


def cmd_tag(args: argparse.Namespace) -> int:
    version = args.version
    parse_version(version)
    root: Path = args.kit_root
    tag = f"v{version}"
    status = _git(root, "status", "--porcelain")
    if status.returncode != 0:
        raise BumpError(f"{root} is not a git checkout")
    problems: list[str] = []
    if status.stdout.strip():
        problems.append("working tree is not clean")
    problems += head_problems(root, version)
    if _git(root, "rev-parse", "--verify", "--quiet", f"refs/tags/{tag}").returncode == 0:
        problems.append(f"tag {tag} already exists")
    if problems:
        for problem in problems:
            print(f"Error: {problem}", file=sys.stderr)
        return 1
    message = f"maprisma-kit {version}" + (f": {args.message}" if args.message else "")
    if not args.write:
        print(f"Would run: git tag -a {tag} -m {message!r} (on HEAD). Add --write to tag.")
        return 0
    result = _git(root, "tag", "-a", tag, "-m", message)
    if result.returncode != 0:
        raise BumpError(f"git tag failed: {result.stderr.strip()}")
    print(f"Tagged {tag}. Not pushed: run `git push origin {tag}` (and the branch) yourself.")
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--kit-root", type=Path, default=Path(__file__).resolve().parent.parent, help=argparse.SUPPRESS)
    sub = parser.add_subparsers(dest="command", required=True)

    release = sub.add_parser("release", help="bump the three crate versions + pins + Cargo.lock + CHANGELOG stub")
    release.add_argument("version")
    release.add_argument("--date", help="CHANGELOG date (default today)")
    release.add_argument("--write", action="store_true")
    release.set_defaults(func=cmd_release)

    tag = sub.add_parser("tag", help="create the annotated tag vX.Y.Z on HEAD (no push)")
    tag.add_argument("version")
    tag.add_argument("-m", "--message", help="short summary after `maprisma-kit X.Y.Z: `")
    tag.add_argument("--write", action="store_true")
    tag.set_defaults(func=cmd_tag)

    consumers = sub.add_parser("consumers", help="move app Cargo.toml kit tags to vX.Y.Z + refresh Cargo.lock")
    consumers.add_argument("version")
    consumers.add_argument("paths", nargs="+", type=Path)
    consumers.add_argument("--online", action="store_true", help="let cargo fetch the tag if it is not cached")
    consumers.add_argument("--allow-downgrade", action="store_true", help="allow moving to an older tag")
    consumers.add_argument("--write", action="store_true")
    consumers.set_defaults(func=cmd_consumers)
    return parser


def main(argv: list[str]) -> int:
    args = build_parser().parse_args(argv)
    try:
        return args.func(args)
    except BumpError as error:
        print(f"Error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
