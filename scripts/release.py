#!/usr/bin/env python3
"""The crate-specific steps of a release. RELEASING.md describes the whole process.

  release.py api-check   find public API breaks; compiles, so never next to a secret
  release.py prepare     set the next versions; communique's version command
  release.py crates      list the crates that the release commit gives a new version
  release.py tag-crates  tag those crates, once they are published

None of them commits or pushes. Only `tag-crates` changes anything on GitHub.

The crates promise different things, so they don't share a version:

- `mbx` promises its commands and its JSON output, and `mbx-cache-protocol` a wire
  contract that the cache server depends on. Neither should be forced to a major
  version by the other.
- `mbx-cache-core`, `-rustc` and `-cc` are internals without a promise. They move
  together and stay on 0.x, where a minor version may break something.
- `mbx-cache-cargo` and `-store` are on 0.x too, each on its own.
"""

import datetime
import functools
import os
import re
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

REPOSITORY = "https://github.com/jdx/mr-boxington"
MAIN = "mbx"
GROUP = ("mbx-cache-core", "mbx-cache-rustc", "mbx-cache-cc")
DOCS = Path("docs/cli/index.md")

PATCH, MINOR, BREAKING = range(3)
TITLE = re.compile(r"^(?P<type>[A-Za-z]+)(?:\((?P<scope>[^)]*)\))?(?P<breaking>!)?: +(?P<text>.+)$")
FOOTER = re.compile(r"^BREAKING[ -]CHANGE: +\S", re.MULTILINE)
RELEASE = re.compile(r"^chore(\([^)]*\))?: release\b")
SECTIONS = {"feat": "Added", "fix": "Fixed", "security": "Security"}


def fail(message):
    sys.exit(f"error: {message}")


def run(*command):
    result = subprocess.run(command, stdout=subprocess.PIPE, text=True)
    if result.returncode:
        fail(f"{' '.join(command[:3])} failed")
    return result.stdout


def differs(old, new, *paths):
    status = subprocess.run(["git", "diff", "--quiet", old, new, "--", *paths]).returncode
    if status > 1:
        fail(f"git can't compare {old} with {new}")
    return status == 1


class Crate:
    def __init__(self, directory):
        self.directory = directory
        self.manifest = directory / "Cargo.toml"
        package = tomllib.loads(self.manifest.read_text())
        self.name = package["package"]["name"]
        self.version = package["package"]["version"]
        # Only what users of the crate get. A development dependency on a crate of
        # this workspace would not need a version.
        self.needs = [name for name in package.get("dependencies", {}) if name.startswith("mbx-")]
        self.commits = []
        self.has_new_lock = False
        self.next = None

    @property
    def tag(self):
        return tag_for(self.name, self.version)

    @property
    def is_library(self):
        # The library target of `mbx` is internal, so its API may change freely.
        return self.name != MAIN

    def paths(self):
        # Every crate contains the README of the workspace.
        return [str(self.directory), "README.md"]


def tag_for(name, version):
    return f"v{version}" if name == MAIN else f"{name}-v{version}"


def workspace():
    """All crates, those that others need first."""
    members = tomllib.loads(Path("Cargo.toml").read_text())["workspace"]["members"]
    left = {crate.name: crate for crate in map(Crate, map(Path, members))}
    crates = {}
    while left:
        ready = [c for c in left.values() if all(need in crates for need in c.needs)]
        if not ready:
            fail(f"these crates need each other: {', '.join(left)}")
        for crate in ready:
            crates[crate.name] = left.pop(crate.name)
    return crates


def changes_metadata(commit):
    """Whether a commit changes what every crate takes from the workspace, like `rust-version`."""
    old, new = (tomllib.loads(run("git", "show", f"{at}:Cargo.toml"))["workspace"].get("package")
                for at in (f"{commit}^", commit))
    return old != new


def find_changes(crates):
    metadata = functools.cache(changes_metadata)
    for crate in crates.values():
        if subprocess.run(["git", "rev-parse", "-q", "--verify", f"refs/tags/{crate.tag}^{{commit}}"],
                          stdout=subprocess.DEVNULL).returncode:
            fail(f"{crate.name} is at {crate.version}, but the tag {crate.tag} doesn't exist. "
                 "Repeat the job that published it")
        new = f"refs/tags/{crate.tag}..HEAD"
        own = set(run("git", "rev-list", "--no-merges", new, "--", *crate.paths()).split())
        log = run("git", "log", "--no-merges", "--format=%H%x00%s%x00%b%x1e", new,
                  "--", "Cargo.toml", *crate.paths())
        for entry in log.split("\x1e")[:-1]:
            commit, title, body = entry.strip("\n").split("\0")
            if not RELEASE.match(title) and (commit in own or metadata(commit)):
                crate.commits.append((commit, title, body))
        # The published binaries are built with it.
        if crate.name == MAIN:
            crate.has_new_lock = differs(f"refs/tags/{crate.tag}", "HEAD", "Cargo.lock")


