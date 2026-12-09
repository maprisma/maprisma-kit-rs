"""Tests for tools/prune-build.sh on scratch build-dirs. Run: python3 -m unittest discover -s tools -p 'test_*.py'

`pgrep` is replaced by a stub on PATH, so real cargo runs elsewhere on the machine
do not matter, and its failure modes can be tested.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("prune-build.sh")


class PruneBuildTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.build = self.tmp / "build"
        self.debug = self.build / "debug"
        (self.debug / "build/crate-1").mkdir(parents=True)
        (self.debug / "build/crate-1/out.o").write_bytes(b"x" * 4096)
        (self.debug / "incremental").mkdir()
        (self.debug / ".cargo-build-lock").write_text("")
        (self.build / "release").mkdir()
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.pgrep("exit 1")  # nothing running

    def pgrep(self, body: str) -> None:
        stub = self.bin / "pgrep"
        stub.write_text(f"#!/bin/sh\n{body}\n")
        stub.chmod(0o755)

    def run_script(self, *args: str, build_dir: str | None = None) -> subprocess.CompletedProcess[str]:
        env = {**os.environ, "PATH": f"{self.bin}:{os.environ['PATH']}",
               "MAPRISMA_CARGO_BUILD_DIR": str(self.build) if build_dir is None else build_dir}
        return subprocess.run(["bash", str(SCRIPT), *args], capture_output=True, text=True, env=env, check=False)

    def assert_untouched(self):
        self.assertTrue((self.debug / "build/crate-1/out.o").is_file())

    def test_dry_run(self):
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"{self.debug}: ", result.stdout)
        self.assertIn("Dry run", result.stdout)
        self.assert_untouched()

    def test_yes_empties_but_keeps_the_lock_and_release(self):
        lock = self.debug / ".cargo-build-lock"
        inode = lock.stat().st_ino
        result = self.run_script("--yes", build_dir=f"{self.build}//")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(sorted(p.name for p in self.debug.iterdir()), [".cargo-build-lock"])
        self.assertEqual(lock.stat().st_ino, inode)
        self.assertTrue((self.build / "release").is_dir())
        self.assertIn("kept .cargo-build-lock", result.stdout)

    def test_missing_target(self):
        shutil.rmtree(self.debug)
        result = self.run_script("--yes")
        self.assertEqual(result.returncode, 0)
        self.assertIn("Nothing to prune", result.stdout)

    def test_symlinks_refused_also_with_trailing_slash(self):
        link = self.tmp / "link"
        link.symlink_to(self.build)
        for value in (str(link), f"{link}/", f"{link}///"):
            with self.subTest(value):
                result = self.run_script("--yes", build_dir=value)
                self.assertEqual(result.returncode, 1)
                self.assertIn("symlink", result.stderr)
        self.assert_untouched()

    def test_symlinked_debug_or_lock_refused(self):
        lock = self.debug / ".cargo-build-lock"
        lock.unlink()
        lock.symlink_to(self.tmp / "elsewhere")
        result = self.run_script("--yes")
        self.assertEqual(result.returncode, 1)
        self.assertIn("symlink", result.stderr)
        self.assertFalse((self.tmp / "elsewhere").exists())
        self.assert_untouched()

    def test_symlinked_debug_refused(self):
        real = self.tmp / "real-debug"
        self.debug.rename(real)
        self.debug.symlink_to(real)
        result = self.run_script("--yes")
        self.assertEqual(result.returncode, 1)
        self.assertIn("symlink", result.stderr)
        self.assertTrue((real / "build/crate-1/out.o").is_file())

    def test_empty_root_or_relative_refused(self):
        for value in ("", "/", "//", "relative/dir"):
            with self.subTest(value):
                result = self.run_script("--yes", build_dir=value)
                self.assertEqual(result.returncode, 2)
                self.assertIn("absolute path other than /", result.stderr)

    def test_running_cargo_refused(self):
        self.pgrep("printf '111\\n222\\n'; exit 0")
        dry = self.run_script()
        self.assertEqual(dry.returncode, 1)
        self.assertIn("Not removing", dry.stderr)
        result = self.run_script("--yes")
        self.assertEqual(result.returncode, 1)
        self.assertIn("(pids: 111 222).", result.stderr)
        self.assert_untouched()

    def test_pgrep_failure_refused(self):
        for body in ("exit 2", "exit 3", "exit 127"):
            with self.subTest(body):
                self.pgrep(body)
                result = self.run_script("--yes")
                self.assertEqual(result.returncode, 1)
                self.assertIn("pgrep failed", result.stderr)
                self.assert_untouched()

    def test_held_lock_refused(self):
        lock = self.debug / ".cargo-build-lock"
        holder = subprocess.Popen(["flock", str(lock), "sleep", "5"])
        self.addCleanup(holder.wait)
        self.addCleanup(holder.kill)
        for _ in range(50):  # wait until flock holds it
            if subprocess.run(["flock", "-n", str(lock), "true"]).returncode != 0:
                break
            subprocess.run(["sleep", "0.05"])
        result = self.run_script("--yes")
        self.assertEqual(result.returncode, 1)
        self.assertIn("holds", result.stderr)
        self.assert_untouched()

    def test_du_failure_is_reported(self):
        self.pgrep("exit 1")
        du = self.bin / "du"
        du.write_text("#!/bin/sh\nexit 1\n")
        du.chmod(0o755)
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("size unknown (du failed)", result.stdout)

    def test_bad_argument(self):
        result = self.run_script("--force")
        self.assertEqual(result.returncode, 2)
        self.assert_untouched()


if __name__ == "__main__":
    unittest.main()
