# Contributing

Using AI to help write a Discussion, Issue, reply, or pull request is fine.
Review it before you post it, and disclose that AI contributed.

Start with [Discussions](https://github.com/jdx/mr-boxington/discussions) for
questions and proposed changes. For a suspected vulnerability, use the private
reporting process in [SECURITY.md](SECURITY.md).

Bug reports, in Issues or Discussions, are only for problems you ran into while
using mbx. Say what you were trying to do, what you ran, the relevant config,
and what happened. Reports found by reading the source or by having an agent
search the code will be closed.

Comment on someone else's report only if you hit it too and have something new.
Otherwise, 👍 it.

## Set up the repository

Install [mise](https://mise.jdx.dev) and a Rust toolchain through
[rustup](https://rustup.rs), then run from the repository root:

```sh
git submodule update --init --recursive
mise install
rustup target add wasm32-unknown-unknown
mise run build
```

mise provides the repository's tools. Rust is not among them: the toolchain is
whichever one rustup makes current, and any stable release from 1.95, the
workspace's `rust-version`, builds it. In CI, the Linux build, test, and lint
jobs install the current stable release, so a new stable shows up there first.
`compatibility` checks 1.95, `fuzz` and the fixtures in `nightly` use nightly,
and the macOS and Windows jobs use their runner image's Rust.

The submodules provide Bats and its assertion helpers. The WebAssembly target
is required by the end-to-end tests. `mise run build` first builds a bootstrap
mbx, then uses it to build the workspace.

## Make a change

Keep the change focused and explain the behavior it improves. Use conventional
commit subjects and pull request titles such as `docs: clarify cache setup` or
`fix: preserve target paths`. See [AGENTS.md](AGENTS.md) for allowed types and
repository rules.

Do not bump crate versions or edit changelogs in ordinary pull requests.
The release generates both. Breaking markers apply to the whole commit, not
just the named scope. Isolate a breaking API change in a pre-1.0 subcrate from
changes to `mbx` before adding `!` and a `BREAKING CHANGE:` footer. A CLI break
requires explicit maintainer agreement. See [AGENTS.md](AGENTS.md) for the
complete rule and [RELEASING.md](RELEASING.md) for the release process.

## Check your work

```sh
mise run format
mise run ci
```

[hk](https://hk.jdx.dev) runs the same rustfmt and Clippy checks from `hk.pkl`:
`hk check` to verify, `hk fix` to fix, or `hk install --mise` to run them on commit.

`ci` runs formatting and Clippy checks, builds the workspace, verifies generated
docs and site links, and runs Rust and platform behavioral tests. For a focused
iteration, use `mise run test:cargo` or `mise run test:e2e`. See
[test/README.md](test/README.md) for individual Bats cases,
[benchmarks/README.md](benchmarks/README.md) for performance measurements, and
[fuzz/README.md](fuzz/README.md) for parser fuzzing.

## Work on documentation

The README introduces the project. `docs/` contains the VitePress website:
start at `docs/guide.md` for its reading paths and `docs/index.md` for the
landing page. Navigation is in `docs/.vitepress/config.mts`; components and
styles are in `docs/.vitepress/theme/`.

```sh
mise run docs          # generate reference pages and start VitePress
mise run check:docs    # verify generated pages match their declarations
mise run check:links   # build the site and check internal pages and anchors
```

`docs/cli/` is generated. Edit command help in `crates/mbx/src/cli/` or settings
in `crates/mbx/src/config.rs`, run `mise run render:docs`, and include the result
in the change. Do not hand-edit generated pages.

Lead guides with the task and a runnable example. Keep command reference,
conceptual detail, and troubleshooting easy to find without repeating them
across pages. Preserve published anchors when moving sections, and check the
site on a narrow screen as well as a desktop.

### Social previews

The documentation build generates a 1200×630 PNG for each page title using
`docs/.vitepress/social-images.mjs`, the project logo, and the bundled
[Space Grotesk font](docs/.vitepress/fonts/README.md). Rendering needs no remote
service or system fonts. Hashed image URLs refresh when titles or artwork
change. The build tests the renderer and verifies that every page references
an emitted image.
