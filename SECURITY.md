# Security policy

Report vulnerabilities through [private vulnerability reporting][report]. Read
[What counts as a vulnerability](#what-counts-as-a-vulnerability) first. If you
run into another bug, including a wrong or outdated build result, report it as an
ordinary [issue][issues]. For setup questions, use
[Discussions](https://github.com/jdx/mr-boxington/discussions).

## Supported versions

Security fixes are made on the latest released version and on the `main`
branch. Please upgrade to the newest release before reporting an issue that may
already have been fixed.

## Report a vulnerability

Please use [GitHub's private vulnerability reporting][report] rather than a
public issue. Send one report per problem, and include:

- the mbx version, which must be the latest release or current `main`, and the
  operating system;
- steps that reproduce the problem, and what happened when you ran them;
- who the attacker is, what access they start with, and what they gain;
- the setup it needs, and why people would really have that setup;
- any relevant cache, remote-server or build-server configuration.

Remove bearer tokens, OIDC credentials, and private source paths from logs and
attachments.

We close reports that come only from reading the source and were not reproduced,
and lists of hardening suggestions. If one item in such a list is a
vulnerability, reproduce it and report it on its own.

We also close reports that name no attacker. Do not send an ordinary bug
privately so that we see it first.

You should receive an acknowledgement within seven days. We will coordinate
validation, remediation, and disclosure with you. Please do not publish the
report before a fix or mitigation is available.

## Severity and advisories

We set the severity, and may change the one in the report. It follows what an
attacker gains in a setup people really use, not the worst case the code allows.
A problem is usually low when it needs an uncommon setup, a mistake by the
victim, or good timing, or when it exposes little.

We publish an advisory when users of a released version need to act on it. We may
fix a problem, and thank you for the report, without publishing one.

[report]: https://github.com/jdx/mr-boxington/security/advisories/new
[issues]: https://github.com/jdx/mr-boxington/issues/new/choose

## Trust model

mbx restores compiler outputs, and some of those outputs are later linked or
executed. Building a project also runs its build scripts and proc macros.

### Trusted

mbx does not defend against these. Each can already run code as you, or supply
code that you run:

- **Your operating-system account**, and anything running as it. The local cache
  is trusted at this level. Do not share a writable local cache between mutually
  untrusted users.
- **Anyone who can write to a cache you read**, including the operator of a
  remote cache. Treat them like someone who can contribute build artifacts.
- **Whoever made a bundle** you load with `mbx cache import`.
- **The project you build**, its dependencies, and configuration you chose to
  trust, such as a mise configuration file.
- **Build servers you configure, and the clients you let use them.** A client
  needs SSH access to the server. The sandbox on a server hides
  its home directories, its own builds and the files of other compilations.
  System directories, including `/etc`, and the Rust toolchain stay readable. It
  does not make it safe to accept clients you do not trust.

### Not trusted

- Other local users who have no write access to your cache, target directory or
  configuration.
- Pull requests from forks, and anyone else who can only read a cache.
- Anyone on the network between mbx and a remote cache.
- A server that receives a credential meant for a different one.

### Restoring cache data

Data from a remote cache or a bundle is checked even though its writers are
trusted: mbx validates content digests, result metadata, and the paths it
restores to. Restoring must not write outside the directories it restores into.
A digest match proves integrity relative to the action record, not that the
writer was trustworthy.

### Running a shared cache

- Grant remote-cache write access only to trusted CI and maintainers. Pull
  requests, merge requests, local shells, and unprotected branches are forced
  read-only by the client, but the server must still enforce authentication and
  authorization. S3 deployments must enforce the same boundary through bucket
  and credential permissions.
- A remote namespace prevents accidental key collisions; it is not an access
  control boundary. Use HTTPS, narrowly scoped credentials, and separate
  server-side authorization where projects have different trust domains.
- `MBX_VERIFY=1` recompiles while consulting the cache and compares results. It
  is useful when qualifying a server or investigating suspected cache
  corruption, but it does not replace access control.

Bearer tokens can be supplied directly or through a token file; OIDC is
recommended for CI where available. Avoid long-lived credentials in pull
request workflows, restrict token-file permissions, and never commit tokens to
the repository.

## What counts as a vulnerability

A vulnerability lets someone who is not trusted above gain access they did not
already have. Examples:

- someone without write access to a cache changes what is stored in it, or
  chooses what a build restores from it;
- another local user reads your private build data or credentials, or changes
  files mbx uses;
- mbx discloses a usable credential, for example in its output or to the wrong
  server;
- restoring cache data writes outside the directories it restores into.

### Ordinary bugs

These are worth fixing, but they are not vulnerabilities. Please report them as
an [issue][issues] when you run into one:

- A wrong or outdated build result that no untrusted person can cause on
  purpose, such as a compiler input missing from the cache key.
- Data loss or a crash with no attacker.

### Out of scope

- Anything that needs the access of someone listed as trusted, except writing
  outside the restored directories.
- Denial of service that requires control of the same local user account.
- Problems that do not reproduce on the latest release or current `main`.
- Hardening suggestions with no demonstrated attack. This includes a value that
  could be a credential, shown only with a made-up one from a test server, when
  no real service is known to put a usable credential there.
