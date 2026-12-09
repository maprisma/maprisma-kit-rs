#!/usr/bin/env python3
"""Shared AppImage assembly for the Maprisma apps (Flutter and Rust).

Every app's packaging/build-appimage.py repeats the same core: check the pinned
appimagetool + type2 runtime, put the desktop entry, the icon, .DirIcon and an
AppRun at the top of an AppDir, run appimagetool and write `<AppImage>.sha256`.
This file is that core, as a CLI and as an importable module (stdlib only).
What goes into usr/ stays the app's business.

    # an app that ships a release tarball (<slug>-<ver>/{app,share,LICENSE}):
    # app/ -> usr/lib/<slug>, share/ -> usr/share, AppRun starts usr/lib/<slug>/<slug>
    appimage.py from-tarball dist/maprisma-radio-0.7.1-x86_64.tar.gz \\
        --app-id com.maprisma.Radio --out dist/Maprisma-Radio-0.7.1-x86_64.AppImage \\
        [--dispatch core=usr/lib/maprisma-theme/bin/maprisma-theme-core | --apprun <own AppRun>]

    # any prepared usr/ tree (e.g. cargo release binaries laid out by the app):
    appimage.py build --usr <dir> --desktop <file.desktop> --icon <file.svg> \\
        --exec usr/bin/maprisma-llm-monitor [--default-arg=--window] [--env-paths] \\
        [--apprun <own AppRun>] --out dist/Maprisma-LLM-Monitor-0.3.4-x86_64.AppImage

    # only check that the pinned tools are there and unchanged
    appimage.py check-tools

`--tool` / `--runtime` replace the pinned files (then unchecked); the pins live
in TOOL/RUNTIME below and nowhere else. Never downloads anything.

From Python:

    sys.path.insert(0, str(<kit>/tools)); import appimage
    appimage.build(usr=..., desktop=..., icon=..., apprun=appimage.apprun('usr/bin/x'), out=...)
"""

from __future__ import annotations

import argparse
import hashlib
import os
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
from dataclasses import dataclass
from pathlib import Path, PurePosixPath

APPS = Path.home() / "Applications"
TOOL = APPS / "appimagetool-1.9.1-x86_64.AppImage"
TOOL_SHA = "ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0"
# AppImage/type2-runtime release 20251108
RUNTIME = APPS / "appimage-runtime-20251108-x86_64"
RUNTIME_SHA = "2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d"
ARCH = "x86_64"
ICON_SUFFIXES = (".svg", ".png")
_REL_RE = re.compile(r"^[A-Za-z0-9._+/-]+\Z")
_STEM_RE = re.compile(r"^[A-Za-z0-9._-]+\Z")


class AppImageError(Exception):
    pass


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def checked(path: Path, sha: str) -> Path:
    """`path` if it is a regular file with SHA-256 `sha`."""
    if not path.is_file():
        raise AppImageError(f"{path} is missing")
    if sha256(path) != sha:
        raise AppImageError(f"{path} is not the pinned file (SHA-256 differs)")
    return path


def _tool(given: Path | None, pinned: Path, sha: str) -> Path:
    if given is None or given.resolve() == pinned.resolve():
        return checked(pinned, sha)  # the pinned file is always checked, also when named explicitly
    if not given.is_file():
        raise AppImageError(f"{given} is missing")
    return given


def tools(tool: Path | None = None, runtime: Path | None = None) -> tuple[Path, Path]:
    """The pinned appimagetool + runtime (SHA-256 checked), or existing replacements (not checked)."""
    return _tool(tool, TOOL, TOOL_SHA), _tool(runtime, RUNTIME, RUNTIME_SHA)


def _relative(path: str, what: str) -> str:
    """A plain relative path inside the AppDir (no `..`, no shell specials)."""
    if not _REL_RE.match(path) or path.startswith("/") or ".." in Path(path).parts:
        raise AppImageError(f"{what} must be a plain relative path inside the AppDir: {path!r}")
    return path


