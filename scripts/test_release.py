"""Tests release.py in a made-up repository. Nothing here can reach a real one."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("release.py").resolve()
NEEDS = {
    "mbx-cache-protocol": [],
    "mbx-cache-core": ["mbx-cache-protocol"],
    "mbx-cache-rustc": ["mbx-cache-core"],
    "mbx-cache-cc": ["mbx-cache-core"],
    "mbx-cache-store": ["mbx-cache-core"],
    "mbx": ["mbx-cache-core", "mbx-cache-rustc", "mbx-cache-cc", "mbx-cache-store"],
}
VERSIONS = {name: "0.5.0" for name in NEEDS} | {"mbx": "2.7.1"}
GH = """#!/usr/bin/env python3
import json, os, sys
path = os.environ["TAGS"]
tags = json.load(open(path))
values = dict(a.split("=", 1) for a in sys.argv if "=" in a)
if "ref" in values:
    tags[values["ref"]] = values["sha"]
    json.dump(tags, open(path, "w"))
else:
    start = "refs/tags/" + sys.argv[2].split("/tags/")[1]
    for ref, commit in tags.items():
        if ref.startswith(start):
            print(ref, commit)
"""


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name) / "repository"
        self.home = Path(folder.name) / "home"
        self.home.mkdir()
        self.env = {
            "PATH": f"{self.home}:{os.environ['PATH']}",
            "HOME": str(self.home),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "test", "GIT_AUTHOR_EMAIL": "test@example.com",
            "GIT_COMMITTER_NAME": "test", "GIT_COMMITTER_EMAIL": "test@example.com",
            "RELEASE_API_CHECK": "skip",
            "COMMUNIQUE_VERSION_FILE": str(self.home / "version"),
            "GITHUB_REPOSITORY": "example/example",
            "TAGS": str(self.home / "tags.json"),
        }
        members = ", ".join(f'"crates/{name}"' for name in NEEDS)
        self.write("Cargo.toml", f"[workspace]\nmembers = [{members}]\n")
        self.write("README.md", "# Example\n")
        self.write("docs/cli/index.md", f"# mbx\n\n**Version:** {VERSIONS['mbx']}\n")
        lock = ""
        for name, needs in NEEDS.items():
            manifest = f'[package]\nname = "{name}"\nversion = "{VERSIONS[name]}"\n\n[dependencies]\n'
            manifest += "".join(f'{n} = {{ path = "../{n}", version = "{VERSIONS[n]}" }}\n' for n in needs)
            self.write(f"crates/{name}/Cargo.toml", manifest)
            self.write(f"crates/{name}/CHANGELOG.md", "# Changelog\n\n## [Unreleased]\n\n## [0.0.1] - old\n")
            lock += f'\n[[package]]\nname = "{name}"\nversion = "{VERSIONS[name]}"\n'
        self.write("Cargo.lock", "version = 4\n" + lock)
        self.git("init", "-q", "-b", "main")
        self.commit("chore: release v2.7.1")
        for name, version in VERSIONS.items():
            self.git("tag", f"v{version}" if name == "mbx" else f"{name}-v{version}")

    def write(self, path, text):
        path = self.root / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def git(self, *arguments):
        return subprocess.run(["git", *arguments], cwd=self.root, env=self.env, check=True,
                              stdout=subprocess.PIPE, text=True).stdout.strip()

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", message)
        return self.git("rev-parse", "HEAD")

    def change(self, path, message):
        self.write(path, message)
        return self.commit(message)

    def script(self, *arguments, fails=False, **env):
        result = subprocess.run([SCRIPT, *arguments], cwd=self.root, env=self.env | env,
                                capture_output=True, text=True)
        self.assertEqual(result.returncode != 0, fails, result.stderr)
        return result.stderr if fails else result.stdout

    def prepare(self, **env):
        """The crates with a new version."""
        self.script("prepare", **env)
        changed = {}
        for name, version in VERSIONS.items():
            manifest = (self.root / f"crates/{name}/Cargo.toml").read_text()
            new = manifest.split('\nversion = "')[1].split('"')[0]
            if new != version:
                changed[name] = new
        return changed

    def changelog(self, name):
        return (self.root / f"crates/{name}/CHANGELOG.md").read_text()

    def test_workspace_manifest(self):
        text = (self.root / "Cargo.toml").read_text()
        self.change("Cargo.toml", text + "\n[profile.release]\nlto = true\n")
        self.assertEqual(self.prepare(), {})
        self.change("Cargo.toml", text + '\n[workspace.package]\nrust-version = "1.95"\n')
        self.assertEqual(self.prepare().keys(), VERSIONS.keys())

    def test_nothing(self):
        self.change("docs/guide.md", "docs: explain it")
        self.assertEqual(self.prepare(), {})
        self.assertEqual(self.git("status", "--porcelain"), "")
        self.assertFalse((self.home / "version").exists())

    def test_only_the_program(self):
        self.change("crates/mbx/a.rs", "feat(cli): add it (#12)\n\nText")
        self.change("crates/mbx/b.rs", "fix: repair it (#13)")
        self.assertEqual(self.prepare(), {"mbx": "2.8.0"})
        self.assertEqual((self.home / "version").read_text(), "2.8.0")
        self.assertIn("**Version:** 2.8.0\n", (self.root / "docs/cli/index.md").read_text())
        text = self.changelog("mbx")
        self.assertIn("compare/v2.7.1...v2.8.0)", text)
        self.assertIn("### Added\n\n- *(cli)* add it ([#12](https://github.com/jdx/mr-boxington/pull/12))\n\n"
                      "### Fixed\n\n- repair it ([#13]", text)
        self.assertLess(text.index("[Unreleased]"), text.index("[2.8.0]"))
        self.assertLess(text.index("[2.8.0]"), text.index("[0.0.1]"))

    def test_only_the_lock_file(self):
        self.write("Cargo.lock", (self.root / "Cargo.lock").read_text() + "\n# newer\n")
        self.commit("chore(deps): update them")
        self.assertEqual(self.prepare(), {"mbx": "2.7.2"})
        self.assertIn("- update Cargo.lock dependencies\n", self.changelog("mbx"))

    def test_an_internal_crate_moves_its_group_and_what_needs_it(self):
        self.change("crates/mbx-cache-cc/a.rs", "feat: add it")
        self.assertEqual(self.prepare(), {
            "mbx-cache-core": "0.5.1", "mbx-cache-rustc": "0.5.1", "mbx-cache-cc": "0.5.1",
            "mbx-cache-store": "0.5.1", "mbx": "2.7.2"})
        manifest = (self.root / "crates/mbx/Cargo.toml").read_text()
        self.assertIn('mbx-cache-core = { path = "../mbx-cache-core", version = "0.5.1" }', manifest)
        lock = (self.root / "Cargo.lock").read_text()
        self.assertIn('name = "mbx-cache-store"\nversion = "0.5.1"', lock)
        self.assertIn('name = "mbx-cache-protocol"\nversion = "0.5.0"', lock)
        self.assertIn("- updated the following local packages: mbx-cache-core\n", self.changelog("mbx-cache-store"))

    def test_an_api_break(self):
        commit = self.change("crates/mbx-cache-cc/a.rs", "fix: change it")
        expected = {"mbx-cache-core": "0.6.0", "mbx-cache-rustc": "0.6.0", "mbx-cache-cc": "0.6.0",
                    "mbx-cache-store": "0.5.1", "mbx": "2.7.2"}
        # A later change outside of the libraries doesn't matter.
        self.change("docs/guide.md", "docs: explain it")
        self.assertEqual(self.prepare(RELEASE_API_CHECK=f"{commit} mbx-cache-cc"), expected)

    def test_an_outdated_or_wrong_api_check(self):
        commit = self.change("crates/mbx-cache-cc/a.rs", "fix: change it")
        for wrong in ("", "main", f"{commit} mbx", f"{commit} $(id)"):
            self.assertIn("RELEASE_API_CHECK", self.script("prepare", fails=True, RELEASE_API_CHECK=wrong))
        self.change("crates/mbx-cache-cc/a.rs", "fix: change it again")
        self.assertIn("have changed since", self.script("prepare", fails=True, RELEASE_API_CHECK=commit))
        self.assertEqual(self.git("status", "--porcelain"), "")

    def test_a_declared_break(self):
        self.change("crates/mbx-cache-protocol/a.rs", "feat!: change it")
        self.assertEqual(self.prepare()["mbx-cache-protocol"], "0.6.0")
        self.git("restore", ".")
        self.change("crates/mbx/a.rs", "feat: change it\n\nText\n\nBREAKING CHANGE: it is different")
        self.assertEqual(self.prepare()["mbx"], "3.0.0")
        self.assertIn("- [**breaking**] change it\n", self.changelog("mbx"))

    def test_a_release_that_was_merged_back(self):
        self.change("crates/mbx/a.rs", "feat: in the release")
        self.git("switch", "-q", "-c", "release/2.8.0")
        self.script("prepare")
        release = self.commit("chore: release v2.8.0")
        self.git("tag", "v2.8.0")
        self.git("switch", "-q", "main")
        # Merged while the release waited.
        self.change("crates/mbx/b.rs", "fix: after the release")
        self.git("merge", "-q", "--no-ff", "-m", "chore: merge v2.8.0 back into main", release)
        self.script("prepare")
        self.assertEqual((self.home / "version").read_text(), "2.8.1")
        new = self.changelog("mbx").split("## [2.8.0]")[0]
        self.assertIn("- after the release\n", new)
        self.assertNotIn("in the release", new)

    def test_a_missing_tag(self):
        self.change("crates/mbx/a.rs", "fix: repair it")
        self.git("tag", "-d", "mbx-cache-core-v0.5.0")
        self.assertIn("mbx-cache-core-v0.5.0 doesn't exist", self.script("prepare", fails=True))

    def test_tags(self):
        gh = self.home / "gh"
        gh.write_text(GH)
        gh.chmod(0o755)
        tags = self.home / "tags.json"
        self.change("crates/mbx-cache-store/a.rs", "fix: repair it")
        self.script("prepare")
        commit = self.commit("chore: release v2.7.2")
        self.assertEqual(self.script("crates"), "mbx-cache-store mbx\n")

        tags.write_text(json.dumps({"refs/tags/v2.7.20": commit}))
        self.assertIn("v2.7.2 isn't published yet", self.script("tag-crates", fails=True))

        published = {"refs/tags/v2.7.2": commit}
        tags.write_text(json.dumps(published))
        for _ in range(2):
            self.script("tag-crates")
            self.assertEqual(json.loads(tags.read_text()), published | {"refs/tags/mbx-cache-store-v0.5.1": commit})

        tags.write_text(json.dumps(published | {"refs/tags/mbx-cache-store-v0.5.1": "0" * 40}))
        self.assertIn("points to", self.script("tag-crates", fails=True))


if __name__ == "__main__":
    unittest.main()
