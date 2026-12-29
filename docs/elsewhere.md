---
description: Run whole Cargo test, Clippy, and check commands on another machine while this one is busy.
---
# Running commands elsewhere

When many agents or worktrees share one machine, their tests and lints compete
for its cores. mbx can hand whole commands to a second machine while the first
is busy. You keep typing `cargo test`; the output and the exit code come back as
if it had run here.

mbx does not reach the other machine itself. You name a **runner**: a program
that runs the command it is given on another machine, in a copy of the current
checkout. This is off until you configure it in your
[configuration file](/configuration):

```toml
[elsewhere]
command = ["run-on-oak"]            # your runner, and its first arguments
projects = ["github.com/acme/*"]    # whose commands may go
```

From then on, a busy machine says where a command went:

```text
$ cargo test --workspace
mbx[elsewhere]: the load is 41 on 32 CPUs, so `run-on-oak` runs this cargo test (MBX_ELSEWHERE=0 keeps it here)
```

This differs from a [build server](/build-servers), which takes single
compilations of a build that runs here. Tests, links, and Clippy always stay
with that build. Both can be configured at the same time.

## What goes, and when

A command is handed over when all of this is true:

- It is `cargo test`, `cargo nextest run`, `cargo clippy`, or `cargo check`.
  Their result is their output and their exit code. Files that a command writes
  there do not come back, so `build`, `run`, `install`, `doc`, and `bench` stay
  here.
- Nothing about it needs this machine. A command stays here if it has:
  - an option such as `--fix`, `--no-run`, `--message-format`, or
    `--target-dir`, or an absolute path in its arguments;
  - a target directory, a compiler, or a compiler wrapper chosen in the
    environment or in Cargo's configuration;
  - a linker or a test runner chosen in the environment;
  - Cargo configuration outside the checkout, such as `~/.cargo/config.toml`,
    with settings that can change a build or say where dependencies come from.
    The file of a main checkout around this worktree is fine if it says the
    same as the worktree's own;
  - Cargo configuration in the checkout that uses `include`;
  - a file for mbx's own report, such as `MBX_BYPASS_LOG` or `stats_report`;
  - a variable that makes tests update snapshots, such as `INSTA_UPDATE`,
    `UPDATE_EXPECT`, or `TRYBUILD`.
- The project's `origin` remote matches `elsewhere.projects`. The other machine
  runs the project's build scripts and tests, so list only code you trust there.
- The load average of the last minute is at least `elsewhere.min_load` for each
  CPU. The default is 0.5, which is a load of 16 on a machine with 32 CPUs. By
  the time every CPU is busy, the commands that made it so have already started
  here.
- It is not known to be quick. mbx remembers how long each of the four kinds
  last took here in each workspace, and keeps those under
  `elsewhere.min_duration` (20 seconds).
- Fewer than `elsewhere.max_jobs` commands (2) are away already. More of them
  would only wait there.

`MBX_ELSEWHERE=0` keeps one command here. A repository can opt out in its
`.mbx.toml` with `enabled = false` under `[elsewhere]`; it cannot choose the
runner. Commands inside a handed-over command, or inside one that stays here,
are never handed over themselves.

## When it does not work

mbx runs a command here instead only if it certainly never started there. It
says so, and gives the command `elsewhere.local_cpus` CPUs, a quarter of the
machine's by default, since the machine is busy:

```text
mbx[elsewhere]: `run-on-oak` did not start it; running it here on 8 CPUs
```

On Linux the command and everything it starts are held to that many CPUs.
macOS has no such limit, so there mbx only sets the default number of jobs and
test threads. Your own settings and options, such as `CARGO_BUILD_JOBS` or `-j`,
come before those, and a nextest profile with fewer threads keeps them.

If the runner fails later, for example because the connection breaks, the
command may have run already. mbx does not run it a second time. It reports that
there is no result, and ends with the runner's exit code.

## What the other machine needs

- **mbx on the runner's `PATH`,** in a version that has this feature. mbx puts
  the runner in front of [`mbx run-received`](/cli/run-received).
- **The same Rust compiler:** the same version, commit, and host. mbx compares
  them before Cargo starts, and runs the command here if they differ. It
  does the same if the other machine's environment names a compiler, wrapper,
  linker or test runner, or if its own Cargo configuration can change a build.
- **The system libraries and tools that the project needs.** mbx does not
  compare these. If one is missing, the build fails there with its own message.

Common options of Cargo, rustc, and test runners go along: `RUSTFLAGS`,
`CARGO_PROFILE_*`, `CARGO_BUILD_TARGET`, `RUST_TEST_THREADS`, `RUST_BACKTRACE`,
`RUST_LOG`, `CI`, and others like them. Every other variable is left out,
because it may be a credential. Name those that your commands need:

```toml
[elsewhere]
env = ["DATABASE_URL"]
```

Their values are visible in the runner's command line on both machines.

## Writing a runner

mbx starts the runner in the current directory and adds the command to its
arguments. A runner has to:

1. copy the checkout as it is now, uncommitted changes included. A file that
   changed must look newer to Cargo than anything built there before, or the
   check passes without compiling it;
2. run the command in the same directory of that copy, and leave the copy alone
   until the command ends. Two commands from one checkout can be away at the same
   time, so the second one waits or gets another copy;
3. pass on its output and exit code;
4. end with **exit code 75** if the command was not started, and only then. An
   unreachable machine is one reason, and too long a queue can be another;
5. stop the command when it gets `SIGINT`, `SIGTERM`, `SIGHUP`, or `SIGQUIT`,
   also when it gets the signal twice. mbx passes on signals that the runner may
   have received already.

Any other failure of the runner should give 125, as `env` and `docker run` do. A
handed-over command never ends with 75, 125, 126, or 127 itself: mbx reports 101
in those cases, so a failing test cannot be mistaken for a failing runner.

Limits belong in the runner as well. On a machine with systemd, it can start the
command like this:

```sh
systemd-run --user --scope -q -p CPUQuota=1200% -p MemoryMax=40G nice -n 19 "$@"
```

To try a runner, hand over a command whatever the load:

```sh
MBX_ELSEWHERE_MIN_LOAD=0 MBX_ELSEWHERE_MIN_DURATION=0s mbx check
```

`MBX_LOG=debug` says why a command stayed here.

## Limits

- Linux and macOS only. On Windows nothing is handed over.
- A command that would change `Cargo.lock` changes it only in the copy. Use
  `--locked` where that matters.
- Path dependencies outside the checkout are not there, unless the runner copies
  them too.
