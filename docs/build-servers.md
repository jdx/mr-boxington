# Build servers

A build server is another machine of yours that compiles for this one when
this one is full. It is for a machine that runs many builds at once, such as
several agent sessions or worktrees building at the same time, with a second
machine on the same network that has cores to spare.

A compilation is sent when it would otherwise wait for a
[scheduler](/scheduling) slot here, or when starting it here would leave less
than a quarter of the cores mbx may use here free (a container's own, when it has fewer), and only if the server has a slot
free at that moment. That quarter is kept for the work that always stays here:
links and incremental compilations of your own crates. While a compilation
would leave that quarter free, or nothing else is running here, it stays
here, and a single build does not get faster: Cargo starts no more
compilations than before. What changes is that compilations
queued behind other builds stop waiting, and links and incremental
compilations find room here while dependencies compile on the server.

```toml
# ~/.config/mbx/config.toml on the machine you build on
build_servers = ["buildbox"]
```

Each entry is an SSH destination. Servers are asked in the order listed.

## Setting up a server

The server needs no configuration and runs no daemon. mbx on the building
machine runs `ssh <server> mbx build-server` for each compilation it sends,
over SSH connections it keeps open and shares: up to eight compilations use
one, and it closes ten minutes after its last. mbx opens each connection in
the background, so no compilation waits for a sign-in. Until a connection is
up, compilations run on the building machine as they would without a server.
The server must:

- run Linux on the same CPU architecture as the building machine;
- accept the building machine's SSH key without a prompt
  (`ssh -o BatchMode=yes <server> true` must succeed);
- have the same version of `mbx` on the `PATH` of an SSH command. mbx looks
  in `~/.local/share/mise/shims`, `~/.local/bin` and `~/.cargo/bin` as well;
- have [bubblewrap](https://github.com/containers/bubblewrap) installed
  (`bwrap`), and allow it to create unprivileged user namespaces;
- have the same Rust toolchain installed with rustup: the same release and
  commit, with the `rust-src` component if the building machine's toolchain
  has it, and with each target you cross-compile for added
  (`rustup target add`). The toolchain's name and location on the server do not matter.
  The compiler has to be a toolchain's own `bin/rustc`, as rustup installs
  it: a compiler under another name compiles on the building machine.

The server may run builds of its own. Each compilation it accepts takes a slot
from its own scheduler, exactly like a compilation started there.

## What is sent

Library crates that compile without incremental state: ones Cargo
downloaded, from a registry or a git repository, and the workspace's own
crates. In practice that is a project's dependencies, in every profile, and
its own libraries in a release build with rustc older than 1.100. From
rustc 1.100 on, a local release build also compiles workspace libraries with
private incremental state under
[`learned_incremental`](/configuration#learned-incremental), which keeps them
on the building machine; set `learned_incremental = false`, or
`MBX_LEARNED_INCREMENTAL=0`, to offer them, and turn off
[`eager_incremental`](/configuration#eager-incremental) too if it is on, and
`shared_incremental` if it is set locally, since either keeps them here as
well. A local development build compiles
each workspace crate with private incremental state from the first time
that checkout compiles it, and those compilations stay on the building
machine. CI turns on [`shared_incremental`](/configuration#shared-incremental)
by default, so a CI build keeps a workspace library here while that library
compiles with shared incremental state. Set `shared_incremental = false`, or
`MBX_SHARED_INCREMENTAL=0`, when a CI build should offer those libraries even
then. A library that compiles without that state can still be offered: one
whose incremental state is past its budget, and an optimized release compile
for which mbx does not add incremental state (rustc older than 1.100, or an
explicit `-C lto` other than off, or linker-plugin LTO). Binaries, tests, proc
macros, build scripts and Clippy runs compile on the building machine too.
So does anything compiled for the building machine's own CPU with
`-C target-cpu=native`, which on a server would mean the server's CPU.

A crate also stays on the building machine when anything it depends on,
directly or through another crate, is neither a downloaded crate nor a crate
of this workspace: one replaced with a path outside the workspace by
`[patch]`, for example. The compiler reads the sources of the crates it
depends on, and mbx sends source files only from packages Cargo downloaded,
from the workspace, and from what their build scripts generated. A source
file that is a symbolic link out of those keeps the compilation on the
building machine too. So does a build script that adds a library search
directory of no particular kind (`cargo::rustc-link-search` without
`native=`) holding Rust libraries, since the compiler would read crates
there that mbx knows nothing about.

For a downloaded crate mbx sends that package's sources. For a workspace
crate it sends the workspace, except the target directory: Cargo names that
directory through the checkout, and the artifacts in it are sent at those
paths. Files the compiler never reads are included, because a crate can
`include_str!` a file the plan cannot name in advance. Files whose names
look like credentials are left out, the same way those environment
variables are. Rust source files (`.rs`) are sent whatever their names,
because `token.rs` is a module, not a credential. The exception is `.env` and
`.env.*`, which are never sent, `.env.rs` included. A link is left out too
when the file it leads to has such a name. A crate that reads one of those files is
compiled on the building machine instead. A link whose target cannot be read here is left
unsent as well, and that compilation stays here. In either case it also
sends the metadata of the crates the compilation depends on and their
sources, and the output of its build script.

Files are sent by content, each of them once, and the server keeps them for
fourteen days after their last use in `build-server/inputs` under its cache
directory. The compiler runs in a sandbox that puts those files at the paths
they have on the building machine, so it writes what a local compilation
would have written and the result is cached as usual. It can write only into
the directory its outputs go to; everything else it sees is read-only.

Of the server itself the compiler, and any proc macro it loads, sees the
system directories (`/usr`, `/bin`, `/lib`, `/etc` and the like) and the Rust
toolchain. It does not see the server's home directories, its own builds, or
the files other compilations sent.

Environment variables are sent, except ones that describe the building
machine or its session and ones whose names look like credentials (`TOKEN`,
`SECRET`, `PASSWORD`, `_KEY`, …). A crate that reads one of those at compile
time with `env!` or `option_env!` is compiled on the building machine
instead, before Cargo is told anything about the server's attempt.

## When a server cannot be used

A server can never fail a build. If it is unreachable, has no free slot, lacks
the toolchain, or the compilation fails there for any reason, the compilation
runs on the building machine as if no server were configured. When a
compilation fails on a server, the first error it reported there is kept in
the `server_error` field of `build-server/client/log/compilations.jsonl`
under the cache directory. mbx warns once
when a server cannot be reached or refuses a toolchain, and then leaves it
alone for a while: a minute when unreachable, ten minutes for a toolchain or
target it does not have. A refused target leaves the server's other targets
in use. Finding out that a server is unreachable holds up no
compilation either: the attempt to connect runs in the background and is
given up after five seconds. A server that is connected and silent counts as
unreachable:
it has ten seconds to answer an offer, and after accepting one it may go
thirty seconds without sending anything. A server that is still receiving
files, setting up or compiling says so every few seconds.

A server with too much to do is left alone as well. A compilation is not in
line for a slot on the building machine while it asks a server, so a server
that takes more than three seconds to answer an offer is not asked again for
a minute by any build on that machine. The compilation it accepted still
runs there. mbx says so at most once every ten minutes:

```text
build server buildbox took 4.8 seconds to answer; not asking it for 60 seconds
```

The same holds the other way. A server gives up the slot it holds for a
building machine that sends nothing for a minute before the compiler starts,
or that takes nothing the server sends for a minute at any time. It stops the
compiler if one is running and removes what it had half received. A building machine that is still
listing a compilation's inputs says so every few seconds.

`build-server/client/log/` under the cache directory of the building machine
records what happened: `compilations.jsonl` has one line per compilation a
server accepted, with where the time went or why it ran locally after all,
and `<server>.stderr` has whatever `ssh` printed.

## Limits

- The scheduler must be enabled on the building machine, which it is by
  default.
- Linux servers only. The building machine must also be Linux for now, since
  proc macros a compilation loads must run on the server.
- Cargo older than 1.100 keeps every crate of a build in one directory, where
  mbx cannot tell which of them a compilation depends on. Once that directory
  holds a crate whose sources are neither downloaded nor in the workspace,
  later compilations stay on the building machine. A build into an empty
  target directory still sends its dependencies until that crate is compiled.
- A proc macro that reads an environment variable itself, without telling the
  compiler, is not noticed. If the variable is one that is not sent, the
  macro runs on the server as if it were unset.
