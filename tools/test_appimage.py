"""Tests for tools/appimage.py. Run: python3 -m unittest discover -s tools -p 'test_*.py'

appimagetool is replaced by a fake that records the AppDir it was given, so no
real AppImage is built (a real one needs the pinned tools in ~/Applications).
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import unittest
from pathlib import Path
from unittest import mock

_SPEC = importlib.util.spec_from_file_location("appimage", Path(__file__).with_name("appimage.py"))
appimage = importlib.util.module_from_spec(_SPEC)
assert _SPEC.loader is not None
sys.modules["appimage"] = appimage
_SPEC.loader.exec_module(appimage)

# The AppRun texts the apps' build-appimage.py scripts write today.
RADIO_APPRUN = '''#!/bin/sh
here="$(dirname "$(readlink -f "$0")")"
exec "$here/usr/lib/maprisma-radio/maprisma-radio" "$@"
'''
THEME_APPRUN = '''#!/bin/sh
here="$(dirname "$(readlink -f "$0")")"
if [ "${1:-}" = core ]; then
  shift
  exec "$here/usr/lib/maprisma-theme/bin/maprisma-theme-core" "$@"
fi
exec "$here/usr/lib/maprisma-theme/maprisma-theme" "$@"
'''
LLM_APPRUN = '''#!/bin/sh
here="$(dirname "$(readlink -f "$0")")"
export PATH="$here/usr/bin:$PATH"
export XDG_DATA_DIRS="$here/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
if [ "$#" -eq 0 ]; then
    exec "$here/usr/bin/maprisma-llm-monitor" --window
fi
exec "$here/usr/bin/maprisma-llm-monitor" "$@"
'''

# Writes OUT = a listing of APPDIR (mode, type, path, link target, content of AppRun) and
# the environment it saw, like appimagetool --runtime-file RUNTIME APPDIR OUT would.
FAKE_TOOL = textwrap.dedent(
    """\
    #!/bin/sh
    [ "$1" = --runtime-file ] || exit 3
    [ -f "$2" ] || exit 4
    cd "$3" || exit 5
    {
        echo "ARCH=$ARCH EXTRACT=$APPIMAGE_EXTRACT_AND_RUN"
        find . -printf '%m %y %p %l\\n' | LC_ALL=C sort
        cat AppRun
    } > "$4"
    """
)


def write(path: Path, text: str, mode: int | None = None) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    if mode is not None:
        path.chmod(mode)
    return path


def call(argv):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = appimage.main(argv)
    return code, out.getvalue(), err.getvalue()


class AppRunTest(unittest.TestCase):
    def test_matches_the_apps_today(self):
        self.assertEqual(appimage.apprun("usr/lib/maprisma-radio/maprisma-radio"), RADIO_APPRUN)
        self.assertEqual(
            appimage.apprun("usr/lib/maprisma-theme/maprisma-theme", dispatch={"core": "usr/lib/maprisma-theme/bin/maprisma-theme-core"}),
            THEME_APPRUN,
        )
        self.assertEqual(appimage.apprun("usr/bin/maprisma-llm-monitor", ["--window"], env_paths=True), LLM_APPRUN)

    def test_default_args_are_quoted(self):
        self.assertIn("exec \"$here/usr/bin/x\" --a 'b c'\n", appimage.apprun("usr/bin/x", ["--a", "b c"]))

    def test_runs_in_sh(self):
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        write(tmp / "usr/bin/x", '#!/bin/sh\necho "x:$*:$XDG_DATA_DIRS"\n', 0o755)
        write(tmp / "usr/bin/core", '#!/bin/sh\necho "core:$*"\n', 0o755)
        write(tmp / "AppRun", appimage.apprun("usr/bin/x", ["--window"], True, {"core": "usr/bin/core"}), 0o755)
        env = {"PATH": os.environ["PATH"], "XDG_DATA_DIRS": "/d"}
        runs = {(): f"x:--window:{tmp}/usr/share:/d", ("a b",): f"x:a b:{tmp}/usr/share:/d", ("core", "daemon"): "core:daemon"}
        for argv, want in runs.items():
            got = subprocess.run([str(tmp / "AppRun"), *argv], capture_output=True, text=True, env=env, check=True).stdout.strip()
            self.assertEqual(got, want)

    def test_refuses_unsafe_paths(self):
        for bad in ("/usr/bin/x", "usr/../x", 'usr/bin/x"; rm -rf /', "usr/bin/$x", "usr bin"):
            with self.subTest(bad), self.assertRaises(appimage.AppImageError):
                appimage.apprun(bad)
        with self.assertRaises(appimage.AppImageError):
            appimage.apprun("usr/bin/x", dispatch={"a b": "usr/bin/y"})
        with self.assertRaises(appimage.AppImageError):
            appimage.apprun("usr/bin/x", dispatch={"core": "../y"})


class SmallHelpersTest(unittest.TestCase):
    def test_desktop_icon_key(self):
        text = "[Desktop Action x]\nIcon=wrong\n[Desktop Entry]\nName=A\nIcon = spaced\nIcon=right \n"
        self.assertEqual(appimage.desktop_icon_key(text), "right")
        self.assertIsNone(appimage.desktop_icon_key("[Desktop Entry]\nName=A\n"))

    def test_tarball_name(self):
        meta = appimage.parse_tarball_name("maprisma-price-watch-0.1.10-x86_64.tar.gz")
        self.assertEqual((meta.slug, meta.version), ("maprisma-price-watch", "0.1.10"))
        self.assertEqual(appimage.parse_tarball_name("maprisma-1.2.3-rc1-x86_64.tar.gz").version, "1.2.3-rc1")
        for bad in ("maprisma-radio-0.1-x86_64.tar.gz", "maprisma-radio-0.1.0.tar.gz", "Maprisma-1.0.0-x86_64.tar.gz"):
            with self.subTest(bad), self.assertRaises(appimage.AppImageError):
                appimage.parse_tarball_name(bad)

    def test_sha256_and_sidecar(self):
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        path = write(tmp / "A-1.0.0-x86_64.AppImage", "abc")
        digest = appimage.write_sha256(path)
        self.assertEqual(digest, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        self.assertEqual((tmp / "A-1.0.0-x86_64.AppImage.sha256").read_text(), f"{digest}  A-1.0.0-x86_64.AppImage\n")

    def test_pinned_tools(self):
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        tool, runtime = write(tmp / "tool", "t"), write(tmp / "rt", "r")
        sha = appimage.sha256
        with mock.patch.multiple(appimage, TOOL=tool, TOOL_SHA=sha(tool), RUNTIME=runtime, RUNTIME_SHA=sha(runtime)):
            self.assertEqual(appimage.tools(), (tool, runtime))
            self.assertEqual(call(["check-tools"])[0], 0)
            write(tool, "changed")
            with self.assertRaisesRegex(appimage.AppImageError, "not the pinned file"):
                appimage.tools()
            self.assertEqual(appimage.tools(tool=tmp / "other")[0], tmp / "other")  # replacements are unchecked
            code, _, err = call(["check-tools"])
            self.assertEqual(code, 1)
            self.assertIn("SHA-256 differs", err)
            tool.unlink()
            with self.assertRaisesRegex(appimage.AppImageError, "missing"):
                appimage.tools()


class BuildTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.tool = write(self.tmp / "fake-appimagetool", FAKE_TOOL, 0o755)
        self.runtime = write(self.tmp / "runtime", "runtime")
        self.app_id = "io.example.App"
        self.usr = self.tmp / "stage/usr"
        write(self.usr / "bin/app", "#!/bin/sh\n", 0o755)
        write(self.usr / "share/app/data.txt", "data", 0o600)
        (self.usr / "bin/app-link").symlink_to("app")
        self.desktop = write(self.tmp / f"stage/{self.app_id}.desktop", f"[Desktop Entry]\nName=App\nExec=app\nIcon={self.app_id}-symbolic\n")
        self.icon = write(self.tmp / f"stage/{self.app_id}-symbolic.svg", "<svg/>")
        self.out = self.tmp / "dist/App-1.0.0-x86_64.AppImage"

    def listing(self) -> str:
        return self.out.read_text()

    def test_build_layout_and_checksum(self):
        digest = appimage.build(out=self.out, desktop=self.desktop, icon=self.icon, usr=self.usr,
                                apprun=appimage.apprun("usr/bin/app", ["--window"], True),
                                license_file=write(self.tmp / "LICENSE", "MIT"), tool=self.tool, runtime=self.runtime)
        listing = self.listing()
        for line in (
            "ARCH=x86_64 EXTRACT=1",
            "755 f ./AppRun ",
            f"777 l ./.DirIcon {self.app_id}-symbolic.svg",
            f"644 f ./{self.app_id}.desktop ",
            f"644 f ./{self.app_id}-symbolic.svg ",
            "755 f ./usr/bin/app ",
            "777 l ./usr/bin/app-link app",
            "600 f ./usr/share/app/data.txt ",
            "644 f ./usr/share/LICENSE ",
            'exec "$here/usr/bin/app" --window',
        ):
            self.assertIn(line, listing)
        self.assertEqual(digest, appimage.sha256(self.out))
        self.assertTrue(Path(f"{self.out}.sha256").is_file())
        self.assertEqual(sorted(p.name for p in self.out.parent.iterdir()), [self.out.name, f"{self.out.name}.sha256"])

    def test_replaces_an_old_output(self):
        write(self.out, "old")
        appimage.build(out=self.out, desktop=self.desktop, icon=self.icon, usr=self.usr, apprun=appimage.apprun("usr/bin/app"),
                       tool=self.tool, runtime=self.runtime)
        self.assertNotEqual(self.listing(), "old")

    def test_assemble_refusals(self):
        apprun = appimage.apprun("usr/bin/app")
        other_icon = write(self.tmp / "stage/other.svg", "<svg/>")
        png = write(self.tmp / f"stage/{self.app_id}-symbolic.xpm", "")
        cases = {
            "icon key": dict(icon=other_icon),
            "icon type": dict(icon=png),
            "no desktop": dict(desktop=self.tmp / "missing.desktop"),
            "not desktop": dict(desktop=self.icon),
            "no usr": dict(usr=self.tmp / "nothing"),
            "missing exec": dict(apprun=appimage.apprun("usr/bin/nope")),
            "missing dispatch": dict(apprun=appimage.apprun("usr/bin/app", dispatch={"core": "usr/bin/nope"})),
        }
        for name, change in cases.items():
            kw = dict(usr=self.usr, desktop=self.desktop, icon=self.icon, apprun_text=apprun) | {
                ("apprun_text" if k == "apprun" else k): v for k, v in change.items()
            }
            with self.subTest(name), self.assertRaises(appimage.AppImageError):
                appimage.assemble(self.tmp / f"{name}.AppDir", kw["usr"], kw["desktop"], kw["icon"], kw["apprun_text"])
        appdir = self.tmp / "taken.AppDir"
        appdir.mkdir()
        with self.assertRaisesRegex(appimage.AppImageError, "exists"):
            appimage.assemble(appdir, self.usr, self.desktop, self.icon, apprun)

    def test_without_usr_tree(self):
        appdir = self.tmp / "deep/no-usr.AppDir"
        text = "#!/bin/sh\necho hi\n"
        appimage.assemble(appdir, None, self.desktop, self.icon, text, write(self.tmp / "LICENSE", "MIT"))
        self.assertEqual((appdir / "usr/share/LICENSE").read_text(), "MIT")
        self.assertEqual((appdir / "AppRun").read_text(), text)

    def test_tool_failure(self):
        bad = write(self.tmp / "bad-tool", "#!/bin/sh\nexit 7\n", 0o755)
        with self.assertRaises(subprocess.CalledProcessError):
            appimage.build(out=self.out, desktop=self.desktop, icon=self.icon, usr=self.usr, apprun=appimage.apprun("usr/bin/app"),
                           tool=bad, runtime=self.runtime)
        silent = write(self.tmp / "silent-tool", "#!/bin/sh\nexit 0\n", 0o755)
        with self.assertRaisesRegex(appimage.AppImageError, "wrote no"):
            appimage.build(out=self.out, desktop=self.desktop, icon=self.icon, usr=self.usr, apprun=appimage.apprun("usr/bin/app"),
                           tool=silent, runtime=self.runtime)
        self.assertFalse(Path(f"{self.out}.sha256").exists())

    def test_cli_build(self):
        base = ["build", "--usr", str(self.usr), "--desktop", str(self.desktop), "--icon", str(self.icon),
                "--out", str(self.out), "--tool", str(self.tool), "--runtime", str(self.runtime)]
        code, out, err = call(base + ["--exec", "usr/bin/app", "--default-arg=--window", "--env-paths", "--dispatch", "x=usr/bin/app"])
        self.assertEqual(code, 0, err)
        self.assertIn(f"{self.out}\nsha256 ", out)
        self.assertIn('if [ "${1:-}" = x ]; then', self.listing())
        own = write(self.tmp / "AppRun", '#!/bin/sh\nexec "$here/usr/bin/app" "$@" # own\n')
        self.assertEqual(call(base + ["--apprun", str(own)])[0], 0)
        self.assertIn("# own", self.listing())
        code, _, err = call(base + ["--apprun", str(own), "--env-paths"])
        self.assertEqual(code, 1)
        self.assertIn("used as is", err)
        code, _, err = call(base + ["--exec", "usr/bin/app", "--dispatch", "nope"])
        self.assertEqual(code, 1)
        self.assertIn("WORD=usr/path", err)
        for argv in (
            base,  # --exec or --apprun is required
            [],
        ):
            with self.subTest(argv), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                appimage.main(argv)
        full = base + ["--exec", "usr/bin/app"]
        for option in ("--desktop", "--icon", "--out"):
            i = full.index(option)
            with self.subTest(option), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                appimage.main(full[:i] + full[i + 2 :])
        tarball = ["from-tarball", "x-1.0.0-x86_64.tar.gz", "--app-id", "a", "--out", "o"]
        for option in ("--app-id", "--out"):
            i = tarball.index(option)
            with self.subTest(option), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                appimage.main(tarball[:i] + tarball[i + 2 :])


class FromTarballTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.tool = write(self.tmp / "fake-appimagetool", FAKE_TOOL, 0o755)
        self.runtime = write(self.tmp / "runtime", "runtime")
        top = self.tmp / "src/maprisma-theme-0.8.11"
        app_id = "com.maprisma.Theme"
        write(top / "app/maprisma-theme", "#!/bin/sh\n", 0o755)
        write(top / "app/bin/maprisma-theme-core", "#!/bin/sh\n", 0o755)
        (top / "app/lib").mkdir()
        (top / "app/lib/libx.so").symlink_to("libx.so.1")
        write(top / "app/lib/libx.so.1", "")
        write(top / f"share/applications/{app_id}.desktop", f"[Desktop Entry]\nName=Theme\nIcon={app_id}\n")
        write(top / f"share/icons/hicolor/scalable/apps/{app_id}.svg", "<svg/>")
        write(top / "LICENSE", "MIT")
        self.archive = self.tmp / "dist/maprisma-theme-0.8.11-x86_64.tar.gz"
        self.archive.parent.mkdir()
        with tarfile.open(self.archive, "w:gz") as tar:
            tar.add(top, arcname=top.name)
        self.out = self.tmp / "dist/Maprisma-Theme-0.8.11-x86_64.AppImage"

    def test_layout_like_the_tarball_apps(self):
        code, out, err = call(["from-tarball", str(self.archive), "--app-id", "com.maprisma.Theme", "--out", str(self.out),
                               "--dispatch", "core=usr/lib/maprisma-theme/bin/maprisma-theme-core",
                               "--tool", str(self.tool), "--runtime", str(self.runtime)])
        self.assertEqual(code, 0, err)
        listing = self.out.read_text()
        for line in (
            "755 f ./usr/lib/maprisma-theme/maprisma-theme ",
            "777 l ./usr/lib/maprisma-theme/lib/libx.so libx.so.1",
            "644 f ./usr/share/applications/com.maprisma.Theme.desktop ",
            "644 f ./usr/share/LICENSE ",
            "644 f ./com.maprisma.Theme.desktop ",
            "644 f ./com.maprisma.Theme.svg ",
            "777 l ./.DirIcon com.maprisma.Theme.svg",
        ):
            self.assertIn(line, listing)
        self.assertTrue(listing.endswith(THEME_APPRUN))
        self.assertEqual(sorted(p.name for p in self.out.parent.iterdir()),
                         [self.out.name, f"{self.out.name}.sha256", self.archive.name])

    def test_own_apprun(self):
        own = write(self.tmp / "AppRun", '#!/bin/sh\ncase "$1" in *) exec "$here/usr/lib/maprisma-theme/maprisma-theme" "$@" ;; esac # own\n')
        base = ["from-tarball", str(self.archive), "--app-id", "com.maprisma.Theme", "--out", str(self.out),
                "--tool", str(self.tool), "--runtime", str(self.runtime), "--apprun", str(own)]
        self.assertEqual(call(base)[0], 0)
        self.assertTrue(self.out.read_text().endswith("esac # own\n"))
        code, _, err = call(base + ["--dispatch", "core=usr/lib/maprisma-theme/bin/maprisma-theme-core"])
        self.assertEqual(code, 1)
        self.assertIn("used as is", err)

    def test_refusals(self):
        kw = dict(tool=self.tool, runtime=self.runtime)
        with self.assertRaisesRegex(appimage.AppImageError, "missing"):
            appimage.from_tarball(self.tmp / "maprisma-x-1.0.0-x86_64.tar.gz", "a", self.out, **kw)
        with self.assertRaisesRegex(appimage.AppImageError, "not a .desktop file"):
            appimage.from_tarball(self.archive, "com.maprisma.Other", self.out, **kw)
        renamed = self.archive.with_name("maprisma-theme-0.8.12-x86_64.tar.gz")
        shutil.copy(self.archive, renamed)
        with self.assertRaisesRegex(appimage.AppImageError, "has no maprisma-theme-0.8.12/app"):
            appimage.from_tarball(renamed, "com.maprisma.Theme", self.out, **kw)
        code, _, err = call(["from-tarball", str(self.tmp / "bad.tar.gz"), "--app-id", "a", "--out", str(self.out)])
        self.assertEqual(code, 1)
        self.assertIn("release archive", err)
        self.assertFalse(self.out.exists())


if __name__ == "__main__":
    unittest.main()