def apprun(
    exec_path: str,
    default_args: list[str] | None = None,
    env_paths: bool = False,
    dispatch: dict[str, str] | None = None,
) -> str:
    """An AppRun shell script.

    exec_path     what to start, relative to the AppDir (e.g. usr/bin/maprisma-x)
    default_args  used only when the AppImage gets no arguments (e.g. ["--window"])
    env_paths     put usr/bin first on PATH and usr/share first on XDG_DATA_DIRS
    dispatch      first argument -> other program (e.g. {"core": "usr/lib/x/bin/x-core"})
    """
    lines = ["#!/bin/sh", 'here="$(dirname "$(readlink -f "$0")")"']
    if env_paths:
        lines += [
            'export PATH="$here/usr/bin:$PATH"',
            'export XDG_DATA_DIRS="$here/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"',
        ]
    for word, target in (dispatch or {}).items():
        if not re.match(r"^[A-Za-z0-9_-]+\Z", word):
            raise AppImageError(f"dispatch word must be plain: {word!r}")
        lines += [
            f'if [ "${{1:-}}" = {word} ]; then',
            "  shift",
            f'  exec "$here/{_relative(target, "dispatch target")}" "$@"',
            "fi",
        ]
    target = f'"$here/{_relative(exec_path, "exec path")}"'
    if default_args:
        lines += ['if [ "$#" -eq 0 ]; then', f"    exec {target} {shlex.join(default_args)}", "fi"]
    lines.append(f'exec {target} "$@"')
    return "\n".join(lines) + "\n"


def desktop_icon_key(desktop_text: str) -> str | None:
    """The `Icon=` value of the [Desktop Entry] group."""
    group = None
    for line in desktop_text.splitlines():
        stripped = line.strip()
        if stripped.startswith("["):
            group = stripped
        elif group == "[Desktop Entry]" and stripped.startswith("Icon="):
            return stripped[len("Icon=") :].strip()
    return None


def assemble(appdir: Path, usr: Path | None, desktop: Path, icon: Path, apprun_text: str, license_file: Path | None = None) -> None:
    """Lay out an AppDir: usr/ (copied, links kept), desktop entry, icon, .DirIcon, AppRun.

    The icon file must be named after the desktop entry's Icon= key (appimagetool
    looks for `<Icon>.svg|png` at the top).
    """
    if not desktop.is_file() or desktop.suffix != ".desktop":
        raise AppImageError(f"not a .desktop file: {desktop}")
    if not icon.is_file() or icon.suffix not in ICON_SUFFIXES:
        raise AppImageError(f"the icon must be an existing .svg or .png file: {icon}")
    key = desktop_icon_key(desktop.read_text(encoding="utf-8"))
    if key != icon.stem:
        raise AppImageError(f"{desktop.name} has Icon={key}, but the icon file is {icon.name}")
    if appdir.exists():
        raise AppImageError(f"{appdir} exists already")
    if usr is not None:
        if not usr.is_dir():
            raise AppImageError(f"no such usr/ tree: {usr}")
        shutil.copytree(usr, appdir / "usr", symlinks=True)
    else:
        appdir.mkdir(parents=True)
    if license_file is not None:
        (appdir / "usr/share").mkdir(parents=True, exist_ok=True)
        shutil.copy2(license_file, appdir / "usr/share/LICENSE")
    shutil.copy2(desktop, appdir / desktop.name)
    shutil.copy2(icon, appdir / icon.name)
    (appdir / ".DirIcon").symlink_to(icon.name)
    (appdir / "AppRun").write_text(apprun_text, encoding="utf-8")
    (appdir / "AppRun").chmod(0o755)
    for target in re.findall(r'exec "\$here/([^"]+)"', apprun_text):
        if not (appdir / target).is_file():
            raise AppImageError(f"AppRun starts {target}, which is not in the AppDir")


