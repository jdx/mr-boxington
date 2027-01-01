# Releasing

Nobody tags, publishes or bumps a version by hand. A release is made from one commit
of `main`, on a branch of its own, and nothing is signed or published before the
maintainer has confirmed that commit with a passkey.

```text
main             A --- B --- C --- D --- M
                        \               /
release/2.8.0            R ------------'
```

`R` is the release commit and carries the tags. `C` and `D` go into the next release,
and `M` merges this one back.

## The flow

1. `start-release.yml` runs daily and takes the newest commit on `main` whose check
   `final` passed. If the last release is at least 6.5 days old and a `feat` or `fix`
   was merged since, it sets the versions, writes the changelogs, and opens a pull
   request from `release/<version>`. `[release]` in `communique.toml` has these rules.
2. It starts `release-plz.yml` on `main`, which runs all of `ci.yml` on exactly that
   commit, not on its merge with `main`.
3. `release.yml` builds the files, another job compiles the crates, Claude writes the
   notes, and Claude looks for obvious malware in the changes since the last release.
   The report only informs. None of these jobs has a key for signing or publishing.
4. The run waits in the environment `release`. The maintainer confirms the commit on
   <https://releases.jdx.dev>, next to the notes and the report. One confirmation
   covers all jobs of the release for 24 hours.
5. The macOS program is signed and notarized, and the packslip is signed. All files go
   into a draft.
6. If the branch is still at the confirmed commit, the crates are published, then the
   draft, and the libraries are tagged. A release is therefore never visible without
   its files, and none changes after immutable releases lock the tag and the files.
7. The branch is merged back into `main` with a merge commit.

Later merges don't change the branch, and a conflict with `main` can't hold up the
release.

## Start one by hand

```sh
gh workflow run start-release.yml -R jdx/mr-boxington -f dry-run=true
```

shows the next versions and the changed files. Without `dry-run`, a release starts
at any time, also without a `feat` or `fix`.

## Change or give up a release that isn't out

Merge the fix into `main` and wait for its `final` check. Reject the waiting run on
the release site, and cut the branch again from the newest commit:

```sh
gh workflow run start-release.yml -R jdx/mr-boxington -f replace=true
```

If a check of the release pull request failed, the next start does that by itself.
When the next version is another one than before, such as after a first `feat`, both
stop and say so. Close the old pull request then, and start again.

To give up on a release, reject it and close its pull request. The next start makes
the same version again.

**Never merge, squash, rebase or force-push a release pull request by hand.** The tag
has to stay in the history of `main`. Also never push a branch called `release`: Git
can't store it next to `release/<version>`.

## Versions

The crates do not share a version. `mbx` and `mbx-cache-protocol` each have an
independent one, because each carries a stability promise the other should not
be able to break: the CLI's surface is its commands and JSON output, and the
protocol crate's is the remote cache wire contract that `jdx/mr-boxington-cache` depends
on. `mbx-cache-core`, `mbx-cache-rustc`, and `mbx-cache-cc` are internals;
they share the `mbx-internals` version group, move together, and stay on `0.x`
so their APIs may change in a minor release. `mbx-cache-cargo` and
`mbx-cache-store` release independently on `0.x`.

Do not edit versions in an ordinary pull request. `scripts/release.py` owns
every number, and refuses to start a release from one that has no tag. If an API break is intended, the pull request should say so
and leave the version alone.

Declare an intended break with `!` in the conventional commit title and a
`BREAKING CHANGE:` footer. These markers apply to every crate touched by the
commit, regardless of scope. Isolate a breaking pre-1.0 subcrate change from
`mbx` changes so it does not trigger a CLI major release. A breaking CLI change
requires explicit maintainer agreement; see [AGENTS.md](AGENTS.md).

`scripts/release.py prepare` computes each line from the commits since the crate's
last tag that touched its folder, the README and the `[workspace.package]` fields that
every crate contains, or, for `mbx`, `Cargo.lock`:

| Biggest change | `mbx` | The libraries, on `0.x` |
| --- | --- | --- |
| A break | major | minor |
| `feat` | minor | patch |
| Anything else | patch | patch |

A crate also gets a patch version when a workspace crate that it needs gets a new
one, and the path dependencies' version requirements follow. So `mbx` is part of
every release, and the release is named after its version. The `mbx` CLI is on
`2.x`; the internal crates stay on `0.x`: the CLI depending on a `0.x` library is
normal, and the library target inside `mbx` is `#[doc(hidden)]` so none of those
types are part of the promise. See
[protocol compatibility](docs/protocol-compatibility.md) for the promise each
version line makes.

A break in a library doesn't have to be declared. cargo-semver-checks compares each
changed library with its last tag, and a break that it finds counts like a declared
one. It has to compile the libraries for that, so it runs in a job of
`start-release.yml` that can't push, and only the names of the crates go on to the
next job. `mbx` is released without it: the check reads the library target, which is
not part of the CLI's promise, so it would force a major CLI release for a change to
an internal type. An intended CLI break is declared with `!` and a
`BREAKING CHANGE:` footer as described above.

## Tags and asset names