def size_of(commits):
    size = PATCH
    for _, title, body in commits:
        parts = TITLE.match(title)
        if FOOTER.search(body) or parts and parts["breaking"]:
            return BREAKING
        if parts and parts["type"] == "feat":
            size = MINOR
    return size


def bump(version, size):
    major, minor, patch = map(int, version.split("."))
    # On 0.x, cargo takes a new minor version for incompatible.
    if major == 0:
        return f"0.{minor + 1}.0" if size == BREAKING else f"0.{minor}.{patch + 1}"
    if size == BREAKING:
        return f"{major + 1}.0.0"
    return f"{major}.{minor + 1}.0" if size == MINOR else f"{major}.{minor}.{patch + 1}"


def number(version):
    return tuple(map(int, version.split(".")))


def choose_versions(crates, broken):
    for crate in crates.values():
        if crate.commits:
            size = BREAKING if crate.name in broken else size_of(crate.commits)
            crate.next = bump(crate.version, size)
        elif crate.has_new_lock:
            crate.next = bump(crate.version, PATCH)
    # A crate also gets a new version when one that it needs does. The crates of the
    # group are released together, which can move another one that needs them.
    while True:
        before = [crate.next for crate in crates.values()]
        for crate in crates.values():
            if not crate.next and any(crates[need].next for need in crate.needs):
                crate.next = bump(crate.version, PATCH)
        moved = [crates[name].next for name in GROUP if crates[name].next]
        if moved:
            newest = max(moved, key=number)
            for name in GROUP:
                crates[name].next = newest
        if before == [crate.next for crate in crates.values()]:
            return


def changelog_entries(crate, crates):
    """Sections and their lines, in the form that the changelogs have always had."""
    sections = {}
    for _, title, body in crate.commits:
        parts = TITLE.match(title)
        section, line = "Other", title
        if parts:
            section = SECTIONS.get(parts["type"], "Other")
            line = f"*({parts['scope']})* " if parts["scope"] else ""
            line += "[**breaking**] " if parts["breaking"] or FOOTER.search(body) else ""
            line += parts["text"]
        line = re.sub(r"\(#([0-9]+)\)", rf"([#\1]({REPOSITORY}/pull/\1))", line)
        sections.setdefault(section, []).append(line)
    if not sections:
        if updated := [need for need in crate.needs if crates[need].next]:
            line = f"updated the following local packages: {', '.join(updated)}"
        elif crate.has_new_lock:
            line = "update Cargo.lock dependencies"
        else:
            line = f"released together with {' and '.join(n for n in GROUP if n != crate.name)}"
        sections["Other"] = [line]
    return dict(sorted(sections.items()))


def changelog_section(crate, crates, today):
    old, new = crate.tag, tag_for(crate.name, crate.next)
    text = f"## [{crate.next}]({REPOSITORY}/compare/{old}...{new}) - {today}\n"
    for section, lines in changelog_entries(crate, crates).items():
        text += f"\n### {section}\n\n" + "".join(f"- {line}\n" for line in lines)
    return text


def replace_once(path, old, new):
    text = path.read_text()
    if text.count(old) != 1:
        fail(f"{path} has {text.count(old)} times {old!r} instead of once")
    path.write_text(text.replace(old, new))


def write_versions(crates, today):
    for crate in crates.values():
        if not crate.next:
            continue
        replace_once(crate.manifest, f'\nversion = "{crate.version}"\n', f'\nversion = "{crate.next}"\n')
        for need in map(crates.get, crate.needs):
            if need.next:
                start = f'\n{need.name} = {{ path = "../{need.directory.name}", version = '
                replace_once(crate.manifest, f'{start}"{need.version}"', f'{start}"{need.next}"')
        start = f'\n[[package]]\nname = "{crate.name}"\nversion = '
        replace_once(Path("Cargo.lock"), f'{start}"{crate.version}"\n', f'{start}"{crate.next}"\n')
        changelog = crate.directory / "CHANGELOG.md"
        above, below = changelog.read_text().split("\n## [Unreleased]\n\n")
        section = changelog_section(crate, crates, today)
        changelog.write_text(f"{above}\n## [Unreleased]\n\n{section}\n{below}")
    main = crates[MAIN]
    # The reference is generated, but that needs a compiled mbx. CI checks that
    # generating it gives the same.
    replace_once(DOCS, f"\n**Version:** {main.version}\n", f"\n**Version:** {main.next}\n")


