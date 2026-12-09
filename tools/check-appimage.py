#!/usr/bin/env python3
"""Check that Maprisma apps carry a byte-identical copy of the kit's tools/appimage.py.

Each app keeps a copy of the shared AppImage core next to its own packaging script:

    <app>/packaging/appimage.py        byte-identical copy of <kit>/tools/appimage.py
    <app>/packaging/build-appimage.py  thin caller with the app's own values

This tool takes app repos (or their packaging/ folders) and reports, per app, whether the
copy is there and byte-identical to the kit's:

    python3 tools/check-appimage.py /mnt/Data/Projects/maprisma-radio /mnt/Data/Projects/maprisma-home
    python3 tools/check-appimage.py --write <repos...>     # copy the kit's file over (new or differing)

Exit status 1 when a copy differs or is a symlink, or when an app has
packaging/build-appimage.py but no packaging/appimage.py ("missing"); 2 for bad arguments.
An app without build-appimage.py and without a copy is only reported ("unused").
With --write, differing, symlinked and missing copies are (re)written first and then count as same.
"""

from __future__ import annotations

import argparse
import os
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

KIT_ROOT = Path(__file__).resolve().parent.parent
NAME = "appimage.py"
CALLER = "build-appimage.py"

SAME = "same"
DIFFERS = "differs"
MISSING = "missing"
SYMLINK = "symlink"
UNUSED = "unused"
WRITTEN = "written"
BAD = (DIFFERS, MISSING, SYMLINK)


class CheckError(Exception):
    pass


@dataclass
class AppReport:
    packaging: Path
    status: str
    before: str | None = None  # the status before --write

    @property
    def failed(self) -> bool:
        return self.status in BAD


def kit_file(kit_root: Path = KIT_ROOT) -> bytes:
    path = kit_root / "tools" / NAME
    if not path.is_file() or path.is_symlink():
        raise CheckError(f"kit file missing: {path}")
    return path.read_bytes()


def packaging_dirs(targets: list[Path]) -> list[Path]:
    """The packaging/ folder of every target (a target may itself be one), de-duplicated."""
    found: list[Path] = []
    for target in targets:
        if not target.is_dir():
            raise CheckError(f"no such folder: {target}")
        packaging = target if target.name == "packaging" else target / "packaging"
        if not packaging.is_dir() or packaging.is_symlink():
            raise CheckError(f"no packaging/ folder in {target}")
        resolved = packaging.resolve()
        if resolved not in found:
            found.append(resolved)
    return found


def check_app(packaging: Path, canonical: bytes) -> AppReport:
    path = packaging / NAME
    if path.is_symlink():
        return AppReport(packaging, SYMLINK)
    if not path.exists():
        return AppReport(packaging, MISSING if (packaging / CALLER).is_file() else UNUSED)
    if not path.is_file():
        return AppReport(packaging, DIFFERS)
    return AppReport(packaging, SAME if path.read_bytes() == canonical else DIFFERS)


def write_copy(packaging: Path, canonical: bytes, mode: int) -> None:
    """Replace packaging/appimage.py atomically with the kit's bytes (a symlink is replaced, not followed)."""
    path = packaging / NAME
    if path.exists() and not path.is_symlink() and not path.is_file():
        raise CheckError(f"{path} is not a file")
    fd, temp = tempfile.mkstemp(prefix=".appimage-", suffix=".py", dir=packaging)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(canonical)
        os.chmod(temp, mode)
        os.replace(temp, path)
    except BaseException:
        Path(temp).unlink(missing_ok=True)
        raise


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("targets", nargs="+", type=Path, help="app repos or their packaging/ folders")
    parser.add_argument("--write", action="store_true", help="copy the kit's file into apps where it differs or is missing")
    parser.add_argument("--kit", type=Path, default=KIT_ROOT, help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    try:
        canonical = kit_file(args.kit)
        dirs = packaging_dirs(args.targets)
    except CheckError as e:
        print(f"check-appimage: {e}", file=sys.stderr)
        return 2
    mode = (args.kit / "tools" / NAME).stat().st_mode & 0o777
    failed = False
    same = 0
    for packaging in dirs:
        report = check_app(packaging, canonical)
        if args.write and report.failed:
            try:
                write_copy(packaging, canonical, mode)
            except (CheckError, OSError) as e:
                print(f"check-appimage: {e}", file=sys.stderr)
            else:
                report = AppReport(packaging, SAME, before=report.status)
        failed |= report.failed
        same += report.status == SAME
        cell = f"{WRITTEN} (was {report.before})" if report.before else report.status
        print(f"{'FAIL' if report.failed else 'ok  '}  {packaging}: {NAME} {cell}")
    print(f"{len(dirs)} app(s): {NAME} identical in {same}/{len(dirs)}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
