"""Tests for tools/check-appimage.py. Run: python3 -m unittest discover -s tools -p 'test_*.py'"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import sys
import tempfile
import unittest
from pathlib import Path

_SPEC = importlib.util.spec_from_file_location("check_appimage", Path(__file__).with_name("check-appimage.py"))
check = importlib.util.module_from_spec(_SPEC)
assert _SPEC.loader is not None
sys.modules["check_appimage"] = check
_SPEC.loader.exec_module(check)

KIT = Path(__file__).resolve().parent.parent


class CheckAppImageTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.canonical = check.kit_file(KIT)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def app(self, name: str, copy: bytes | None = None, caller: bool = True) -> Path:
        repo = self.root / name
        (repo / "packaging").mkdir(parents=True)
        if caller:
            (repo / "packaging" / "build-appimage.py").write_text("import appimage\n")
        if copy is not None:
            (repo / "packaging" / "appimage.py").write_bytes(copy)
        return repo

    def run_main(self, *args: str) -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = check.main([*args, "--kit", str(KIT)])
        return code, out.getvalue(), err.getvalue()

    def test_identical_copy_passes(self) -> None:
        repo = self.app("same", self.canonical)
        code, out, _ = self.run_main(str(repo))
        self.assertEqual(code, 0)
        self.assertIn("appimage.py same", out)
        self.assertIn("identical in 1/1", out)

    def test_packaging_folder_is_accepted_and_deduplicated(self) -> None:
        repo = self.app("same", self.canonical)
        code, out, _ = self.run_main(str(repo), str(repo / "packaging"))
        self.assertEqual(code, 0)
        self.assertIn("1 app(s)", out)

    def test_one_changed_byte_fails(self) -> None:
        changed = bytearray(self.canonical)
        changed[-1] ^= 1
        repo = self.app("differs", bytes(changed))
        code, out, _ = self.run_main(str(repo))
        self.assertEqual(code, 1)
        self.assertIn("FAIL", out)
        self.assertIn("appimage.py differs", out)

    def test_missing_copy_fails_only_with_a_caller(self) -> None:
        with_caller = self.app("missing")
        without = self.app("unused", caller=False)
        code, out, _ = self.run_main(str(with_caller))
        self.assertEqual(code, 1)
        self.assertIn("appimage.py missing", out)
        code, out, _ = self.run_main(str(without))
        self.assertEqual(code, 0)
        self.assertIn("appimage.py unused", out)

    def test_symlink_fails_even_to_the_kit(self) -> None:
        repo = self.app("link")
        (repo / "packaging" / "appimage.py").symlink_to(KIT / "tools" / "appimage.py")
        code, out, _ = self.run_main(str(repo))
        self.assertEqual(code, 1)
        self.assertIn("appimage.py symlink", out)

    def test_write_fixes_differing_missing_and_symlinked_copies(self) -> None:
        differs = self.app("differs", b"old\n")
        missing = self.app("missing")
        link_target = self.root / "elsewhere.py"
        link_target.write_bytes(b"keep me\n")
        linked = self.app("link")
        (linked / "packaging" / "appimage.py").symlink_to(link_target)
        code, out, _ = self.run_main("--write", str(differs), str(missing), str(linked))
        self.assertEqual(code, 0, out)
        self.assertIn("written (was differs)", out)
        self.assertIn("written (was missing)", out)
        self.assertIn("written (was symlink)", out)
        for repo in (differs, missing, linked):
            copy = repo / "packaging" / "appimage.py"
            self.assertFalse(copy.is_symlink())
            self.assertEqual(copy.read_bytes(), self.canonical)
            self.assertEqual(copy.stat().st_mode & 0o777, (KIT / "tools" / "appimage.py").stat().st_mode & 0o777)
        self.assertEqual(link_target.read_bytes(), b"keep me\n")  # the link was replaced, not followed
        self.assertEqual([p.name for p in (differs / "packaging").iterdir() if p.name.startswith(".")], [])

    def test_write_leaves_identical_and_unused_apps_alone(self) -> None:
        same = self.app("same", self.canonical)
        unused = self.app("unused", caller=False)
        before = (same / "packaging" / "appimage.py").stat().st_mtime_ns
        code, out, _ = self.run_main("--write", str(same), str(unused))
        self.assertEqual(code, 0)
        self.assertEqual((same / "packaging" / "appimage.py").stat().st_mtime_ns, before)
        self.assertFalse((unused / "packaging" / "appimage.py").exists())
        self.assertNotIn("written", out)

    def test_bad_arguments(self) -> None:
        code, _, err = self.run_main(str(self.root / "nope"))
        self.assertEqual(code, 2)
        self.assertIn("no such folder", err)
        (self.root / "bare").mkdir()
        code, _, err = self.run_main(str(self.root / "bare"))
        self.assertEqual(code, 2)
        self.assertIn("no packaging/ folder", err)

    def test_missing_kit_file(self) -> None:
        fake_kit = self.root / "kit"
        (fake_kit / "tools").mkdir(parents=True)
        repo = self.app("same", self.canonical)
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = check.main([str(repo), "--kit", str(fake_kit)])
        self.assertEqual(code, 2)
        self.assertIn("kit file missing", err.getvalue())


if __name__ == "__main__":
    unittest.main()