The `mbx` crate is tagged `v{version}`, and GitHub makes that tag with the release.
The library crates are published to crates.io but get no GitHub release of their own.
Those with a new version are tagged `{crate}-v{version}` right after, and the next
release counts from these tags. Asset names carry no version
(`mbx-x86_64-unknown-linux-gnu.tar.gz`), which is what keeps
`releases/latest/download/…` a stable URL.

## Who signs

`.github/workflows/release.yml@refs/heads/main` signs the packslip and the
attestations. Installers such as mise remember the workflow file, so **keep its name**,
and sign releases nowhere else. The attestations name the commit of `main` that the
workflow came from. The packslip names the commit that was built, which is the tagged
one.

## Setup this depends on

These settings live outside the repository and are required for secure,
successful releases:

- **The environment `release`** with the release site's rule, only the branch `main`,
  and no bypass for administrators. Without the rule, nothing waits. The secrets below
  are stored for the repository. They can move into this environment without a change
  to the workflows, except `RELEASE_PLZ_TOKEN`, which jobs outside of it use too.
- **Immutable releases enabled for the repository** — draft files remain
  replaceable, then GitHub locks the tag and every file when the draft is
  published. This also gives consumers a release attestation they can verify
  independently of `SHA256SUMS`.
- **Merge commits allowed**, in the repository settings and in the ruleset of `main`.
- **`RELEASE_PLZ_TOKEN`** — a PAT with `contents: write` and
  `pull-requests: write` that may create tags. The default `GITHUB_TOKEN` cannot be
  used: pushes made with it do not trigger workflows, so the release PR would never
  run CI.
- **`ANTHROPIC_FEDERATION_RULE_ID`** and **`ANTHROPIC_ORGANIZATION_ID`** —
  repository variables that let Communiqué sign in to Claude through GitHub OIDC. The
  rule only accepts `release-plz.yml` on `main`. Without notes there is no release.
- **`CERTIFICATES_P12`** and **`CERTIFICATES_P12_PASS`** — the base64-encoded
  Developer ID Application certificate and its password used by the other
  jdx.dev CLI release workflows. The program is signed as
  `Developer ID Application: Jeffrey Dickey (4993Y37DX6)`.
- **`APPLE_API_KEY_P8`, `APPLE_API_KEY_ID`, and `APPLE_API_ISSUER_ID`** — an App
  Store Connect **team** API key with the Developer role, base64-encoded, plus
  its key and issuer identifiers. It has to be a team key rather than an
  individual one: `notarytool` takes an issuer only for team keys and rejects it
  for individual keys. All three are required: the release fails rather
  than publishing a macOS binary without Gatekeeper approval. See
  [Notarization](#notarization).
- **A crates.io Trusted Publisher for every published crate** — `mbx`,
  `mbx-cache-cargo`, `mbx-cache-cc`, `mbx-cache-core`, `mbx-cache-protocol`,
  `mbx-cache-rustc`, and `mbx-cache-store` — naming this repository, the
  workflow file `release-plz.yml` and the environment `release`. Publishing is
  OIDC-only; no registry token exists anywhere. **Renaming `release-plz.yml` breaks
  publishing** until the trusted publishers are updated to match; release-plz itself
  isn't used. A crate that does not exist on crates.io yet cannot be created this
  way — publish its first version by hand with a `publish-new` token, configure its
  trusted publisher, and push its tag.

## Notarization

Signing proves who built the binary; notarization is what Gatekeeper asks for
when the archive carries the quarantine bit, which is to say when someone
downloaded it from the releases page in a browser rather than with `curl`. An
un-notarized binary is blocked there behind a "cannot be verified" dialog.
Getting past it takes a deliberate override — approving the binary under Privacy
& Security, or stripping `com.apple.quarantine` by hand — which is not something
to ask of someone installing a build tool.

The ticket lives on Apple's side and is never stapled into the archive.
`stapler` writes tickets into bundles, disk images, and installer packages, and
`mbx` is a bare Mach-O executable in a tarball — none of those. Gatekeeper
resolves the ticket online instead, which is the normal arrangement for a CLI
distributed this way. Two consequences worth knowing:

- The archive contains the exact binary submitted for notarization. Nothing may
  re-sign, strip, or rewrite it after notarization, or the ticket no longer
  matches what a user runs.
- A machine with no network reaching Apple cannot confirm the ticket. That is
  the trade a non-bundle CLI makes; the alternative is shipping a `.pkg`.

Apple accepting the program is the gate: the job `Sign for macOS` fails when the
answer is anything else, and shows Apple's reasons.

## When a release goes wrong

**A run stopped halfway:** fix the cause and repeat its failed jobs. What is out
already isn't published twice. Once the first crate may be public, the release can't be
replaced anymore, because crates.io never takes a version twice.

**The API check failed:** `start-release.yml` stops before anything is pushed. If it
says that the libraries changed since they were checked, start it again.

**Merging back failed because of a conflict:** the release is out all the same. Merge
`main` into the release branch, resolve the conflict, and push. Then start
`release-plz.yml` again with that branch. It only tests and merges then. No other
release can start before.

**A published file is wrong:** release a new version. GitHub doesn't let anybody
change the files of a published release.

**To try the build alone,** run `release.yml` by hand on any branch. It builds all
files and attaches them to the run, without signing or publishing anything.