def broken_apis(crates):
    """What `api-check` found, from the job before."""
    checked = os.environ.get("RELEASE_API_CHECK", "")
    if checked == "skip":
        return set()
    commit, *broken = checked.split() or [""]
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        fail("RELEASE_API_CHECK has to be the output of `release.py api-check`, or `skip`")
    libraries = [crate for crate in crates.values() if crate.is_library]
    if unknown := set(broken) - {crate.name for crate in libraries}:
        fail(f"RELEASE_API_CHECK names unknown crates: {', '.join(sorted(unknown))}")
    # main can have moved since. That only matters if the libraries did.
    paths = [str(crate.directory) for crate in libraries]
    if differs(commit, "HEAD", "Cargo.toml", *paths):
        fail(f"the libraries have changed since {commit[:10]}, where their API was checked. Start again")
    return set(broken)


def prepare():
    crates = workspace()
    broken = broken_apis(crates)
    find_changes(crates)
    choose_versions(crates, broken)
    main = crates[MAIN]
    # It needs all the others, so without it there is nothing.
    if not main.next:
        print("No crate has changed")
        return
    today = datetime.datetime.now(datetime.timezone.utc).date().isoformat()
    notes = "| Crate | From | To |\n|---|---|---|\n"
    for crate in crates.values():
        if crate.next:
            why = " (API break)" if crate.name in broken else ""
            notes += f"| `{crate.name}` | {crate.version} | {crate.next}{why} |\n"
    notes += "\n" + changelog_section(main, crates, today)
    write_versions(crates, today)
    print(notes)
    for variable, text in (("COMMUNIQUE_VERSION_FILE", main.next), ("COMMUNIQUE_NOTES_FILE", notes)):
        if path := os.environ.get(variable):
            Path(path).write_text(text)


def api_check():
    crates = workspace()
    find_changes(crates)
    broken = []
    for crate in crates.values():
        if not crate.is_library or not crate.commits:
            continue
        # Against the tagged source, not crates.io: a published crate can stop
        # compiling when a crate that it needs gets a newer version.
        with tempfile.TemporaryDirectory() as folder:
            old = Path(folder) / "old"
            run("git", "worktree", "add", "--quiet", "--detach", str(old), f"refs/tags/{crate.tag}")
            # As if it were a minor version, which may add something but break nothing.
            command = ["cargo", "semver-checks", "check-release", "--package", crate.name,
                       "--baseline-root", str(old), "--release-type", "minor"]
            status = subprocess.run(command, stdout=sys.stderr).returncode
            run("git", "worktree", "remove", "--force", str(old))
        if status == 100:
            broken.append(crate.name)
        elif status:
            fail(f"cargo-semver-checks couldn't check {crate.name}")
    print(run("git", "rev-parse", "HEAD").strip(), *broken)


def new_crates(commit):
    """Name, version and tag of the crates that a release commit gives a new version."""
    def versions(at):
        members = tomllib.loads(run("git", "show", f"{at}:Cargo.toml"))["workspace"]["members"]
        packages = (tomllib.loads(run("git", "show", f"{at}:{m}/Cargo.toml"))["package"] for m in members)
        return {package["name"]: package["version"] for package in packages}
    before = versions(f"{commit}^")
    return [(name, version, tag_for(name, version))
            for name, version in versions(commit).items() if before.get(name) != version]


def tag_crates():
    """GitHub makes the tag of `mbx` with its release. The libraries have no release."""
    repository = os.environ["GITHUB_REPOSITORY"]
    commit = run("git", "rev-parse", "HEAD").strip()
    # `mbx` first: its tag shows that the crates are out.
    for name, _, tag in sorted(new_crates("HEAD"), key=lambda crate: crate[0] != MAIN):
        refs = run("gh", "api", f"repos/{repository}/git/matching-refs/tags/{tag}",
                   "--jq", '.[] | "\\(.ref) \\(.object.sha)"').splitlines()
        existing = dict(line.split() for line in refs).get(f"refs/tags/{tag}")
        if existing == commit:
            print(f"{tag} exists already")
        elif existing:
            fail(f"{tag} exists already, but points to {existing} instead of {commit}")
        elif name == MAIN:
            fail(f"{tag} isn't published yet")
        else:
            run("gh", "api", f"repos/{repository}/git/refs", "--silent",
                "-f", f"ref=refs/tags/{tag}", "-f", f"sha={commit}")
            print(f"{tag} is on {commit}")


def main(arguments):
    match arguments:
        case ["api-check"]:
            api_check()
        case ["prepare"]:
            prepare()
        case ["crates"]:
            print(" ".join(name for name, _, _ in new_crates("HEAD")))
        case ["tag-crates"]:
            tag_crates()
        case _:
            sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