def pack(appdir: Path, out: Path, tool: Path, runtime: Path) -> str:
    """appimagetool AppDir -> out (replacing it), then `<out>.sha256`; returns the digest."""
    out.parent.mkdir(parents=True, exist_ok=True)
    out.unlink(missing_ok=True)
    env = {**os.environ, "ARCH": ARCH, "APPIMAGE_EXTRACT_AND_RUN": "1"}
    subprocess.run([str(tool), "--runtime-file", str(runtime), str(appdir), str(out)], env=env, check=True)
    if not out.is_file():
        raise AppImageError(f"appimagetool wrote no {out}")
    return write_sha256(out)


def appdir_name(out: Path) -> str:
    return f"{out.name.removesuffix('.AppImage')}.AppDir"


def write_sha256(path: Path) -> str:
    """`<path>.sha256` in `sha256sum` format; returns the digest."""
    digest = sha256(path)
    Path(f"{path}.sha256").write_text(f"{digest}  {path.name}\n", encoding="utf-8")
    return digest


def build(
    *,
    out: Path,
    desktop: Path,
    icon: Path,
    apprun: str,
    usr: Path | None = None,
    license_file: Path | None = None,
    tool: Path | None = None,
    runtime: Path | None = None,
) -> str:
    """Assemble in a temporary AppDir next to `out`, pack, write the checksum; returns the digest."""
    tool_path, runtime_path = tools(tool, runtime)
    out.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="appimage-", dir=out.parent) as temp:
        appdir = Path(temp) / appdir_name(out)
        assemble(appdir, usr, desktop, icon, apprun, license_file)
        return pack(appdir, out, tool_path, runtime_path)


@dataclass
class Tarball:
    slug: str
    version: str


TARBALL_RE = re.compile(r"^(?P<slug>[a-z0-9][a-z0-9-]*?)-(?P<version>\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)-x86_64\.tar\.gz\Z")


def parse_tarball_name(name: str) -> Tarball:
    match = TARBALL_RE.match(name)
    if not match:
        raise AppImageError(f"not a <slug>-<version>-x86_64.tar.gz release archive: {name}")
    return Tarball(match["slug"], match["version"])


def from_tarball(archive: Path, app_id: str, out: Path, dispatch: dict[str, str] | None = None,
                 tool: Path | None = None, runtime: Path | None = None, apprun_text: str | None = None) -> str:
    """The release-tarball layout (Maprisma, Chords, Launcher, Playground, Radio, Settings, Theme, Price Watch)."""
    meta = parse_tarball_name(archive.name)
    if not _STEM_RE.match(app_id) or app_id in (".", ".."):
        raise AppImageError(f"--app-id must be a plain name like com.maprisma.Radio: {app_id!r}")
    if not archive.is_file():
        raise AppImageError(f"{archive} is missing: build the release tarball first")
    tool_path, runtime_path = tools(tool, runtime)
    out.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="appimage-", dir=out.parent) as temp:
        extract = Path(temp) / "extract"  # its own folder: nothing in the archive can meet usr/ or the AppDir
        extract.mkdir()
        top_name = f"{meta.slug}-{meta.version}"
        with tarfile.open(archive) as tar:
            outside = [m.name for m in tar.getmembers() if (parts := PurePosixPath(m.name).parts) and parts[0] != top_name]
            if outside:
                raise AppImageError(f"{archive.name} holds entries outside {top_name}/: {', '.join(outside[:3])}")
            tar.extractall(extract, filter="data")  # refuses absolute paths, `..` and links leaving the folder
        top = extract / top_name
        for part in ("app", "share", "LICENSE"):
            if not (top / part).exists():
                raise AppImageError(f"{archive.name} has no {top.name}/{part}")
        usr = Path(temp) / "usr"
        shutil.copytree(top / "app", usr / "lib" / meta.slug, symlinks=True)
        shutil.copytree(top / "share", usr / "share", symlinks=True)
        desktop = usr / f"share/applications/{app_id}.desktop"
        icon = usr / f"share/icons/hicolor/scalable/apps/{app_id}.svg"
        text = apprun_text if apprun_text is not None else apprun(f"usr/lib/{meta.slug}/{meta.slug}", dispatch=dispatch)
        appdir = Path(temp) / appdir_name(out)
        assemble(appdir, usr, desktop, icon, text, top / "LICENSE")
        return pack(appdir, out, tool_path, runtime_path)


