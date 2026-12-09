"""Tests for tools/bump-kit.py. Run: python3 -m unittest discover -s tools -p 'test_*.py'

The lock tests build a local `maprisma-kit-rs` git repository (file:// url) and run
cargo with a temporary CARGO_HOME, so nothing touches ~/.cargo or the network.
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import os
import shutil
import subprocess
import sys
import tempfile
import textwrap
import tomllib
import unittest
from pathlib import Path
from unittest import mock

_SPEC = importlib.util.spec_from_file_location("bump_kit", Path(__file__).with_name("bump-kit.py"))
bump = importlib.util.module_from_spec(_SPEC)
assert _SPEC.loader is not None
sys.modules["bump_kit"] = bump
_SPEC.loader.exec_module(bump)

URL = "https://github.com/maprisma/maprisma-kit-rs"
GIT_ENV = {
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_AUTHOR_NAME": "Test",
    "GIT_AUTHOR_EMAIL": "test@example.invalid",
    "GIT_COMMITTER_NAME": "Test",
    "GIT_COMMITTER_EMAIL": "test@example.invalid",
}
HAVE_CARGO = shutil.which("cargo") is not None

APP = textwrap.dedent(
    f"""\
    [package]
    name = "demo"
    version = "1.2.3"
    edition = "2024"

    [dependencies]
    # the kit, pinned by tag
    maprisma-kit = {{ git = "{URL}", tag = "v0.4.0" }} # keep me
    other = {{ git = "https://github.com/someone/other", tag = "v0.4.0" }}
    maprisma-kit-tray = {{ git = "{URL}", tag = "v0.4.0", default-features = false, features = [
        "present", # a comment with tag = "v0.0.1"
    ] }}
    serde = "1"

    [dependencies.maprisma-kit-applet]
    # tag = "v0.1.0" was the first
    git = "{URL}"
    tag = 'v0.4.0'
    features = ["multi-window"]

    [target.'cfg(target_os = "linux")'.dependencies]
    kit = {{ package = "maprisma-kit", git = "{URL}.git", tag = "v0.3.1" }}

    [patch."{URL}"]
    maprisma-kit = {{ path = "../maprisma-kit-rs" }}
    """
)


def run(argv, cwd=None, env=None, check=True):
    result = subprocess.run(argv, cwd=cwd, env={**os.environ, **GIT_ENV, **(env or {})}, capture_output=True, text=True)
    if check and result.returncode != 0:
        raise AssertionError(f"{argv} failed: {result.stderr}")
    return result


def call(argv):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = bump.main(argv)
    return code, out.getvalue(), err.getvalue()


def write(path: Path, text: str) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    return path


class HelperTest(unittest.TestCase):
    def test_code_part(self):
        self.assertEqual(bump.code_part('a = "x # y" # c'), 'a = "x # y" ')
        self.assertEqual(bump.code_part("a = 'x # y' # c"), "a = 'x # y' ")
        self.assertEqual(bump.code_part(r'a = "x \" # y" # c'), r'a = "x \" # y" ')
        self.assertEqual(bump.code_part("# all"), "")
        self.assertEqual(bump.code_part("plain"), "plain")

    def test_split_key(self):
        self.assertEqual(bump.split_key("target.'cfg(unix)'.dependencies"), ("target", "cfg(unix)", "dependencies"))
        self.assertEqual(bump.split_key(f'patch."{URL}"'), ("patch", URL))
        self.assertEqual(bump.split_key(" dependencies . maprisma-kit "), ("dependencies", "maprisma-kit"))
        for bad in ("a b", '"open', "'open", "a.!", "a..b"):
            with self.subTest(bad), self.assertRaises(bump.BumpError):
                bump.split_key(bad)

    def test_dep_table_kind(self):
        for path in (("dependencies",), ("dev-dependencies",), ("build-dependencies",), ("target", "cfg(unix)", "dependencies"), ("workspace", "dependencies")):
            self.assertTrue(bump.dep_table_kind(path), path)
        for path in ((), ("package",), ("target", "dependencies"), ("workspace", "dev-dependencies"), ("patch", URL), ("a", "b", "dependencies")):
            self.assertFalse(bump.dep_table_kind(path), path)

    def test_kit_url(self):
        for url in (URL, URL + ".git", URL + "/", "file:///tmp/x/maprisma-kit-rs", "ssh://git@github.com/maprisma/maprisma-kit-rs.git"):
            self.assertTrue(bump.is_kit_url(url), url)
        for url in ("https://github.com/maprisma/maprisma-kit", "https://github.com/x/not-maprisma-kit-rs", None, 3):
            self.assertFalse(bump.is_kit_url(url), url)

    def test_no_trailing_newline_accepted(self):
        with self.assertRaises(bump.BumpError):
            bump.parse_version("0.5.0\n")
        self.assertIsNone(bump.parse_tag("v0.5.0\n"))
        self.assertFalse(bump.is_kit_url(URL + "\n"))
        self.assertIsNone(bump.HEADER_RE.match("[dependencies]\n"))

    def test_replace_keys(self):
        for key, want in (("maprisma-kit:0.5.0", True), (f"{URL}#maprisma-kit:0.5.0", True), (f"{URL}#0.5.0", True),
                          (f"{URL}.git#maprisma-kit-tray@0.5.0", True), ("serde:1.0.0", False),
                          ("https://github.com/x/y#serde:1.0.0", False), ("https://github.com/x/y#maprisma-kit-applet:0.5.0", True)):
            self.assertEqual(bump.replaces_kit(key), want, key)

    def test_versions(self):
        self.assertEqual(bump.parse_version("0.10.2"), (0, 10, 2))
        self.assertEqual(bump.parse_tag("v1.2.3"), (1, 2, 3))
        self.assertIsNone(bump.parse_tag("1.2.3"))
        for bad in ("v0.5.0", "0.5", "0.5.0-rc1", " 0.5.0"):
            with self.assertRaises(bump.BumpError):
                bump.parse_version(bad)


class RewriteTest(unittest.TestCase):
    def rewrite(self, text, version="0.5.0", **kw):
        return bump.rewrite_consumer(text, version, "Cargo.toml", **kw)

    def test_all_forms_only_tags_change(self):
        new, notes = self.rewrite(APP)
        expected = (
            APP.replace(f'"{URL}", tag = "v0.4.0"', f'"{URL}", tag = "v0.5.0"')
            .replace("tag = 'v0.4.0'", "tag = 'v0.5.0'")
            .replace('tag = "v0.3.1"', 'tag = "v0.5.0"')
        )
        self.assertEqual(new, expected)
        self.assertIn('other = { git = "https://github.com/someone/other", tag = "v0.4.0" }', new)
        self.assertIn('# a comment with tag = "v0.0.1"', new)
        self.assertIn('# tag = "v0.1.0" was the first', new)
        self.assertIn("# keep me", new)
        self.assertEqual(
            notes,
            [
                "dependencies.maprisma-kit: v0.4.0 -> v0.5.0",
                "dependencies.maprisma-kit-tray: v0.4.0 -> v0.5.0",
                "dependencies.maprisma-kit-applet: v0.4.0 -> v0.5.0",
                "target.cfg(target_os = \"linux\").dependencies.kit: v0.3.1 -> v0.5.0",
            ],
        )

    def test_idempotent(self):
        new, _ = self.rewrite(APP)
        self.assertEqual(self.rewrite(new), (new, []))

    def test_untouched_without_kit(self):
        text = '[package]\nname = "x"\n\n[dependencies]\nserde = "1"\n'
        self.assertEqual(self.rewrite(text), (text, []))

    def test_workspace_dependencies_and_inherited(self):
        text = textwrap.dedent(
            f"""\
            [workspace]
            members = ["a"]

            [workspace.dependencies]
            maprisma-kit = {{ git = "{URL}", tag = "v0.4.0" }}

            [dependencies]
            maprisma-kit = {{ workspace = true }}
            """
        )
        new, notes = self.rewrite(text)
        self.assertEqual(new, text.replace("v0.4.0", "v0.5.0"))
        self.assertEqual(notes, ["workspace.dependencies.maprisma-kit: v0.4.0 -> v0.5.0"])

    def test_dev_and_build_dependencies(self):
        text = f'[dev-dependencies]\nmaprisma-kit = {{ git = "{URL}", tag = "v0.4.0" }}\n[build-dependencies]\nmaprisma-kit-tray = {{ git = "{URL}", tag = "v0.4.0" }}\n'
        new, notes = self.rewrite(text)
        self.assertEqual(new, text.replace("v0.4.0", "v0.5.0"))
        self.assertEqual(len(notes), 2)

    def test_crlf_and_no_trailing_newline(self):
        text = f'[dependencies]\r\nmaprisma-kit = {{ git = "{URL}", tag = "v0.4.0" }}'
        new, _ = self.rewrite(text)
        self.assertEqual(new, text.replace("v0.4.0", "v0.5.0"))

    def test_refusals(self):
        cases = {
            "path": f'[dependencies]\nmaprisma-kit = {{ path = "../maprisma-kit-rs", version = "0.4.0" }}\n',
            "rev": f'[dependencies]\nmaprisma-kit = {{ git = "{URL}", rev = "abc" }}\n',
            "branch": f'[dependencies]\nmaprisma-kit = {{ git = "{URL}", branch = "main" }}\n',
            "no tag": f'[dependencies]\nmaprisma-kit = {{ git = "{URL}" }}\n',
            "registry": '[dependencies]\nmaprisma-kit = "0.4"\n',
            "registry table": '[dependencies]\nmaprisma-kit = { version = "0.4" }\n',
            "bad tag": f'[dependencies]\nmaprisma-kit = {{ git = "{URL}", tag = "0.4.0" }}\n',
            "other repo": '[dependencies]\nmaprisma-kit = { git = "https://example.com/fork", tag = "v0.4.0" }\n',
            "unknown crate": f'[dependencies]\nmaprisma-kit-x = {{ git = "{URL}", tag = "v0.4.0" }}\n',
            "dotted key": f'[dependencies]\nmaprisma-kit.git = "{URL}"\nmaprisma-kit.tag = "v0.4.0"\n',
            "two tags in span": f'[dependencies.maprisma-kit]\ngit = "{URL}"\ntag = "v0.4.0"\nmetadata = {{ tag = "v0.1.0" }}\n',
            "downgrade": f'[dependencies]\nmaprisma-kit = {{ git = "{URL}", tag = "v0.6.0" }}\n',
            "invalid toml": "[dependencies\n",
            "rev and tag": f'[dependencies]\nmaprisma-kit = {{ git = "{URL}", tag = "v0.4.0", rev = "abc" }}\n',
            "branch and tag": f'[dependencies]\nmaprisma-kit = {{ git = "{URL}", tag = "v0.4.0", branch = "main" }}\n',
        }
        for name, text in cases.items():
            with self.subTest(name), self.assertRaises(bump.BumpError):
                self.rewrite(text)

    def test_path_refusal_names_the_dev_override(self):
        with self.assertRaisesRegex(bump.BumpError, "dev override"):
            self.rewrite('[dependencies]\nmaprisma-kit = { path = "../k" }\n')

    def test_patch_path_override_allowed_and_untouched(self):
        text = f'[dependencies]\nserde = "1"\n\n[patch."{URL}"]\nmaprisma-kit = {{ path = "../maprisma-kit-rs" }}\n'
        self.assertEqual(self.rewrite(text), (text, []))

    def test_allow_downgrade(self):
        text = f'[dependencies]\nmaprisma-kit = {{ git = "{URL}", tag = "v0.6.0" }}\n'
        new, notes = self.rewrite(text, allow_downgrade=True)
        self.assertIn('tag = "v0.5.0"', new)
        self.assertEqual(notes, ["dependencies.maprisma-kit: v0.6.0 -> v0.5.0"])

    def test_equal_tag_is_no_downgrade(self):
        text = f'[dependencies]\nmaprisma-kit = {{ git = "{URL}", tag = "v0.5.0" }}\n'
        self.assertEqual(self.rewrite(text), (text, []))

    def test_quoted_key(self):
        text = f'[dependencies]\n"maprisma-kit" = {{ git = "{URL}", tag = "v0.4.0" }}\n'
        new, _ = self.rewrite(text)
        self.assertEqual(new, text.replace("v0.4.0", "v0.5.0"))

    def test_notes_only_for_changed_entries(self):
        text = f'[dependencies]\nmaprisma-kit = {{ git = "{URL}", tag = "v0.5.0" }}\nmaprisma-kit-tray = {{ git = "{URL}", tag = "v0.4.0" }}\n'
        self.assertEqual(self.rewrite(text)[1], ["dependencies.maprisma-kit-tray: v0.4.0 -> v0.5.0"])

    def test_cross_check_catches_wrong_line(self):
        # A look-alike entry inside a multi-line string fools the line scanner;
        # the tomllib cross-check must refuse instead of editing the string.
        text = f'[dependencies]\nmaprisma-kit = {{ git = "{URL}", tag = "v0.4.0" }}\n\n[package]\ndescription = """\n[dependencies]\nmaprisma-kit = {{ git = "{URL}", tag = "v0.3.0" }}\n"""\n'
        with self.assertRaisesRegex(bump.BumpError, "changed more than"):
            self.rewrite(text)


class PackageVersionTest(unittest.TestCase):
    def test_set_version_and_pins(self):
        text = '[package]\nname = "maprisma-kit-tray"\nversion = "0.4.0"\n\n[package.metadata]\nversion = "keep"\n\n[dependencies]\nserde = "1"\nother = { path = "../o" }\nmaprisma-kit = { path = "..", version = "0.4.0" }\n'
        new, old = bump.set_package_version(text, "0.5.0", "x")
        self.assertEqual(old, "0.4.0")
        self.assertEqual(new, text.replace('"0.4.0"', '"0.5.0"'))

    def test_errors(self):
        cases = {
            "workspace version": ('[package]\nname = "a"\nversion.workspace = true\n', "no \\[package\\] version"),
            "pin without version": ('[package]\nversion = "0.4.0"\n[dependencies]\nmaprisma-kit = { path = ".." }\n', "without a version pin"),
            "dotted package": ('package.version = "0.4.0"\n', "no \\[package\\] table"),
            "string trick": ('[dependencies]\nmaprisma-kit = { path = "..", version = "0.4.0" }\n[package]\nversion = "0.4.0"\ndescription = """\n[dependencies]\nmaprisma-kit = { path = "..", version = "0.4.0" }\n"""\n', "changed more than"),
            "string pin": ('[package]\nversion = "0.4.0"\n[dependencies]\nmaprisma-kit = "0.4.0"\n', "must be a path dependency"),
            "pin hidden": ('[package]\nversion = "0.4.0"\n[dependencies]\nmaprisma-kit.path = ".."\nmaprisma-kit.version = "0.4.0"\n', "cannot find"),
        }
        for name, (text, message) in cases.items():
            with self.subTest(name), self.assertRaisesRegex(bump.BumpError, message):
                bump.set_package_version(text, "0.5.0", "x")

    def test_lock_versions(self):
        own = lambda n, v: f'\n[[package]]\nname = "{n}"\nversion = "{v}"\n'  # noqa: E731
        git = f'\n[[package]]\nname = "maprisma-kit"\nversion = "0.3.0"\nsource = "git+{URL}?tag=v0.3.0#a"\n'
        text = "version = 4\n" + own("maprisma-kit", "0.4.0") + own("maprisma-kit-tray", "0.4.0") + own("maprisma-kit-applet", "0.4.0") + own("other", "0.4.0") + git
        new = bump.set_lock_versions(text, "0.5.0")
        self.assertEqual(new.count('version = "0.5.0"'), 3)
        self.assertIn(git, new)
        self.assertIn(own("other", "0.4.0"), new)
        with self.assertRaisesRegex(bump.BumpError, "found 2 of the 3"):
            bump.set_lock_versions("version = 4\n" + own("maprisma-kit", "0.4.0") + own("maprisma-kit-tray", "0.4.0") + git, "0.5.0")


class FindManifestsTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.kit = self.tmp / "maprisma-kit-rs"
        write(self.kit / "Cargo.toml", "[package]\n")
        self.app = self.tmp / "app"
        for rel in ("Cargo.toml", "bar/Cargo.toml", "target/x/Cargo.toml", "dist/Cargo.toml", "vendor/y/Cargo.toml", ".git/Cargo.toml"):
            write(self.app / rel, "")

    def test_skips_and_dedupes(self):
        (self.tmp / "link").symlink_to(self.app)
        found = bump.find_manifests([self.app, self.tmp / "link", self.app / "Cargo.toml", self.kit], self.kit)
        self.assertEqual(found, [(self.app / "Cargo.toml").resolve(), (self.app / "bar/Cargo.toml").resolve()])

    def test_bad_targets(self):
        write(self.tmp / "x.toml", "")
        with self.assertRaises(bump.BumpError):
            bump.find_manifests([self.tmp / "x.toml"], self.kit)
        with self.assertRaises(bump.BumpError):
            bump.find_manifests([self.tmp / "missing"], self.kit)


class LockReportTest(unittest.TestCase):
    def lock(self, *packages):
        return 'version = 4\n' + "".join(
            f'\n[[package]]\nname = "{n}"\nversion = "{v}"\n' + (f'source = "{s}"\n' if s else "") for n, v, s in packages
        )

    def test_moved_and_added(self):
        src = lambda t: f"git+{URL}?tag={t}#abc"  # noqa: E731
        old = self.lock(("app", "1.0.0", ""), ("maprisma-kit", "0.4.0", src("v0.4.0")), ("serde", "1.0.0", "registry+x"))
        new = self.lock(("app", "1.0.0", ""), ("maprisma-kit", "0.5.0", src("v0.5.0")), ("serde", "1.0.0", "registry+x"), ("png", "0.18.0", "registry+x"))
        notes, problems = bump.lock_report(old, new, "0.5.0")
        self.assertEqual(problems, [])
        self.assertEqual(notes, ["lock: maprisma-kit 0.5.0", "lock: added png 0.18.0 (new kit dependency)"])

    def test_stale_kit_and_removed(self):
        src = f"git+{URL}?tag=v0.4.0#abc"
        old = self.lock(("maprisma-kit", "0.4.0", src), ("old", "1.0.0", "registry+x"))
        notes, problems = bump.lock_report(old, self.lock(("maprisma-kit", "0.4.0", src)), "0.5.0")
        self.assertEqual(len(problems), 1)
        self.assertIn("still locked", problems[0])
        self.assertEqual(notes, ["lock: removed old 1.0.0"])

    def test_path_or_foreign_locked_kit_is_a_problem(self):
        for source, message in (("", "local path"), ("registry+https://github.com/rust-lang/crates.io-index", "not from the kit"),
                                ("git+https://example.com/fork?tag=v0.5.0#abc", "not from the kit")):
            with self.subTest(source):
                lock = self.lock(("maprisma-kit", "0.5.0", source))
                problems = bump.lock_report(lock, lock, "0.5.0")[1]
                self.assertEqual(len(problems), 1)
                self.assertIn(message, problems[0])

    def test_exact_tag_match(self):
        for tag, ok in (("v0.5.0", True), ("v0.5.0-rc1", False), ("v0.5.01", False), ("v0.5.0.1", False)):
            for template in ("git+{u}?tag={t}#abc", "git+{u}?tag={t}", "git+{u}?x=1&tag={t}&y=2#abc"):
                with self.subTest(tag=tag, template=template):
                    lock = self.lock(("maprisma-kit-tray", "0.5.0", template.format(u=URL, t=tag)))
                    self.assertEqual(bump.lock_report(lock, lock, "0.5.0")[1] == [], ok)

    def test_refresh_reports_a_lock_cargo_left_stale(self):
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        write(tmp / "Cargo.lock", self.lock(("maprisma-kit", "0.4.0", f"git+{URL}?tag=v0.4.0#abc")))
        ok_run = subprocess.CompletedProcess([], 0, "", "")
        with mock.patch.object(bump, "_run", return_value=ok_run):
            ok, notes = bump.refresh_lock(tmp, "0.5.0", online=False)
        self.assertFalse(ok)
        self.assertIn("still locked", notes[0])
        bad_run = subprocess.CompletedProcess([], 101, "", "error: one\n\nCaused by:\n  two\n  three\n  four\n")
        with mock.patch.object(bump, "_run", return_value=bad_run) as runner:
            ok, notes = bump.refresh_lock(tmp, "0.5.0", online=True)
        self.assertFalse(ok)
        self.assertEqual(runner.call_count, 2)  # offline first, then online
        self.assertIn("--offline", runner.call_args_list[0].args[0])
        self.assertNotIn("--offline", runner.call_args_list[1].args[0])
        self.assertEqual(notes, ["cargo could not refresh it (see the cargo error): error: one | Caused by: |   two"])

    def test_wrong_tag_same_version_is_a_problem(self):
        new = self.lock(("maprisma-kit-tray", "0.5.0", f"git+{URL}?tag=v0.5.1#abc"))
        self.assertEqual(len(bump.lock_report(new, new, "0.5.0")[1]), 1)


def make_kit(root: Path, version: str) -> None:
    """A tiny three-crate kit workspace in `root`."""
    write(
        root / "Cargo.toml",
        textwrap.dedent(
            f"""\
            [package]
            name = "maprisma-kit"
            version = "{version}"
            edition = "2021"

            [workspace]
            members = [".", "tray", "applet"]

            [features]
            present = []
            """
        ),
    )
    write(root / "src/lib.rs", "")
    for name, folder in (("maprisma-kit-tray", "tray"), ("maprisma-kit-applet", "applet")):
        write(
            root / folder / "Cargo.toml",
            textwrap.dedent(
                f"""\
                [package]
                name = "{name}"
                version = "{version}" # the crate version

                [dependencies]
                # the kit itself, by path
                maprisma-kit = {{ path = "..", version = "{version}", default-features = false }}
                """
            ).replace('[package]\n', '[package]\nedition = "2021"\n'),
        )
        write(root / folder / "src/lib.rs", "")
    write(root / "README.md", f'```toml\nmaprisma-kit = {{ git = "{URL}", tag = "v{version}" }}\nmaprisma-kit = {{ git = "{URL}", tag = "v0.0.1" }}\n```\n')
    write(root / "CHANGELOG.md", f"# Changelog\n\n## [{version}] - 2026-01-01\n\n### Added\n\n- First.\n")


@unittest.skipUnless(HAVE_CARGO, "needs cargo")
class KitCommandsTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        env = mock.patch.dict(os.environ, {**GIT_ENV, "CARGO_HOME": str(self.tmp / "cargo-home")})
        env.start()
        self.addCleanup(env.stop)
        self.kit = self.tmp / "maprisma-kit-rs"
        make_kit(self.kit, "0.4.0")
        run(["cargo", "generate-lockfile", "--offline"], cwd=self.kit)
        run(["git", "init", "-q", "-b", "main", str(self.kit)])
        run(["git", "-C", str(self.kit), "add", "-A"])
        run(["git", "-C", str(self.kit), "commit", "-qm", "kit 0.4.0"])

    def kit_call(self, *argv):
        return call(["--kit-root", str(self.kit), *argv])

    def commit(self, message="bump"):
        run(["git", "-C", str(self.kit), "commit", "-qam", message])

    def test_release_dry_run_then_write(self):
        before = {p: p.read_bytes() for p in self.kit.rglob("*") if p.is_file() and ".git" not in p.parts}
        code, out, _ = self.kit_call("release", "0.5.0", "--date", "2026-12-10")
        self.assertEqual(code, 0)
        self.assertIn("Dry run", out)
        self.assertEqual(before, {p: p.read_bytes() for p in before})
        code, out, _ = self.kit_call("release", "0.5.0", "--date", "2026-12-10", "--write")
        self.assertEqual(code, 0, out)
        tray = (self.kit / "tray/Cargo.toml").read_text()
        self.assertIn('version = "0.5.0" # the crate version', tray)
        self.assertIn('maprisma-kit = { path = "..", version = "0.5.0", default-features = false }', tray)
        self.assertIn("# the kit itself, by path", tray)
        self.assertIn('version = "0.5.0"', (self.kit / "Cargo.toml").read_text())
        readme = (self.kit / "README.md").read_text()
        self.assertIn('tag = "v0.5.0"', readme)
        self.assertIn('tag = "v0.0.1"', readme)
        changelog = (self.kit / "CHANGELOG.md").read_text()
        self.assertIn(f"## [0.5.0] - 2026-12-10\n\n### Changed\n\n{bump.STUB_LINE}\n\n## [0.4.0]", changelog)
        # the lock is what cargo itself would write
        lock = (self.kit / "Cargo.lock").read_text()
        self.assertEqual(lock.count('version = "0.5.0"'), 3)
        result = run(["cargo", "update", "--workspace", "--offline", "--locked"], cwd=self.kit, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        # the same version again changes nothing but is allowed
        code, out, _ = self.kit_call("release", "0.5.0", "--date", "2026-12-10")
        self.assertEqual(code, 0)
        self.assertNotIn("Would update", out)

    def test_release_refuses_older_for_any_crate(self):
        path = self.kit / "applet/Cargo.toml"
        path.write_text(path.read_text().replace('version = "0.4.0" #', 'version = "0.6.0" #'))
        before = (self.kit / "Cargo.toml").read_text()
        code, _, err = self.kit_call("release", "0.5.0", "--write")
        self.assertEqual(code, 1)
        self.assertIn("older than the current 0.6.0 of maprisma-kit-applet", err)
        self.assertEqual((self.kit / "Cargo.toml").read_text(), before)

    def test_release_keeps_crlf_and_mode(self):
        path = self.kit / "tray/Cargo.toml"
        path.write_bytes(path.read_bytes().replace(b"\n", b"\r\n"))
        path.chmod(0o600)
        self.assertEqual(self.kit_call("release", "0.5.0", "--write")[0], 0)
        data = path.read_bytes()
        self.assertNotIn(b"\n", data.replace(b"\r\n", b""))
        self.assertIn(b'version = "0.5.0"', data)
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)

    def test_release_needs_the_three_crates_and_a_pin(self):
        root = self.kit / "Cargo.toml"
        root.write_text(root.read_text().replace('"tray", ', ""))
        self.assertIn("workspace members", self.kit_call("release", "0.5.0")[2])
        root.write_text(root.read_text().replace('members = [".", ', 'members = [".", "tray", '))
        tray = self.kit / "tray/Cargo.toml"
        tray.write_text(tray.read_text().replace(', version = "0.4.0"', ""))
        self.assertIn("without a version pin", self.kit_call("release", "0.5.0")[2])

    def test_tag(self):
        self.kit_call("release", "0.5.0", "--write")
        path = self.kit / "CHANGELOG.md"
        path.write_text(path.read_text().replace(bump.STUB_LINE, "- Something."))
        self.commit()
        code, out, _ = self.kit_call("tag", "0.5.0")
        self.assertEqual(code, 0)
        self.assertIn("Would run", out)
        self.assertNotEqual(run(["git", "-C", str(self.kit), "rev-parse", "-q", "--verify", "refs/tags/v0.5.0"], check=False).returncode, 0)
        code, out, _ = self.kit_call("tag", "0.5.0", "-m", "summary", "--write")
        self.assertEqual(code, 0, out)
        self.assertEqual(run(["git", "-C", str(self.kit), "cat-file", "-t", "v0.5.0"]).stdout.strip(), "tag")
        self.assertEqual(run(["git", "-C", str(self.kit), "tag", "-n1", "v0.5.0"]).stdout.split(None, 1)[1].strip(), "maprisma-kit 0.5.0: summary")
        code, _, err = self.kit_call("tag", "0.5.0")
        self.assertEqual(code, 1)
        self.assertIn("tag v0.5.0 already exists", err)

    def test_tag_refusals(self):
        def problems(version="0.5.0"):
            code, _, err = self.kit_call("tag", version, "--write")
            self.assertEqual(code, 1)
            return err

        self.assertIn("version in HEAD is 0.4.0", problems())
        self.kit_call("release", "0.5.0", "--write")
        err = problems()
        self.assertIn("working tree is not clean", err)
        self.commit()
        self.assertIn("TODO stub", problems())
        path = self.kit / "CHANGELOG.md"
        path.write_text(path.read_text().replace(bump.STUB_LINE, "- Something."))
        self.commit()
        # every check on its own
        checks = [
            ("tray/Cargo.toml", 'version = "0.5.0", default', 'version = "0.4.9", default', "pins 0.4.9"),
            ("applet/Cargo.toml", 'path = "..", ', "", "must be a path dependency"),
            ("tray/Cargo.toml", 'maprisma-kit = { path = "..", version = "0.5.0", default-features = false }', 'maprisma-kit = "0.5.0"',
             "= '0.5.0' must be a path dependency inside the kit"),
            ("Cargo.lock", 'name = "maprisma-kit-tray"\nversion = "0.5.0"', 'name = "maprisma-kit-tray"\nversion = "0.4.0"', "Cargo.lock in HEAD"),
            ("Cargo.lock", 'name = "maprisma-kit-applet"\n', 'name = "maprisma-kit-applet2"\n', "Cargo.lock in HEAD has no maprisma-kit-applet entry"),
            ("CHANGELOG.md", "## [0.5.0]", "## [0.5.9]", "no [0.5.0] section"),
        ]
        for rel, old, new, message in checks:
            with self.subTest(rel=rel, message=message):
                path = self.kit / rel
                text = path.read_text()
                self.assertIn(old, text)
                path.write_text(text.replace(old, new))
                self.commit(f"break {rel}")
                self.assertIn(message, problems())
                path.write_text(text)
                self.commit(f"fix {rel}")
        self.assertEqual(self.kit_call("tag", "0.5.0")[0], 0)
        # other (registry) dependencies of a member are fine
        tray = self.kit / "tray/Cargo.toml"
        tray.write_text(tray.read_text() + 'serde = "1"\n')
        self.commit("serde")
        self.assertEqual(self.kit_call("tag", "0.5.0")[0], 0)
        # git itself refusing the tag is reported
        (self.kit / ".git/refs/tags").mkdir(parents=True, exist_ok=True)
        (self.kit / ".git/refs/tags/v0.5.0.lock").write_text("")
        code, _, err = self.kit_call("tag", "0.5.0", "--write")
        self.assertEqual(code, 1)
        self.assertIn("git tag failed", err)

    def test_release_and_tag_need_their_files(self):
        run(["git", "-C", str(self.kit), "rm", "-q", "Cargo.lock"])
        self.commit("no lock")
        self.assertIn("missing", self.kit_call("release", "0.5.0")[2])
        self.assertIn("HEAD has no Cargo.lock", self.kit_call("tag", "0.4.0")[2])
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            bump.main([])

    def test_no_git_checkout(self):
        shutil.rmtree(self.kit / ".git")
        self.assertIn("not a git checkout", self.kit_call("tag", "0.4.0")[2])


@unittest.skipUnless(HAVE_CARGO, "needs cargo")
class ConsumersCommandTest(unittest.TestCase):
    """A local kit repo with tags v0.4.0 and v0.5.0 and an app workspace locked at v0.4.0."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.home = self.tmp / "cargo-home"
        env = mock.patch.dict(os.environ, {**GIT_ENV, "CARGO_HOME": str(self.home)})
        env.start()
        self.addCleanup(env.stop)
        self.kit = self.tmp / "maprisma-kit-rs"
        make_kit(self.kit, "0.4.0")
        run(["git", "init", "-q", "-b", "main", str(self.kit)])
        run(["git", "-C", str(self.kit), "add", "-A"])
        run(["git", "-C", str(self.kit), "commit", "-qm", "0.4.0"])
        run(["git", "-C", str(self.kit), "tag", "-a", "v0.4.0", "-m", "0.4.0"])
        make_kit(self.kit, "0.5.0")
        run(["git", "-C", str(self.kit), "commit", "-qam", "0.5.0"])
        run(["git", "-C", str(self.kit), "tag", "-a", "v0.5.0", "-m", "0.5.0"])
        self.url = self.kit.as_uri()
        # an unrelated, unpinned git dependency: its locked commit must stay
        self.other = self.tmp / "other"
        write(self.other / "Cargo.toml", '[package]\nname = "other"\nversion = "0.1.0"\nedition = "2021"\n')
        write(self.other / "src/lib.rs", "")
        run(["git", "init", "-q", "-b", "main", str(self.other)])
        run(["git", "-C", str(self.other), "add", "-A"])
        run(["git", "-C", str(self.other), "commit", "-qm", "A"])
        self.other_a = run(["git", "-C", str(self.other), "rev-parse", "HEAD"]).stdout.strip()
        self.app = self.tmp / "app"
        write(self.app / "Cargo.toml", textwrap.dedent(
            """\
            [workspace]
            members = ["main", "bar"]
            resolver = "2"
            """
        ))
        self.main = write(self.app / "main/Cargo.toml", textwrap.dedent(
            f"""\
            [package]
            name = "app"
            version = "1.0.0"
            edition = "2021"

            [dependencies]
            maprisma-kit = {{ git = "{self.url}", tag = "v0.4.0", features = ["present"] }} # pinned
            other = {{ git = "{self.other.as_uri()}" }}
            """
        ))
        self.bar = write(self.app / "bar/Cargo.toml", textwrap.dedent(
            f"""\
            [package]
            name = "app-bar"
            version = "1.0.0"
            edition = "2021"

            [dependencies.maprisma-kit-tray]
            git = "{self.url}"
            tag = "v0.4.0"
            """
        ))
        write(self.app / "main/src/lib.rs", "")
        write(self.app / "bar/src/lib.rs", "")
        write(self.app / "target/x/Cargo.toml", f'[dependencies]\nmaprisma-kit = {{ path = "{self.kit}" }}\n')
        run(["cargo", "generate-lockfile"], cwd=self.app)
        self.lock = self.app / "Cargo.lock"
        self.assertIn("tag=v0.4.0", self.lock.read_text())
        self.assertIn(self.other_a, self.lock.read_text())
        write(self.other / "src/lib.rs", "// B\n")
        run(["git", "-C", str(self.other), "commit", "-qam", "B"])
        # put v0.5.0 into cargo's git cache, as an app already on it would have
        warm = self.tmp / "warm"
        write(warm / "Cargo.toml", f'[package]\nname = "warm"\nversion = "0.0.0"\nedition = "2021"\n\n[dependencies]\nmaprisma-kit = {{ git = "{self.url}", tag = "v0.5.0" }}\n')
        write(warm / "src/lib.rs", "")
        run(["cargo", "generate-lockfile"], cwd=warm)

    def consumers(self, *argv):
        return call(["--kit-root", str(self.kit), "consumers", *argv])

    def test_dry_run_changes_nothing(self):
        before = {p: p.read_bytes() for p in (self.main, self.bar, self.lock)}
        code, out, _ = self.consumers("0.5.0", str(self.app))
        self.assertEqual(code, 0, out)
        self.assertIn("Would update", out)
        self.assertIn("dependencies.maprisma-kit: v0.4.0 -> v0.5.0", out)
        self.assertIn(f"Would refresh {self.lock}: offline (tag in cargo's git cache)", out)
        self.assertIn("Dry run: 2 Cargo.toml file(s) and 1 Cargo.lock file(s)", out)
        self.assertEqual(before, {p: p.read_bytes() for p in before})

    def test_write_moves_manifests_and_lock(self):
        code, out, err = self.consumers("0.5.0", str(self.app), "--write")
        self.assertEqual(code, 0, out + err)
        self.assertIn(f'tag = "v0.5.0", features = ["present"] }} # pinned', self.main.read_text())
        self.assertIn('tag = "v0.5.0"', self.bar.read_text())
        lock = self.lock.read_text()
        self.assertNotIn("tag=v0.4.0", lock)
        self.assertEqual(lock.count("tag=v0.5.0"), 2)
        self.assertIn(self.other_a, lock)  # the unrelated git dependency stayed where it was
        self.assertEqual(out.count("Refreshed"), 1)
        self.assertIn("lock: maprisma-kit 0.5.0", out)
        # the lock now matches the manifests
        self.assertEqual(run(["cargo", "update", "--workspace", "--offline", "--locked"], cwd=self.app, check=False).returncode, 0)
        # second run: nothing to do
        code, out, _ = self.consumers("0.5.0", str(self.app), "--write")
        self.assertEqual((code, out.strip()), (0, "No maprisma-kit dependencies needed updating."))

    def test_tag_cached(self):
        self.assertTrue(bump.tag_cached("v0.5.0"))
        self.assertFalse(bump.tag_cached("v9.9.9"))

    def test_offline_without_cached_tag_reports_network(self):
        shutil.rmtree(self.home)  # nothing cached: the offline refresh must fail
        code, out, _ = self.consumers("0.5.0", str(self.app))
        self.assertIn("needs the network", out)
        code, out, _ = self.consumers("0.5.0", str(self.app), "--write")
        self.assertEqual(code, 1)
        self.assertIn("Not refreshed:", out)
        self.assertIn("--online): error:", out)
        self.assertIn("tag=v0.4.0", self.lock.read_text())
        self.assertIn('tag = "v0.5.0"', self.main.read_text())  # manifests are written first
        code, out, _ = self.consumers("0.5.0", str(self.app), "--write", "--online")
        self.assertEqual(code, 0, out)
        self.assertNotIn("tag=v0.4.0", self.lock.read_text())
        self.assertIn(self.other_a, self.lock.read_text())  # online too, the unrelated git dependency stays

    def test_dev_override_skips_lock(self):
        write(self.app / ".cargo/config.toml", f'[patch."{self.url}"]\nmaprisma-kit = {{ path = "{self.kit}" }}\n')
        before = self.lock.read_bytes()
        code, out, _ = self.consumers("0.5.0", str(self.app))
        self.assertEqual(code, 0)
        self.assertIn("Skipped", out)
        self.assertNotIn("Would refresh", out)
        code, out, _ = self.consumers("0.5.0", str(self.app), "--write")
        self.assertEqual(code, 1)
        self.assertIn("dev override", out)
        self.assertEqual(self.lock.read_bytes(), before)

    def test_patch_in_cargo_home_skips_lock(self):
        write(self.home / "config.toml", f'[patch."{self.url}"]\nmaprisma-kit = {{ path = "/x" }}\n')
        out = self.consumers("0.5.0", str(self.app))[1]
        self.assertIn("Skipped", out)
        self.assertEqual(out.count("config.toml"), 1)

    def test_override_files_are_listed_once(self):
        # CARGO_HOME inside the app: its config is both an ancestor config and the home config
        home = self.app / ".cargo"
        write(home / "config.toml", f'[patch."{self.url}"]\nmaprisma-kit = {{ path = "/x" }}\n')
        write(self.app / ".cargo/config", "not [ toml")  # unreadable configs are skipped
        with mock.patch.dict(os.environ, {"CARGO_HOME": str(home)}):
            self.assertEqual(bump.kit_overrides(self.app), [home / "config.toml"])

    def test_replace_in_workspace_manifest_skips_lock(self):
        root = self.app / "Cargo.toml"
        root.write_text(root.read_text() + f'\n[replace]\n"{self.url}#maprisma-kit:0.4.0" = {{ path = "{self.kit}" }}\n')
        code, out, _ = self.consumers("0.5.0", str(self.app), "--write")
        self.assertEqual(code, 1)
        self.assertIn(f"dev override is active ({root.resolve()})", out)

    def test_cargo_config_of_the_callers_folder_does_not_leak(self):
        # cargo reads .cargo/config.toml from its working folder: the tool must run it in the app
        elsewhere = self.tmp / "elsewhere"
        write(elsewhere / ".cargo/config.toml", f'[patch."{self.url}"]\nmaprisma-kit = {{ path = "{self.kit}" }}\n')
        old = os.getcwd()
        os.chdir(elsewhere)
        self.addCleanup(os.chdir, old)
        code, out, err = self.consumers("0.5.0", str(self.app), "--write")
        self.assertEqual(code, 0, out + err)
        lock = tomllib.loads(self.lock.read_text())
        kit = [p for p in lock["package"] if p["name"].startswith("maprisma-kit")]
        self.assertEqual(len(kit), 2)
        self.assertTrue(all("tag=v0.5.0" in p.get("source", "") for p in kit), kit)

    def test_workspace_root(self):
        self.assertEqual(bump.workspace_root(self.main), self.app.resolve())
        self.lock.unlink()
        self.assertEqual(bump.workspace_root(self.main), self.app.resolve())
        code, out, _ = self.consumers("0.5.0", str(self.app), "--write")
        self.assertEqual(code, 0)
        self.assertIn(f"No Cargo.lock in {self.app.resolve()}", out)

    def test_plans_everything_before_writing(self):
        bad = write(self.app / "zz/Cargo.toml", '[dependencies]\nmaprisma-kit = { path = "../k" }\n')
        before = self.main.read_bytes()
        code, _, err = self.consumers("0.5.0", str(self.app), "--write")
        self.assertEqual(code, 1)
        self.assertIn(str(bad.resolve()), err)
        self.assertEqual(self.main.read_bytes(), before)

    def test_write_keeps_mode(self):
        self.main.chmod(0o640)
        self.consumers("0.5.0", str(self.app), "--write")
        self.assertEqual(self.main.stat().st_mode & 0o777, 0o640)
        self.assertEqual([p.name for p in self.main.parent.iterdir() if p.name.endswith(".tmp")], [])

    def test_bad_arguments_and_missing_tag_warning(self):
        self.assertEqual(self.consumers("v0.5.0", str(self.app))[0], 1)
        self.assertEqual(self.consumers("0.5.0", str(self.tmp / "missing"))[0], 1)
        code, _, err = self.consumers("0.6.0", str(self.app))
        self.assertEqual(code, 0)
        self.assertIn("has no tag v0.6.0", err)
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            bump.main(["consumers", "0.5.0"])

    def test_kit_itself_is_skipped(self):
        code, out, _ = self.consumers("0.5.0", str(self.kit))
        self.assertEqual((code, out.strip()), (0, "No maprisma-kit dependencies needed updating."))


if __name__ == "__main__":
    unittest.main()