def _dispatch(values: list[str]) -> dict[str, str]:
    found: dict[str, str] = {}
    for value in values:
        word, sep, target = value.partition("=")
        if not sep:
            raise AppImageError(f"--dispatch wants WORD=usr/path, got {value!r}")
        found[word] = target
    return found


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)

    def tool_args(p: argparse.ArgumentParser) -> None:
        p.add_argument("--tool", type=Path, help=f"appimagetool (default: pinned {TOOL})")
        p.add_argument("--runtime", type=Path, help=f"type2 runtime (default: pinned {RUNTIME})")

    tarball = sub.add_parser("from-tarball", help="AppImage from a release tarball")
    tarball.add_argument("archive", type=Path)
    tarball.add_argument("--app-id", required=True, help="desktop file / icon name, e.g. com.maprisma.Radio")
    tarball.add_argument("--out", type=Path, required=True)
    tarball.add_argument("--dispatch", action="append", default=[], metavar="WORD=usr/path")
    tarball.add_argument("--apprun", type=Path, help="use this AppRun script as is (instead of the generated one)")
    tool_args(tarball)

    build_p = sub.add_parser("build", help="AppImage from a prepared usr/ tree")
    build_p.add_argument("--usr", type=Path, help="becomes the AppDir's usr/ (copied, links kept)")
    build_p.add_argument("--desktop", type=Path, required=True)
    build_p.add_argument("--icon", type=Path, required=True)
    build_p.add_argument("--license", type=Path, help="copied to usr/share/LICENSE")
    group = build_p.add_mutually_exclusive_group(required=True)
    group.add_argument("--exec", dest="exec_path", help="program to start, relative to the AppDir")
    group.add_argument("--apprun", type=Path, help="use this AppRun script as is")
    build_p.add_argument("--default-arg", action="append", default=[], help="argument when started without any (repeat; write --default-arg=--window)")
    build_p.add_argument("--env-paths", action="store_true", help="usr/bin on PATH, usr/share on XDG_DATA_DIRS")
    build_p.add_argument("--dispatch", action="append", default=[], metavar="WORD=usr/path")
    build_p.add_argument("--out", type=Path, required=True)
    tool_args(build_p)

    check = sub.add_parser("check-tools", help="check the pinned appimagetool + runtime")
    tool_args(check)

    args = parser.parse_args(argv)
    try:
        if args.command == "check-tools":
            tool, runtime = tools(args.tool, args.runtime)
            print(f"ok {tool}\nok {runtime}")
            return 0
        if args.command == "from-tarball":
            if args.apprun is not None and args.dispatch:
                raise AppImageError("--apprun is used as is: no --dispatch with it")
            own = args.apprun.read_text(encoding="utf-8") if args.apprun is not None else None
            digest = from_tarball(args.archive, args.app_id, args.out, _dispatch(args.dispatch), args.tool, args.runtime, own)
        else:
            if args.apprun is not None:
                if args.default_arg or args.env_paths or args.dispatch:
                    raise AppImageError("--apprun is used as is: no --default-arg/--env-paths/--dispatch with it")
                text = args.apprun.read_text(encoding="utf-8")
            else:
                text = apprun(args.exec_path, args.default_arg, args.env_paths, _dispatch(args.dispatch))
            digest = build(out=args.out, desktop=args.desktop, icon=args.icon, apprun=text, usr=args.usr,
                           license_file=args.license, tool=args.tool, runtime=args.runtime)
    except (AppImageError, OSError, tarfile.TarError, subprocess.CalledProcessError) as error:
        print(f"Error: {error}", file=sys.stderr)
        return 1
    print(f"\n{args.out}\nsha256 {digest}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
