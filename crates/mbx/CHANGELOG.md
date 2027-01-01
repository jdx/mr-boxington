# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [2.7.2](https://github.com/jdx/mr-boxington/compare/v2.7.1...v2.7.2) - 2027-01-01

### Fixed

- *(cache)* keep proc macros' checkout paths out of other checkouts ([#1459](https://github.com/jdx/mr-boxington/pull/1459))
- *(cache)* rebuild when a file behind a DEP_* path changes ([#1450](https://github.com/jdx/mr-boxington/pull/1450))
- *(build-server)* keep other local users out of clients' sources ([#1453](https://github.com/jdx/mr-boxington/pull/1453))
- *(cache)* let accounts in one group share a cache ([#1451](https://github.com/jdx/mr-boxington/pull/1451))

### Other

- *(release)* publish from a fixed branch after one confirmation ([#1463](https://github.com/jdx/mr-boxington/pull/1463))
- *(deps)* update usage to v8 ([#1446](https://github.com/jdx/mr-boxington/pull/1446))

## [2.7.1](https://github.com/jdx/mr-boxington/compare/v2.7.0...v2.7.1) - 2026-12-29

### Fixed

- *(build-server)* build again for systems with an older glibc ([#1444](https://github.com/jdx/mr-boxington/pull/1444))

## [2.7.0](https://github.com/jdx/mr-boxington/compare/v2.6.1...v2.7.0) - 2026-12-29

### Added

- *(cargo)* hand tests and lints to another machine while this one is busy ([#1441](https://github.com/jdx/mr-boxington/pull/1441))
- *(scheduler)* explain memory pressure in long wait warnings ([#1431](https://github.com/jdx/mr-boxington/pull/1431))

### Fixed

- *(cache)* rebuild crates in a new checkout when files their proc macros read differ ([#1443](https://github.com/jdx/mr-boxington/pull/1443))
- *(gc)* evict incremental units from deleted checkouts first under size pressure ([#1436](https://github.com/jdx/mr-boxington/pull/1436))
- *(config)* omit sensitive source lines from global TOML errors ([#1434](https://github.com/jdx/mr-boxington/pull/1434))
- *(cc)* cache OpenH264 compilations with the dynamic lookup flag ([#1433](https://github.com/jdx/mr-boxington/pull/1433))
- *(cache)* keep private build-script output private in the shared copy ([#1422](https://github.com/jdx/mr-boxington/pull/1422))
- *(cache)* recompile C and C++ when a new header shadows one through a symlink or the sysroot ([#1426](https://github.com/jdx/mr-boxington/pull/1426))
- *(doc)* render documentation again after a custom target or sysroot changes ([#1424](https://github.com/jdx/mr-boxington/pull/1424))
- *(build-server)* keep a client's environment off the server's command lines ([#1421](https://github.com/jdx/mr-boxington/pull/1421))
- *(cc)* notice a header added to a directory a Clang configuration file names ([#1423](https://github.com/jdx/mr-boxington/pull/1423))
- *(cache)* rerun build scripts whose generated package files are missing ([#1419](https://github.com/jdx/mr-boxington/pull/1419))
- *(scheduler)* stop small nextest runs from reserving most of the machine's memory ([#1417](https://github.com/jdx/mr-boxington/pull/1417))
- *(cache)* cache a crate that has inline assembly and a field named include ([#1412](https://github.com/jdx/mr-boxington/pull/1412))

### Other

- migrate from eyre to jdx-err ([#1439](https://github.com/jdx/mr-boxington/pull/1439))
- require Rust 1.95 to build from source ([#1418](https://github.com/jdx/mr-boxington/pull/1418))

## [2.6.1](https://github.com/jdx/mr-boxington/compare/v2.6.0...v2.6.1) - 2026-12-27

### Fixed

- *(cache)* restore a crate after moving to a commit that added a source file ([#1408](https://github.com/jdx/mr-boxington/pull/1408))
- *(cc)* keep a.out when a Clang configuration file has linker options ([#1404](https://github.com/jdx/mr-boxington/pull/1404))
- *(cc)* cache compiles when a Clang configuration file has linker options ([#1403](https://github.com/jdx/mr-boxington/pull/1403))
- *(incremental)* rebuild a crate when a file its inline assembly embeds changes ([#1405](https://github.com/jdx/mr-boxington/pull/1405))
- *(cache)* recompile when unrecorded headers, options, or libraries change ([#1399](https://github.com/jdx/mr-boxington/pull/1399))
- *(cache)* keep build scripts from reusing another worktree's file paths ([#1395](https://github.com/jdx/mr-boxington/pull/1395))
- *(cc)* do not reuse a C object after a file its inline assembly embeds changes ([#1397](https://github.com/jdx/mr-boxington/pull/1397))
- *(cache)* rebuild dependents after a package build returns to earlier source ([#1398](https://github.com/jdx/mr-boxington/pull/1398))
- keep remote cache credentials out of output and proxies, and harden file lookups ([#1396](https://github.com/jdx/mr-boxington/pull/1396))
- *(gc)* evict C objects of replaced dependency versions first again ([#1402](https://github.com/jdx/mr-boxington/pull/1402))
- *(incremental)* recompile without state that makes rustc crash ([#1392](https://github.com/jdx/mr-boxington/pull/1392))
- *(cache)* reuse a Linux program's incremental state in another checkout ([#1391](https://github.com/jdx/mr-boxington/pull/1391))
- *(cache)* keep macOS programs incremental when target is managed ([#1390](https://github.com/jdx/mr-boxington/pull/1390))
- *(cli)* keep Windows exit codes above 255 from reading as success ([#1387](https://github.com/jdx/mr-boxington/pull/1387))

## [2.6.0](https://github.com/jdx/mr-boxington/compare/v2.5.1...v2.6.0) - 2026-12-25

### Added

- *(rustc)* cache links that name GCC with `-C linker` ([#1375](https://github.com/jdx/mr-boxington/pull/1375))
- *(incremental)* record why a compilation started without incremental state ([#1368](https://github.com/jdx/mr-boxington/pull/1368))
- *(rustc)* cache builds that pass `-C linker-features=-lld` ([#1371](https://github.com/jdx/mr-boxington/pull/1371))
- *(cache)* cache Linux links that select a linker with -B ([#1369](https://github.com/jdx/mr-boxington/pull/1369))
- *(remote)* read a public S3 cache without AWS credentials ([#1359](https://github.com/jdx/mr-boxington/pull/1359))
- *(incremental)* start a new checkout's first edit from carried state without storing edits ([#1353](https://github.com/jdx/mr-boxington/pull/1353))
- *(incremental)* carry shared state to a checkout at another path ([#1319](https://github.com/jdx/mr-boxington/pull/1319))
- *(scheduler)* measure compiler memory and CPU on Windows ([#1312](https://github.com/jdx/mr-boxington/pull/1312))
- *(scheduler)* pause admissions on low memory on Windows ([#1314](https://github.com/jdx/mr-boxington/pull/1314))

### Fixed

- *(session)* keep other users out of temporary documentation directories ([#1384](https://github.com/jdx/mr-boxington/pull/1384))
- *(cache)* keep restored files inside the output directory ([#1378](https://github.com/jdx/mr-boxington/pull/1378))
- *(cache)* stop directory exports from deleting unrelated folders ([#1381](https://github.com/jdx/mr-boxington/pull/1381))
- *(session)* keep other users out of the session directory ([#1380](https://github.com/jdx/mr-boxington/pull/1380))
- *(remote)* send GITHUB_TOKEN only to ghcr.io ([#1379](https://github.com/jdx/mr-boxington/pull/1379))
- *(cache)* stop restoring native-CPU and SQLx results where they are wrong ([#1370](https://github.com/jdx/mr-boxington/pull/1370))
- *(rustc)* key Linux links by the linker the driver runs ([#1372](https://github.com/jdx/mr-boxington/pull/1372))
- *(incremental)* keep a program's state when its asm! reads no file ([#1360](https://github.com/jdx/mr-boxington/pull/1360))
- *(incremental)* keep a program's state when its build script output changes ([#1352](https://github.com/jdx/mr-boxington/pull/1352))
- *(gc)* stop Windows builds from waiting for the automatic collector ([#1350](https://github.com/jdx/mr-boxington/pull/1350))
- *(cc)* resolve each directory once when preparing the MSVC environment ([#1347](https://github.com/jdx/mr-boxington/pull/1347))
- *(incremental)* keep private state for bypassed crates under eager and shared reuse ([#1346](https://github.com/jdx/mr-boxington/pull/1346))
- *(cli)* say that cargo miri builds are not cached ([#1343](https://github.com/jdx/mr-boxington/pull/1343))
- *(scheduler)* keep build scripts, libraries and failed compiles out of a program's first link ([#1341](https://github.com/jdx/mr-boxington/pull/1341))
- *(scheduler)* stop concurrent first links of a program from exhausting memory ([#1340](https://github.com/jdx/mr-boxington/pull/1340))
- *(incremental)* reuse carried codegen units in a checkout at another path ([#1337](https://github.com/jdx/mr-boxington/pull/1337))
- *(cache)* restore aws-lc-sys paths as the receiving checkout's own on Windows ([#1333](https://github.com/jdx/mr-boxington/pull/1333))
- *(incremental)* reuse carried state in another checkout despite remap flags ([#1331](https://github.com/jdx/mr-boxington/pull/1331))
- *(gc)* recognize deleted checkouts when the cache is on another volume ([#1326](https://github.com/jdx/mr-boxington/pull/1326))
- *(cache)* do not restore crates beside a proc macro they were not built against ([#1329](https://github.com/jdx/mr-boxington/pull/1329))
- *(target)* seed --target build units when Cargo has tagged the triple directory ([#1325](https://github.com/jdx/mr-boxington/pull/1325))
- *(cc)* keep the NDK compiler's own target in armv7 Android builds ([#1328](https://github.com/jdx/mr-boxington/pull/1328))
- *(cli)* let cargo clippy --fix rewrite outputs restored from the cache ([#1315](https://github.com/jdx/mr-boxington/pull/1315))
- *(cache)* rerun build scripts that embed an escaped checkout path in other checkouts ([#1320](https://github.com/jdx/mr-boxington/pull/1320))
- *(rustc)* replace read-only restored outputs when a compilation bypasses the cache ([#1318](https://github.com/jdx/mr-boxington/pull/1318))
- *(explain)* suggest share_workspace_root for C objects tied to the workspace ([#1316](https://github.com/jdx/mr-boxington/pull/1316))
- *(cache)* reuse Windows links across console code pages ([#1313](https://github.com/jdx/mr-boxington/pull/1313))

### Other

- *(cache)* wait for identical workspace compiles in other checkouts ([#1321](https://github.com/jdx/mr-boxington/pull/1321))
- *(rustc)* memoize invocation digests, path aliases, and empty private checks ([#1309](https://github.com/jdx/mr-boxington/pull/1309))
- speed up ledger seeding, CAS verification, and cache restores ([#1308](https://github.com/jdx/mr-boxington/pull/1308))

## [2.5.1](https://github.com/jdx/mr-boxington/compare/v2.5.0...v2.5.1) - 2026-12-21

### Fixed

- *(cli)* stop plain progress lines once cargo test finishes building ([#1296](https://github.com/jdx/mr-boxington/pull/1296))
- *(cc)* skip automatic cl.exe discovery on Windows ARM64 ([#1298](https://github.com/jdx/mr-boxington/pull/1298))

## [2.5.0](https://github.com/jdx/mr-boxington/compare/v2.4.0...v2.5.0) - 2026-12-20

### Added

- *(remote)* support opt-in zstd compression for S3 cache blobs ([#1293](https://github.com/jdx/mr-boxington/pull/1293))
- *(rustc)* support checksum freshness, Linux split DWARF, and primary-only baselines ([#1284](https://github.com/jdx/mr-boxington/pull/1284))
- *(cc)* cache C and C++ builds from a plain Windows shell by finding cl.exe ([#1262](https://github.com/jdx/mr-boxington/pull/1262))
- *(cache-rustc)* cache Windows binaries that embed a build script icon or version resource ([#1259](https://github.com/jdx/mr-boxington/pull/1259))
- *(cc)* map the workspace root for build-script C/C++ under share_workspace_root ([#1261](https://github.com/jdx/mr-boxington/pull/1261))
- *(incremental)* keep state for opt-level 1 compiles on rustc 1.100 ([#1253](https://github.com/jdx/mr-boxington/pull/1253))

### Fixed

- *(cc)* preserve compiler family name in targeted shims for cc-rs fallback detection ([#1290](https://github.com/jdx/mr-boxington/pull/1290))
- *(windows)* fall back to NTFS junction when managed target symlink lacks privilege ([#1295](https://github.com/jdx/mr-boxington/pull/1295))
- *(windows)* unlink read-only outputs without unlocking cache blobs ([#1294](https://github.com/jdx/mr-boxington/pull/1294))
- *(windows)* allow lld-link and rust-lld without Visual Studio ([#1292](https://github.com/jdx/mr-boxington/pull/1292))
- *(cc)* ignore leftover archive temp files and match ZERO_AR_DATE case-insensitively on Windows ([#1289](https://github.com/jdx/mr-boxington/pull/1289))
- *(gc)* keep build-server inputs under a budget and name other accounts' caches on a short disk ([#1272](https://github.com/jdx/mr-boxington/pull/1272))
- *(cc)* keep MSVC build-script archives stable so a second Windows checkout hits ([#1266](https://github.com/jdx/mr-boxington/pull/1266))
- *(cc)* make MSVC objects built by build scripts reproducible across checkouts ([#1260](https://github.com/jdx/mr-boxington/pull/1260))
- *(cache)* share a library across clones when its build script watches git metadata ([#1270](https://github.com/jdx/mr-boxington/pull/1270))

### Other

- speed up local cache loading, native discovery, and startup ([#1288](https://github.com/jdx/mr-boxington/pull/1288))
- remove redundant package.homepage and fix rustdoc warnings ([#1285](https://github.com/jdx/mr-boxington/pull/1285))
- reduce Rust build startup, session, and rustc wrapper overhead ([#1283](https://github.com/jdx/mr-boxington/pull/1283))
- run lint and tests in parallel jobs and shard the slowest tests ([#1249](https://github.com/jdx/mr-boxington/pull/1249))

## [2.4.0](https://github.com/jdx/mr-boxington/compare/v2.3.0...v2.4.0) - 2026-12-19

### Added

- *(build-server)* send dependency compiles before this machine fills up ([#1243](https://github.com/jdx/mr-boxington/pull/1243))
- *(config)* cache inside a project's own rustc-wrapper with wrap_existing_wrapper ([#1241](https://github.com/jdx/mr-boxington/pull/1241))
- *(cache)* cache Windows executables that export symbols with /EXPORT: ([#1240](https://github.com/jdx/mr-boxington/pull/1240))

### Fixed

- *(build-server)* report a missing sandbox ahead of a missing target ([#1244](https://github.com/jdx/mr-boxington/pull/1244))
- *(build-server)* refuse cross-compiles for a target the server lacks ([#1236](https://github.com/jdx/mr-boxington/pull/1236))
- *(shim)* fall back to rustup's Cargo when PATH has none ([#1242](https://github.com/jdx/mr-boxington/pull/1242))
- *(build-server)* offload crates with credential-named Rust modules such as syn ([#1238](https://github.com/jdx/mr-boxington/pull/1238))

## [2.3.0](https://github.com/jdx/mr-boxington/compare/v2.2.0...v2.3.0) - 2026-12-18

### Added

- *(build-server)* compile queued workspace libraries on another machine ([#1205](https://github.com/jdx/mr-boxington/pull/1205))
- *(cache)* store the remote cache in an OCI registry ([#1206](https://github.com/jdx/mr-boxington/pull/1206))

### Fixed

- *(doctor)* warn on Windows that restores copy where cloning fails ([#1231](https://github.com/jdx/mr-boxington/pull/1231))
- *(cache)* treat a harness = false test target as a native link ([#1229](https://github.com/jdx/mr-boxington/pull/1229))
- *(gc)* remove lock files of deleted managed targets ([#1219](https://github.com/jdx/mr-boxington/pull/1219))
- *(gc)* remove lookup records and build receipts of deleted workspaces ([#1218](https://github.com/jdx/mr-boxington/pull/1218))
- *(cache)* cache native links that use rustc's bundled rust-lld on Windows ([#1210](https://github.com/jdx/mr-boxington/pull/1210))
- *(scheduler)* charge compiles for the cores their codegen keeps busy ([#1204](https://github.com/jdx/mr-boxington/pull/1204))
- *(cache)* say when a toolchain change is why nothing was looked up ([#1202](https://github.com/jdx/mr-boxington/pull/1202))
- *(rustdoc)* stop cold mbx doc runs failing on the search index ([#1196](https://github.com/jdx/mr-boxington/pull/1196))
- *(rustdoc)* key documentation only on what rustdoc reads ([#1192](https://github.com/jdx/mr-boxington/pull/1192))
- *(cache)* keep shared S3 blobs from expiring early and miss quietly when one is gone ([#1190](https://github.com/jdx/mr-boxington/pull/1190))
- *(cache)* key build-script environment values by digest ([#1193](https://github.com/jdx/mr-boxington/pull/1193))
- stop restores in one checkout from recompiling another ([#1191](https://github.com/jdx/mr-boxington/pull/1191))

### Other

- stop a build-server note test failing on slow Windows runners ([#1230](https://github.com/jdx/mr-boxington/pull/1230))
- *(rustdoc)* stop mbx doc rebuilding the search index once per crate ([#1199](https://github.com/jdx/mr-boxington/pull/1199))

### Security

- *(cache)* keep unshown environment values out of stored incremental state ([#1197](https://github.com/jdx/mr-boxington/pull/1197))
- *(cache)* keep rustc environment values out of descriptors and dep-info ([#1195](https://github.com/jdx/mr-boxington/pull/1195))

## [2.2.0](https://github.com/jdx/mr-boxington/compare/v2.1.0...v2.2.0) - 2026-12-16

### Added

- *(build-server)* compile queued dependencies on another machine ([#1181](https://github.com/jdx/mr-boxington/pull/1181))
- *(gc)* bring the next sweep forward when the cache grows quickly ([#1183](https://github.com/jdx/mr-boxington/pull/1183))
- *(explain)* explain misses that skipped the lookup, and compare with builds from CI ([#1174](https://github.com/jdx/mr-boxington/pull/1174))

### Fixed

- *(scheduler)* reserve nextest runs for the thread count in nextest.toml ([#1185](https://github.com/jdx/mr-boxington/pull/1185))
- *(remote)* stop asking an s3:// remote that keeps timing out or failing ([#1173](https://github.com/jdx/mr-boxington/pull/1173))
- *(cache)* show reuse of the checkout's own incremental state in the CI summary ([#1175](https://github.com/jdx/mr-boxington/pull/1175))
- *(cc)* stop mbx updates from rebuilding crates that compile C ([#1170](https://github.com/jdx/mr-boxington/pull/1170))

### Other

- *(scheduler)* keep cores busy when several builds queue hundreds of compiles ([#1184](https://github.com/jdx/mr-boxington/pull/1184))
- *(macos)* rewrite debug maps without re-signing the whole program ([#1179](https://github.com/jdx/mr-boxington/pull/1179))
- *(cc)* stop reading every header twice after a cached C compile ([#1176](https://github.com/jdx/mr-boxington/pull/1176))

## [2.1.0](https://github.com/jdx/mr-boxington/compare/v2.0.1...v2.1.0) - 2026-12-14

### Added

- *(incremental)* make the first edit after a local build as fast as later edits ([#1116](https://github.com/jdx/mr-boxington/pull/1116))

### Fixed

- *(settings)* refuse an invalid linker selector instead of writing it ([#1167](https://github.com/jdx/mr-boxington/pull/1167))
- *(cargo)* keep the cache when a cargo run program has its own --config ([#1168](https://github.com/jdx/mr-boxington/pull/1168))
- *(scheduler)* let a pinned build run beside a reservation that fits elsewhere ([#1159](https://github.com/jdx/mr-boxington/pull/1159))
- *(cache)* keep source lines in macOS backtraces for cached links ([#1162](https://github.com/jdx/mr-boxington/pull/1162))
- *(scheduler)* stop warning about compiler queueing shorter than 60 seconds ([#1158](https://github.com/jdx/mr-boxington/pull/1158))
- *(remote)* stop a readable token file being reported unreadable as a build ends ([#1156](https://github.com/jdx/mr-boxington/pull/1156))
- *(cargo)* keep the cache when --config sets a compiler wrapper ([#1163](https://github.com/jdx/mr-boxington/pull/1163))
- *(cache)* let slow blob uploads finish instead of timing out ([#1160](https://github.com/jdx/mr-boxington/pull/1160))
- *(cache)* reuse dependents when a proc macro's bytes differ between builds ([#1157](https://github.com/jdx/mr-boxington/pull/1157))
- *(doctor)* stop warning about missing ar/ranlib on Windows MSVC ([#1155](https://github.com/jdx/mr-boxington/pull/1155))
- *(cc)* reuse C objects that name only registry paths across checkouts ([#1151](https://github.com/jdx/mr-boxington/pull/1151))
- *(gc)* keep a CI job's unexported results when the disk runs low ([#1121](https://github.com/jdx/mr-boxington/pull/1121))
- *(gc)* stop a checkout whose Cargo.lock never opens from blocking collection ([#1130](https://github.com/jdx/mr-boxington/pull/1130))
- *(pretty)* stop blank lines and raw JSON in Windows interactive builds ([#1133](https://github.com/jdx/mr-boxington/pull/1133))
- *(deps)* update rust crates ([#1138](https://github.com/jdx/mr-boxington/pull/1138))
- *(scheduler)* show progress and queue positions during build waits ([#1125](https://github.com/jdx/mr-boxington/pull/1125))
- *(gc)* stop evicting the whole cache on disks smaller than 5 GiB ([#1120](https://github.com/jdx/mr-boxington/pull/1120))
- *(scheduler)* let tests waiting on a lock give back all their cores ([#1113](https://github.com/jdx/mr-boxington/pull/1113))

## [2.0.1](https://github.com/jdx/mr-boxington/compare/v2.0.0...v2.0.1) - 2026-12-06

### Fixed

- *(incremental)* restore shared incremental state under the newest nightly rustc ([#1108](https://github.com/jdx/mr-boxington/pull/1108))
- *(tui)* stop mbx tui rewriting session lock files on Windows ([#1106](https://github.com/jdx/mr-boxington/pull/1106))
- *(cc)* cache C compilations started from a git hook on macOS, where CPATH is set ([#1101](https://github.com/jdx/mr-boxington/pull/1101))
- *(build-script)* run build scripts after rust-cache restores the target directory ([#1099](https://github.com/jdx/mr-boxington/pull/1099))
- *(target)* stop copied build scripts pointing at an mbx binary that is not there ([#1093](https://github.com/jdx/mr-boxington/pull/1093))
- *(rustc)* rebuild crates when the Apple deployment target changes ([#1089](https://github.com/jdx/mr-boxington/pull/1089))

### Other

- *(build-script)* start Windows build scripts through a small launcher ([#1095](https://github.com/jdx/mr-boxington/pull/1095))
- *(windows)* ask the Visual Studio installer for the MSVC tools once per build ([#1102](https://github.com/jdx/mr-boxington/pull/1102))
- *(target)* reuse Cargo's compiler probe answers in a new checkout ([#1100](https://github.com/jdx/mr-boxington/pull/1100))
- *(incremental)* skip packing carried state in CI jobs with a read-only remote ([#1098](https://github.com/jdx/mr-boxington/pull/1098))

## [2.0.0](https://github.com/jdx/mr-boxington/compare/v1.32.0...v2.0.0) - 2026-12-04

### Added

- [**breaking**] make CI builds incremental and clean up target directories automatically ([#1086](https://github.com/jdx/mr-boxington/pull/1086))
- *(targets)* remove build units of replaced dependency versions sooner ([#1079](https://github.com/jdx/mr-boxington/pull/1079))
- *(stats)* split cache hits by local and remote and record compiler CPU time ([#1068](https://github.com/jdx/mr-boxington/pull/1068))
- *(cache)* prefetch only the predictions of the profile being built ([#1062](https://github.com/jdx/mr-boxington/pull/1062))

### Fixed

- *(shim)* stop falling back to ra-jit when blaze is not installed ([#1088](https://github.com/jdx/mr-boxington/pull/1088))
- *(cache)* rerun build scripts whose external link directory is gone ([#1087](https://github.com/jdx/mr-boxington/pull/1087))
- *(cache)* leave CARGO_INCREMENTAL alone when deferring to another RUSTC_WRAPPER ([#1085](https://github.com/jdx/mr-boxington/pull/1085))
- *(cc)* run clang in cl mode through a clang-cl alias of the shim ([#1080](https://github.com/jdx/mr-boxington/pull/1080))
- *(build-script)* rerun commit-embedding scripts when git cannot open the repository ([#1074](https://github.com/jdx/mr-boxington/pull/1074))
- *(build-script)* rerun scripts that embed the commit hash when HEAD changes ([#1071](https://github.com/jdx/mr-boxington/pull/1071))
- *(cache)* restore binaries as writable files instead of read-only links to the cache ([#1070](https://github.com/jdx/mr-boxington/pull/1070))
- *(cache)* stop asking a remote cache that is unreachable ([#1065](https://github.com/jdx/mr-boxington/pull/1065))
- *(build-script)* reuse results that embed only CARGO_HOME in other checkouts ([#1059](https://github.com/jdx/mr-boxington/pull/1059))

### Other

- *(cache)* reuse compilations with native directory aliases ([#1077](https://github.com/jdx/mr-boxington/pull/1077))

## [1.32.0](https://github.com/jdx/mr-boxington/compare/v1.31.0...v1.32.0) - 2026-12-01

### Added

- *(scheduler)* give back test cores a running test is not using ([#1036](https://github.com/jdx/mr-boxington/pull/1036))
- *(target)* remove test binaries a newer build replaced ([#1035](https://github.com/jdx/mr-boxington/pull/1035))

### Fixed

- *(scheduler)* stop pausing compiles for other cgroups' memory-limit stalls ([#1060](https://github.com/jdx/mr-boxington/pull/1060))
- *(remote)* skip uploads and warn when the cache server predates an action schema ([#1050](https://github.com/jdx/mr-boxington/pull/1050))
- *(build-script)* run build scripts after CI restores target/ at another path ([#1046](https://github.com/jdx/mr-boxington/pull/1046))
- *(remote)* report S3 throttling in doctor and honor Retry-After ([#1045](https://github.com/jdx/mr-boxington/pull/1045))
- *(linker)* cache macOS links built against a Nix store SDK ([#1042](https://github.com/jdx/mr-boxington/pull/1042))
- *(incremental)* compile tests and binaries whose link bypasses the cache incrementally ([#1041](https://github.com/jdx/mr-boxington/pull/1041))
- *(scheduler)* stop nextest runs inside mbx reserve from waiting on their own lease ([#1040](https://github.com/jdx/mr-boxington/pull/1040))
- *(cache)* cache Rust builds that use Nix store paths ([#1028](https://github.com/jdx/mr-boxington/pull/1028))
- *(config)* honor XDG_CONFIG_HOME on macOS ([#1027](https://github.com/jdx/mr-boxington/pull/1027))
- *(cli)* stop cargo run passing --message-format to the program ([#1024](https://github.com/jdx/mr-boxington/pull/1024))
- *(linker)* use workspace policy for wasm-pack builds that set CARGO_BUILD_TARGET ([#1022](https://github.com/jdx/mr-boxington/pull/1022))
- *(session)* fall back to FIFO transport when TMPDIR is too long for a socket ([#1023](https://github.com/jdx/mr-boxington/pull/1023))
- *(deps)* update rust crate jiff to v1 ([#1018](https://github.com/jdx/mr-boxington/pull/1018))
- *(scheduler)* size a shared pool from the machine, not each container ([#965](https://github.com/jdx/mr-boxington/pull/965))
- *(cargo)* stop recursive explicit mbx wrappers ([#977](https://github.com/jdx/mr-boxington/pull/977))
- *(gc)* count writes inside a target directory as use, and leave an empty directory when collecting one ([#981](https://github.com/jdx/mr-boxington/pull/981))

## [1.31.0](https://github.com/jdx/mr-boxington/compare/v1.30.0...v1.31.0) - 2026-11-24

### Added

- *(reserve)* tell the reserved command how many cores it holds ([#972](https://github.com/jdx/mr-boxington/pull/972))
- *(remote)* stop uploading once a cache server keeps failing ([#959](https://github.com/jdx/mr-boxington/pull/959))

### Fixed

- *(rustc)* keep OUT_DIR writable for procedural macro retries ([#1002](https://github.com/jdx/mr-boxington/pull/1002))
- *(exec)* cache Rust compiles of a cargo started under mbx exec ([#1006](https://github.com/jdx/mr-boxington/pull/1006))
- *(scheduler)* stop nextest's wait for a permit from counting toward slow-timeout ([#996](https://github.com/jdx/mr-boxington/pull/996))
- *(target)* stop seeding from creating untagged nested target directories ([#995](https://github.com/jdx/mr-boxington/pull/995))
- *(cache)* store cache files in containers that refuse reflinks with EPERM ([#988](https://github.com/jdx/mr-boxington/pull/988))
- *(out-dir)* recover from damaged shared build-script output ([#980](https://github.com/jdx/mr-boxington/pull/980))
- *(gc)* say when a reported collection ran elsewhere, and what its counts mean ([#985](https://github.com/jdx/mr-boxington/pull/985))
- *(scheduler)* stop holding back compilations in containers full of page cache ([#916](https://github.com/jdx/mr-boxington/pull/916))
- *(target)* count the end of a build as its target directory's last use ([#947](https://github.com/jdx/mr-boxington/pull/947))
- *(reserve)* keep the lease until the command exits after ^C or a group signal ([#974](https://github.com/jdx/mr-boxington/pull/974))
- *(rustc)* compile coverage builds in each checkout ([#975](https://github.com/jdx/mr-boxington/pull/975))
- *(test)* keep the build-script redirty test passing on Cargo 1.102 nightly ([#973](https://github.com/jdx/mr-boxington/pull/973))
- *(rustc)* keep mbx incremental off for opt-level 1 builds that run local ThinLTO ([#942](https://github.com/jdx/mr-boxington/pull/942))
- cache the crates mbx fix compiles ([#963](https://github.com/jdx/mr-boxington/pull/963))
- *(incremental)* restore cached content when returning to it after edits ([#956](https://github.com/jdx/mr-boxington/pull/956))
- *(cache)* let the umask decide cache file modes so a group can share one cache ([#952](https://github.com/jdx/mr-boxington/pull/952))
- *(rustc)* restore compilations across profiles that compile identically ([#953](https://github.com/jdx/mr-boxington/pull/953))
- *(rustc)* stop seeding incremental state from other checkouts ([#943](https://github.com/jdx/mr-boxington/pull/943))
- *(cache)* rerun build scripts with missing watched inputs ([#926](https://github.com/jdx/mr-boxington/pull/926))
- *(cc)* share C++ objects across target dirs when duplicated header names are never looked up ([#940](https://github.com/jdx/mr-boxington/pull/940))
- *(cc)* share cache entries across include-directory orderings ([#937](https://github.com/jdx/mr-boxington/pull/937))
- *(doctor)* detect the mise cargo wrapper from project directories ([#934](https://github.com/jdx/mr-boxington/pull/934))
- *(scheduler)* stop cargo llvm-cov from deadlocking on scheduler slots ([#931](https://github.com/jdx/mr-boxington/pull/931))
- *(target)* collect and report managed targets that lost their record ([#929](https://github.com/jdx/mr-boxington/pull/929))
- *(cache)* deduplicate only non-workspace Rust dependencies ([#927](https://github.com/jdx/mr-boxington/pull/927))

### Other

- *(deps)* lock file maintenance ([#1004](https://github.com/jdx/mr-boxington/pull/1004))
- set file times through std instead of deprecated filetime calls ([#1005](https://github.com/jdx/mr-boxington/pull/1005))
- pass Windows clippy on Rust 1.100 in doctor and session ([#982](https://github.com/jdx/mr-boxington/pull/982))

## [1.30.0](https://github.com/jdx/mr-boxington/compare/v1.29.2...v1.30.0) - 2026-11-09

### Added

- record why compilations skip the cache and where incremental state comes from ([#911](https://github.com/jdx/mr-boxington/pull/911))
- *(gc)* make session history retention configurable ([#912](https://github.com/jdx/mr-boxington/pull/912))
- *(shim)* prefer blaze over ra-jit and drop the fallback in 2.0 ([#904](https://github.com/jdx/mr-boxington/pull/904))

### Fixed

- *(pretty)* shrink the progress block so a terminal resize strands fewer rows in scrollback ([#922](https://github.com/jdx/mr-boxington/pull/922))
- *(cargo)* keep cargo run -- -h under mbx ([#918](https://github.com/jdx/mr-boxington/pull/918))
- *(explain)* find builds recorded for checkouts nested inside another project ([#910](https://github.com/jdx/mr-boxington/pull/910))
- *(rustc)* keep edited workspace crates incremental under nightly Cargo's emptied output directories ([#909](https://github.com/jdx/mr-boxington/pull/909))
- *(rustc)* share workspace crate cache entries between terminal and piped builds ([#907](https://github.com/jdx/mr-boxington/pull/907))
- *(cache)* rank store eviction by real use on macOS, Windows and noatime mounts ([#903](https://github.com/jdx/mr-boxington/pull/903))
- *(gc)* keep a target whose programs run between builds ([#905](https://github.com/jdx/mr-boxington/pull/905))

## [1.29.2](https://github.com/jdx/mr-boxington/compare/v1.29.1...v1.29.2) - 2026-11-02

### Fixed

- *(rustc)* print real paths for build script OUT_DIR in compile errors ([#897](https://github.com/jdx/mr-boxington/pull/897))

## [1.29.1](https://github.com/jdx/mr-boxington/compare/v1.29.0...v1.29.1) - 2026-10-31

### Fixed

- *(build-script)* keep non-identifier env vars when launching build scripts ([#888](https://github.com/jdx/mr-boxington/pull/888))
- *(gc)* keep a target a running process uses ([#886](https://github.com/jdx/mr-boxington/pull/886))
- *(cache)* keep Cargo-fresh actions in a grouped export after a workspace-state restore ([#873](https://github.com/jdx/mr-boxington/pull/873))

### Other

- *(storage)* compare statfs f_type without a cast Clippy rejects on musl ([#891](https://github.com/jdx/mr-boxington/pull/891))
- *(scheduler)* keep low-priority fixtures independent of host CPU count ([#890](https://github.com/jdx/mr-boxington/pull/890))

## [1.29.0](https://github.com/jdx/mr-boxington/compare/v1.28.0...v1.29.0) - 2026-10-28

### Added

- *(explain)* name the variables behind recorded C compile bypasses ([#857](https://github.com/jdx/mr-boxington/pull/857))
- *(doctor)* warn when filesystems do not track access times ([#855](https://github.com/jdx/mr-boxington/pull/855))
- *(gc)* remove cached Rust results for a named compiler version ([#845](https://github.com/jdx/mr-boxington/pull/845))

### Fixed

- *(cargo)* pass flags after an external subcommand through untouched ([#868](https://github.com/jdx/mr-boxington/pull/868))
- *(rustc)* prevent broken rlibs from optimized incremental reuse ([#867](https://github.com/jdx/mr-boxington/pull/867))
- *(build-script)* keep each worktree's commit when a build script watches git metadata ([#865](https://github.com/jdx/mr-boxington/pull/865))
- *(session)* keep mbx run builds cached when cargo is an mbx shim ([#863](https://github.com/jdx/mr-boxington/pull/863))
- *(cargo)* say why the cargo metadata probe failed ([#862](https://github.com/jdx/mr-boxington/pull/862))
- *(scheduler)* stop builds queueing behind an in-flight compile they cannot reuse ([#859](https://github.com/jdx/mr-boxington/pull/859))
- *(cache)* stop restored outputs on ZFS from triggering needless Cargo rebuilds ([#861](https://github.com/jdx/mr-boxington/pull/861))
- *(cache-store)* collect task manifests no live checkout claims ([#852](https://github.com/jdx/mr-boxington/pull/852))
- *(cargo)* keep compiler wrappers configured in Cargo config ([#846](https://github.com/jdx/mr-boxington/pull/846))
- *(pretty)* drop the savings-estimate footnote from the build summary ([#849](https://github.com/jdx/mr-boxington/pull/849))
- *(incremental)* keep private state when a source file is deleted ([#847](https://github.com/jdx/mr-boxington/pull/847))
- *(pretty)* show build errors instead of raw JSON on Windows ([#844](https://github.com/jdx/mr-boxington/pull/844))
- *(cache-cargo)* match Config for empty or non-Unicode MBX_CACHE_DIR ([#837](https://github.com/jdx/mr-boxington/pull/837))

### Other

- isolate tests from MBX_LINKER, RUSTC and the host mbx config ([#864](https://github.com/jdx/mr-boxington/pull/864))
- add regression tests for fixed target, GC, cache and scheduler bugs ([#854](https://github.com/jdx/mr-boxington/pull/854))
- stop seven tests from depending on ZFS timestamps and the caller's environment ([#853](https://github.com/jdx/mr-boxington/pull/853))

## [1.28.0](https://github.com/jdx/mr-boxington/compare/v1.27.0...v1.28.0) - 2026-10-26

### Added

- *(shim)* send dev cargo builds through blaze ([#832](https://github.com/jdx/mr-boxington/pull/832))
- *(gc)* collect cached Rust results for unused compiler versions ([#827](https://github.com/jdx/mr-boxington/pull/827))

### Fixed

- *(cache)* stop import, adopt and target-root switches from racing target cleanup ([#811](https://github.com/jdx/mr-boxington/pull/811))
- *(gc)* retry an automatic sweep that a sandbox killed ([#807](https://github.com/jdx/mr-boxington/pull/807))
- *(incremental)* keep private state when a build-script environment value changes ([#830](https://github.com/jdx/mr-boxington/pull/830))
- preserve build state through nested workspace wrappers ([#819](https://github.com/jdx/mr-boxington/pull/819))
- *(cargo)* compile with the inherited Cargo's own rustc when CARGO is set ([#808](https://github.com/jdx/mr-boxington/pull/808))
- *(exec)* remove session directory after Ctrl+C on Windows ([#824](https://github.com/jdx/mr-boxington/pull/824))
- *(rustc)* stop warning about expected probes and cross-checkout differences ([#826](https://github.com/jdx/mr-boxington/pull/826))
- *(cargo)* run registry and Git installs inside mbx sessions ([#804](https://github.com/jdx/mr-boxington/pull/804))
- *(gc)* count files shared between managed target directories once ([#793](https://github.com/jdx/mr-boxington/pull/793))

### Other

- *(cache)* restore build-script OUT_DIRs with batched lookups and parallel copies ([#831](https://github.com/jdx/mr-boxington/pull/831))
- *(gc)* stop deleting a checkout's incremental state from blocking other builds ([#810](https://github.com/jdx/mr-boxington/pull/810))
- *(build)* accept Cargo no longer uplifting the fixture rlib in nightly ([#828](https://github.com/jdx/mr-boxington/pull/828))

## [1.27.0](https://github.com/jdx/mr-boxington/compare/v1.26.0...v1.27.0) - 2026-10-23

### Added

- *(gc)* evict cold incremental sessions from checkouts in use ([#776](https://github.com/jdx/mr-boxington/pull/776))

### Fixed

- *(rustc)* stop superseded object files piling up in target directories on macOS ([#791](https://github.com/jdx/mr-boxington/pull/791))
- *(cache)* stop incremental seeding from breaking the donor checkout's next link ([#789](https://github.com/jdx/mr-boxington/pull/789))
- *(cache)* stop cached build-script output from pointing into another worktree's target ([#790](https://github.com/jdx/mr-boxington/pull/790))
- *(shim)* fail promptly when the selected Cargo re-enters the shim ([#788](https://github.com/jdx/mr-boxington/pull/788))
- *(build-script)* find the preserved build script on Windows ([#787](https://github.com/jdx/mr-boxington/pull/787))
- *(cli)* accept cargo rustc --print through mbx ([#780](https://github.com/jdx/mr-boxington/pull/780))

## [1.26.0](https://github.com/jdx/mr-boxington/compare/v1.25.0...v1.26.0) - 2026-10-20

### Added

- *(gc)* collect learned incremental state per unit and drop the newest-checkout exemption ([#753](https://github.com/jdx/mr-boxington/pull/753))
- *(cache)* seed incremental state across checkouts by default ([#766](https://github.com/jdx/mr-boxington/pull/766))
- *(scheduler)* log admission decisions and cancelled waits ([#760](https://github.com/jdx/mr-boxington/pull/760))
- *(scheduler)* estimate unsampled compile modes from their sibling modes' spread ([#758](https://github.com/jdx/mr-boxington/pull/758))

### Fixed

- *(scheduler)* keep memory charges near recent peaks after cold rebuilds ([#767](https://github.com/jdx/mr-boxington/pull/767))
- *(scheduler)* stop running a compile without a permit when a waiter leaves during a scan ([#764](https://github.com/jdx/mr-boxington/pull/764))
- *(scheduler)* cap a new mode's sibling estimate at one share for light crates ([#761](https://github.com/jdx/mr-boxington/pull/761))

### Other

- *(scheduler)* wait for worker signals instead of short deadlines ([#765](https://github.com/jdx/mr-boxington/pull/765))

## [1.25.0](https://github.com/jdx/mr-boxington/compare/v1.24.1...v1.25.0) - 2026-10-19

### Added

- seed incremental state ([#754](https://github.com/jdx/mr-boxington/pull/754))
- *(scheduler)* estimate memory from a calibrated window of recent peaks ([#755](https://github.com/jdx/mr-boxington/pull/755))
- *(scheduler)* budget CPU and memory separately ([#750](https://github.com/jdx/mr-boxington/pull/750))
- *(scheduler)* let queued builds share capacity they cannot use yet ([#748](https://github.com/jdx/mr-boxington/pull/748))
- *(scheduler)* record build identity and reservations in the observation log ([#749](https://github.com/jdx/mr-boxington/pull/749))
- *(scheduler)* record estimate accuracy and summarize it in mbx stats ([#746](https://github.com/jdx/mr-boxington/pull/746))
- *(scheduler)* estimate compile memory for each build mode ([#742](https://github.com/jdx/mr-boxington/pull/742))
- *(cache)* add remote.trust_writes for CI systems mbx does not detect ([#724](https://github.com/jdx/mr-boxington/pull/724))

### Fixed

- *(scheduler)* cap memory estimates at the previous rule until the spread is calibrated ([#756](https://github.com/jdx/mr-boxington/pull/756))
- *(gc)* cap incremental state at 10% of gc.max_total_size ([#751](https://github.com/jdx/mr-boxington/pull/751))
- *(gc)* prune incremental state after worktree removal ([#752](https://github.com/jdx/mr-boxington/pull/752))
- *(materialize)* stop restored build scripts from rerunning on the next unchanged build ([#745](https://github.com/jdx/mr-boxington/pull/745))
- *(scheduler)* honor an explicit memory budget that fits the local machine ([#741](https://github.com/jdx/mr-boxington/pull/741))
- *(setup)* skip mise's mbx shim when the Windows cargo.exe shim forwards ([#736](https://github.com/jdx/mr-boxington/pull/736))
- *(cc)* identify MSVC from preprocessor macros, not banner text ([#735](https://github.com/jdx/mr-boxington/pull/735))
- *(cli)* let cargo clean -p run when a managed target link dangles ([#732](https://github.com/jdx/mr-boxington/pull/732))
- *(cli)* report build.rustc-wrapper = "mbx" instead of failing with -Zscript ([#727](https://github.com/jdx/mr-boxington/pull/727))
- *(scheduler)* prevent starvation across shared container builds ([#721](https://github.com/jdx/mr-boxington/pull/721))

### Other

- *(setup)* keep the Windows end-to-end tests out of the developer's profile ([#737](https://github.com/jdx/mr-boxington/pull/737))
- fix clippy findings that only appear on Windows ([#733](https://github.com/jdx/mr-boxington/pull/733))
- *(seed)* run the access-time seeding test on Windows volumes that track access times ([#730](https://github.com/jdx/mr-boxington/pull/730))

## [1.24.1](https://github.com/jdx/mr-boxington/compare/v1.24.0...v1.24.1) - 2026-10-15

### Fixed

- *(rustc)* stop warning and leaking blobs when another checkout already published a key ([#719](https://github.com/jdx/mr-boxington/pull/719))
- *(build-script)* remove a collected OUT_DIR tree all or nothing ([#712](https://github.com/jdx/mr-boxington/pull/712))
- *(cli)* answer ConPTY's cursor position request so builds start on Windows ([#709](https://github.com/jdx/mr-boxington/pull/709))
- *(build-script)* reuse of outputs that embed a canonicalized OUT_DIR ([#711](https://github.com/jdx/mr-boxington/pull/711))
- *(cc)* stop the C shim recursing when ccache is on PATH ([#707](https://github.com/jdx/mr-boxington/pull/707))

## [1.24.0](https://github.com/jdx/mr-boxington/compare/v1.23.0...v1.24.0) - 2026-10-13

### Added

- support llvm-ar and llvm-ranlib ([#699](https://github.com/jdx/mr-boxington/pull/699))
- *(scheduler)* schedule each cargo-nextest test in the shared pool ([#684](https://github.com/jdx/mr-boxington/pull/684))

### Fixed

- *(rustc)* build crates whose build script declares OUT_DIR as an input ([#700](https://github.com/jdx/mr-boxington/pull/700))
- *(incremental)* compile staticlib and cdylib workspace libraries incrementally ([#695](https://github.com/jdx/mr-boxington/pull/695))
- *(shims)* share one HOST_CC between a binary and its symlinks ([#693](https://github.com/jdx/mr-boxington/pull/693))
- *(scheduler)* stop reading nextest's -j as a Cargo build-job limit ([#685](https://github.com/jdx/mr-boxington/pull/685))
- *(deps)* update rust crate usage to v7 ([#675](https://github.com/jdx/mr-boxington/pull/675))

## [1.23.0](https://github.com/jdx/mr-boxington/compare/v1.22.0...v1.23.0) - 2026-10-08

### Added

- *(clean)* add --under to clean every workspace below a root ([#668](https://github.com/jdx/mr-boxington/pull/668))
- *(cli)* add mbx edit to open the global configuration ([#665](https://github.com/jdx/mr-boxington/pull/665))
- *(target)* seed check lanes and editor checks from other checkouts ([#644](https://github.com/jdx/mr-boxington/pull/644))

### Fixed

- *(cache)* do not reuse file digests recorded within a timestamp tick ([#674](https://github.com/jdx/mr-boxington/pull/674))
- *(scheduler)* stop a lease-name test from colliding with its own leases ([#672](https://github.com/jdx/mr-boxington/pull/672))
- *(scheduler)* stop a release LTO link from slowing dev links ([#670](https://github.com/jdx/mr-boxington/pull/670))
- *(cache)* invalidate Rust compilations when build-script inputs change ([#667](https://github.com/jdx/mr-boxington/pull/667))
- *(scheduler)* record one core for test suites that finish under a second ([#661](https://github.com/jdx/mr-boxington/pull/661))

## [1.22.0](https://github.com/jdx/mr-boxington/compare/v1.21.1...v1.22.0) - 2026-10-03

### Added

- *(scheduler)* reserve capacity for external commands ([#643](https://github.com/jdx/mr-boxington/pull/643))
- *(explain)* name the setting to change when a miss differs from another checkout ([#639](https://github.com/jdx/mr-boxington/pull/639))

### Fixed

- *(cache)* skip caching build scripts that write into their declared inputs ([#640](https://github.com/jdx/mr-boxington/pull/640))
- *(seed)* leave build-script units unseeded when their output files name the donor checkout ([#641](https://github.com/jdx/mr-boxington/pull/641))
- *(stats)* label copying avoided without calling hard links reflinks ([#638](https://github.com/jdx/mr-boxington/pull/638))
- *(cache)* rerun build scripts that link from outside OUT_DIR ([#635](https://github.com/jdx/mr-boxington/pull/635))
- *(scheduler)* keep memory pressure state separate for each container ([#634](https://github.com/jdx/mr-boxington/pull/634))
- *(cache)* retain restored build scripts in CI exports ([#629](https://github.com/jdx/mr-boxington/pull/629))

### Other

- correct outdated guides and CLI help, and reorganize the docs site ([#637](https://github.com/jdx/mr-boxington/pull/637))
- *(stats)* parallelize target and cache scans in mbx stats ([#631](https://github.com/jdx/mr-boxington/pull/631))

## [1.21.1](https://github.com/jdx/mr-boxington/compare/v1.21.0...v1.21.1) - 2026-10-02

### Fixed

- *(gc)* keep the cache disk above gc.min_free_size during concurrent builds ([#618](https://github.com/jdx/mr-boxington/pull/618))
- *(cache)* cache path dependencies outside the workspace and home directory ([#625](https://github.com/jdx/mr-boxington/pull/625))
- *(gc)* keep a running command's test binaries when pruning unused build units ([#623](https://github.com/jdx/mr-boxington/pull/623))
- *(cli)* say when an external cargo command runs without the cache ([#615](https://github.com/jdx/mr-boxington/pull/615))
- *(cache)* keep private incremental state for crates with uncacheable native search paths ([#617](https://github.com/jdx/mr-boxington/pull/617))
- *(cache)* prevent build hangs across PID namespaces ([#611](https://github.com/jdx/mr-boxington/pull/611))
- *(remote)* block the instance role behind AWS profiles and renew credentials in the background ([#609](https://github.com/jdx/mr-boxington/pull/609))

### Other

- handle setup exit codes flagged by Rust 1.100 ([#626](https://github.com/jdx/mr-boxington/pull/626))

## [1.21.0](https://github.com/jdx/mr-boxington/compare/v1.20.0...v1.21.0) - 2026-09-29

### Added

- *(cache)* run check and clippy beside builds without a separate target ([#603](https://github.com/jdx/mr-boxington/pull/603))
- *(remote)* use the EC2 instance role for s3 remotes without AWS_* credentials ([#602](https://github.com/jdx/mr-boxington/pull/602))

### Fixed

- *(cli)* read an empty rustc-wrapper as no wrapper ([#607](https://github.com/jdx/mr-boxington/pull/607))
- *(cli)* keep the progress block on screen while build output scrolls ([#604](https://github.com/jdx/mr-boxington/pull/604))
- *(mbx)* keep the caller's environment in the pretty display on Windows ([#601](https://github.com/jdx/mr-boxington/pull/601))

### Other

- skip cargo-semver-checks for mbx so library-only changes stay minor ([#605](https://github.com/jdx/mr-boxington/pull/605))

## [1.20.0](https://github.com/jdx/mr-boxington/compare/v1.19.0...v1.20.0) - 2026-09-28

### Added

- *(cache)* share one budget across managed build data ([#594](https://github.com/jdx/mr-boxington/pull/594))
- add opt-in eager incremental reuse for workspace builds ([#587](https://github.com/jdx/mr-boxington/pull/587))
- *(cli)* add `mbx settings` to get, set, and unset config values ([#585](https://github.com/jdx/mr-boxington/pull/585))

### Fixed

- *(cache)* pin linker search directories by absolute path on WSL ([#597](https://github.com/jdx/mr-boxington/pull/597))
- *(cache)* keep managed targets while a wrapped command uses them ([#596](https://github.com/jdx/mr-boxington/pull/596))
- *(cache)* track external native library inputs ([#595](https://github.com/jdx/mr-boxington/pull/595))
- *(cache)* model rustc codegen backend selection ([#592](https://github.com/jdx/mr-boxington/pull/592))
- *(stats)* make cache lookups add up to hits plus misses ([#583](https://github.com/jdx/mr-boxington/pull/583))

## [1.19.0](https://github.com/jdx/mr-boxington/compare/v1.18.0...v1.19.0) - 2026-09-27

### Added

- *(target)* keep chosen checkouts' targets and evict others first ([#575](https://github.com/jdx/mr-boxington/pull/575))
- *(gc)* collect sooner and past budgets when the disk runs low ([#574](https://github.com/jdx/mr-boxington/pull/574))
- *(analyze)* show the critical path of the last build ([#570](https://github.com/jdx/mr-boxington/pull/570))
- *(analyze)* rank a build's uncached compiler time by cause ([#569](https://github.com/jdx/mr-boxington/pull/569))
- *(events)* record the crate and compiler time of bypassed compilations ([#568](https://github.com/jdx/mr-boxington/pull/568))
- *(exec)* cache CMake builds through compiler launchers ([#564](https://github.com/jdx/mr-boxington/pull/564))

### Fixed

- *(setup)* report a Cargo shim whose mbx target was removed as outdated ([#576](https://github.com/jdx/mr-boxington/pull/576))
- *(setup)* explain rust-analyzer's overrideCommand warning ([#573](https://github.com/jdx/mr-boxington/pull/573))
- *(pretty)* hide the mascot after a successful build ([#567](https://github.com/jdx/mr-boxington/pull/567))
- *(rustc)* cache -Zbuild-std standard library units instead of bypassing them ([#566](https://github.com/jdx/mr-boxington/pull/566))
- *(pretty)* move mascot right and clarify its animation ([#561](https://github.com/jdx/mr-boxington/pull/561))
- *(pretty)* recognize colored test results on xterm terminals ([#559](https://github.com/jdx/mr-boxington/pull/559))

### Other

- redesign the Mr Boxington logo and animated build mascot ([#558](https://github.com/jdx/mr-boxington/pull/558))

## [1.18.0](https://github.com/jdx/mr-boxington/compare/v1.17.0...v1.18.0) - 2026-09-25

### Added

- *(target)* start a new checkout's build from another checkout's registry units ([#550](https://github.com/jdx/mr-boxington/pull/550))
- *(gc)* remove unused build units from live managed target directories ([#549](https://github.com/jdx/mr-boxington/pull/549))
- *(target)* adopt an existing target/ on the first build without prompting ([#545](https://github.com/jdx/mr-boxington/pull/545))

### Fixed

- support Cargo 1.100's build layout and the Rust 1.99 toolchain ([#548](https://github.com/jdx/mr-boxington/pull/548))
- *(out-dir)* keep OUT_DIR readers fresh on the build after they compile ([#551](https://github.com/jdx/mr-boxington/pull/551))
- *(progress)* stop printing the mascot in plain build output ([#533](https://github.com/jdx/mr-boxington/pull/533))

## [1.17.0](https://github.com/jdx/mr-boxington/compare/v1.16.0...v1.17.0) - 2026-09-23

### Added

- *(scheduler)* suspend opted-in compilers under memory pressure ([#525](https://github.com/jdx/mr-boxington/pull/525))
- *(scheduler)* supervise compiler trees in delegated linux cgroups ([#523](https://github.com/jdx/mr-boxington/pull/523))
- *(scheduler)* throttle new compilations under memory pressure ([#521](https://github.com/jdx/mr-boxington/pull/521))
- *(scheduler)* sample live memory pressure ([#520](https://github.com/jdx/mr-boxington/pull/520))

### Fixed

- *(cache)* only treat Cargo build scripts as build scripts ([#528](https://github.com/jdx/mr-boxington/pull/528))
- *(cache)* replay build scripts declared with a custom path ([#526](https://github.com/jdx/mr-boxington/pull/526))

### Other

- *(materialize)* stop the contended-lock restore test from failing under parallel tests ([#530](https://github.com/jdx/mr-boxington/pull/530))
- *(build)* find cargo outputs under both build-dir layouts and run them on nightly ([#529](https://github.com/jdx/mr-boxington/pull/529))

## [1.16.0](https://github.com/jdx/mr-boxington/compare/v1.15.0...v1.16.0) - 2026-09-23

### Added

- *(scheduler)* run cargo test binaries under the machine-wide permit pool ([#513](https://github.com/jdx/mr-boxington/pull/513))

### Fixed

- *(cc)* stop other mbx installations sharing a cache from breaking C builds ([#516](https://github.com/jdx/mr-boxington/pull/516))
- *(target)* keep view collection's activity window on one clock ([#512](https://github.com/jdx/mr-boxington/pull/512))
- *(cache)* allow private persistent compiler shim directories ([#501](https://github.com/jdx/mr-boxington/pull/501))
- *(cache)* stop native archive timestamps from missing cached actions ([#506](https://github.com/jdx/mr-boxington/pull/506))
- *(gc)* run automatic cleanup from cargo hardlink installations ([#505](https://github.com/jdx/mr-boxington/pull/505))
- *(cc)* stop two mbx installations from picking each other's compiler shims ([#504](https://github.com/jdx/mr-boxington/pull/504))
- *(cargo)* preserve target directories in nested builds ([#502](https://github.com/jdx/mr-boxington/pull/502))

### Other

- *(cache)* hard link cached outputs where the filesystem cannot clone them ([#511](https://github.com/jdx/mr-boxington/pull/511))

## [1.15.0](https://github.com/jdx/mr-boxington/compare/v1.14.0...v1.15.0) - 2026-09-20

### Added

- *(progress)* show friendlier build times and fewer updates on long builds ([#500](https://github.com/jdx/mr-boxington/pull/500))
- *(target)* adopt existing target directories without deleting outputs ([#499](https://github.com/jdx/mr-boxington/pull/499))
- *(cache)* reuse OUT_DIR compilations across checkouts ([#498](https://github.com/jdx/mr-boxington/pull/498))

### Other

- *(gc)* run the automatic store sweep after the build returns ([#497](https://github.com/jdx/mr-boxington/pull/497))
- *(stats)* make mbx stats about 10x faster on machines with many checkouts ([#495](https://github.com/jdx/mr-boxington/pull/495))

## [1.14.0](https://github.com/jdx/mr-boxington/compare/v1.13.0...v1.14.0) - 2026-09-18

### Added

- *(cache)* cache library compiles that name a native library ([#490](https://github.com/jdx/mr-boxington/pull/490))
- *(rustc)* let Cargo pipeline dependents while mbx finishes a miss ([#492](https://github.com/jdx/mr-boxington/pull/492))

### Other

- *(cache)* take two disk round trips off every cache miss ([#491](https://github.com/jdx/mr-boxington/pull/491))

## [1.13.0](https://github.com/jdx/mr-boxington/compare/v1.12.0...v1.13.0) - 2026-09-17

### Added

- *(cache)* share dependents of a crate keyed to its checkout ([#488](https://github.com/jdx/mr-boxington/pull/488))

### Fixed

- *(pretty)* stop an inline view that cannot start from reporting an error ([#487](https://github.com/jdx/mr-boxington/pull/487))
- *(cargo)* restore outside-project commands with lossless alias resolution ([#484](https://github.com/jdx/mr-boxington/pull/484))
- *(stats)* tell an incremental compilation's lookup apart from its storage ([#482](https://github.com/jdx/mr-boxington/pull/482))
- *(cache)* keep a compilation that reads OUT_DIR keyed to its checkout ([#479](https://github.com/jdx/mr-boxington/pull/479))
- *(setup)* put project-scoped rust-analyzer checks back through mbx ([#477](https://github.com/jdx/mr-boxington/pull/477))
- *(explain)* report a build whose history stopped at the size limit ([#475](https://github.com/jdx/mr-boxington/pull/475))
- *(cc)* stop autotools reading the C shim path as a cross-compile triple ([#476](https://github.com/jdx/mr-boxington/pull/476))
- *(explain)* label key-detail changes separately from input changes ([#474](https://github.com/jdx/mr-boxington/pull/474))
- *(explain)* diagnose cross-checkout misses and name the crate behind them ([#468](https://github.com/jdx/mr-boxington/pull/468))
- *(stats)* count one miss per compilation, not one per action-key probe ([#467](https://github.com/jdx/mr-boxington/pull/467))

### Other

- clarify cache behavior and organize setup guides ([#483](https://github.com/jdx/mr-boxington/pull/483))

## [1.12.0](https://github.com/jdx/mr-boxington/compare/v1.11.1...v1.12.0) - 2026-09-15

### Added

- *(cache)* export and import directory-form cache bundles ([#463](https://github.com/jdx/mr-boxington/pull/463))

### Fixed

- bind compiler input digests to validated file identities ([#433](https://github.com/jdx/mr-boxington/pull/433))

### Other

- *(perf)* make instruction counts informational ([#450](https://github.com/jdx/mr-boxington/pull/450))

## [1.11.1](https://github.com/jdx/mr-boxington/compare/v1.11.0...v1.11.1) - 2026-09-14

### Fixed

- reject NFS-backed build storage ([#428](https://github.com/jdx/mr-boxington/pull/428))
- *(cargo)* preserve build fingerprints across path installs ([#455](https://github.com/jdx/mr-boxington/pull/455))
- *(gc)* bound learned incremental storage ([#447](https://github.com/jdx/mr-boxington/pull/447))

### Other

- isolate integration tests from the host mbx config ([#440](https://github.com/jdx/mr-boxington/pull/440))
- *(deps)* bump the cargo-dependencies group with 7 updates ([#451](https://github.com/jdx/mr-boxington/pull/451))

## [1.11.0](https://github.com/jdx/mr-boxington/compare/v1.10.1...v1.11.0) - 2026-09-11

### Added

- animate Boxington in build output ([#441](https://github.com/jdx/mr-boxington/pull/441))
- *(cli)* add append-only progress for agent builds ([#437](https://github.com/jdx/mr-boxington/pull/437))
- *(cli)* adapt cargo-pretty with live cache statistics ([#435](https://github.com/jdx/mr-boxington/pull/435))
- *(cache)* control storage of path-specific C objects ([#432](https://github.com/jdx/mr-boxington/pull/432))

### Fixed

- end build sessions before launching cargo applications ([#436](https://github.com/jdx/mr-boxington/pull/436))
- *(cache)* recover C predictions after stderr-only conflicts ([#431](https://github.com/jdx/mr-boxington/pull/431))
- *(cache)* cover dependency debug paths in macOS links ([#430](https://github.com/jdx/mr-boxington/pull/430))
- *(cache)* stabilize macOS proc macro install names ([#427](https://github.com/jdx/mr-boxington/pull/427))

## [1.10.1](https://github.com/jdx/mr-boxington/compare/v1.10.0...v1.10.1) - 2026-09-10

### Fixed

- *(cc)* report publication failures and require valid snapshots ([#421](https://github.com/jdx/mr-boxington/pull/421))
- *(verify)* identify divergent compilation outputs ([#420](https://github.com/jdx/mr-boxington/pull/420))
- forward routine shim diagnostics as debug logs ([#417](https://github.com/jdx/mr-boxington/pull/417))

## [1.10.0](https://github.com/jdx/mr-boxington/compare/v1.9.0...v1.10.0) - 2026-09-08

### Added

- add interactive cache removal ([#403](https://github.com/jdx/mr-boxington/pull/403))

### Fixed

- keep rustc shim diagnostics out of Cargo fingerprints ([#405](https://github.com/jdx/mr-boxington/pull/405))
- preserve active Cargo targets and check release warnings ([#399](https://github.com/jdx/mr-boxington/pull/399))

### Other

- adopt native mise Rust integration for setup ([#400](https://github.com/jdx/mr-boxington/pull/400))

## [1.9.0](https://github.com/jdx/mr-boxington/compare/v1.8.3...v1.9.0) - 2026-09-06

### Added

- *(verify)* sample compilation identities deterministically ([#391](https://github.com/jdx/mr-boxington/pull/391))
- *(cc)* cache named preprocessor outputs ([#394](https://github.com/jdx/mr-boxington/pull/394))
- *(report)* record wrapper phases and export Perfetto traces ([#390](https://github.com/jdx/mr-boxington/pull/390))
- *(tui)* add cache insights and lifetime statistics ([#389](https://github.com/jdx/mr-boxington/pull/389))
- *(cli)* publish native completions in packslip ([#381](https://github.com/jdx/mr-boxington/pull/381))
- explain object cache results in CI summaries ([#377](https://github.com/jdx/mr-boxington/pull/377))

### Fixed

- *(gc)* distinguish logical removal from physical reclamation ([#392](https://github.com/jdx/mr-boxington/pull/392))
- *(doctor)* probe reflinks from cache to target filesystems ([#387](https://github.com/jdx/mr-boxington/pull/387))
- *(scheduler)* respect nested cgroup memory limits ([#386](https://github.com/jdx/mr-boxington/pull/386))
- *(cc)* cache gdb and full debug compilations portably ([#384](https://github.com/jdx/mr-boxington/pull/384))
- preserve CMake compiler identity across Cargo transitions ([#380](https://github.com/jdx/mr-boxington/pull/380))
- support multiple Cargo targets in linker selection ([#379](https://github.com/jdx/mr-boxington/pull/379))

### Other

- refresh guides and redesign the documentation site ([#395](https://github.com/jdx/mr-boxington/pull/395))
- *(cache)* compare semantic changes against bare rustc ([#393](https://github.com/jdx/mr-boxington/pull/393))
- generate page-specific social preview images ([#374](https://github.com/jdx/mr-boxington/pull/374))

## [1.8.3](https://github.com/jdx/mr-boxington/compare/v1.8.2...v1.8.3) - 2026-09-05

### Other

- updated the following local packages: mbx-cache-core, mbx-cache-cc, mbx-cache-rustc, mbx-cache-cargo, mbx-cache-store

## [1.8.2](https://github.com/jdx/mr-boxington/compare/v1.8.1...v1.8.2) - 2026-09-05

### Other

- take the bookkeeping out of the hot edit loop ([#362](https://github.com/jdx/mr-boxington/pull/362))

## [1.8.1](https://github.com/jdx/mr-boxington/compare/v1.8.0...v1.8.1) - 2026-09-05

### Fixed

- restore NFS digest reuse without read storms ([#341](https://github.com/jdx/mr-boxington/pull/341))

### Other

- share build-script shim binaries per profile ([#351](https://github.com/jdx/mr-boxington/pull/351))
- prevent unbounded test and job hangs ([#343](https://github.com/jdx/mr-boxington/pull/343))

## [1.8.0](https://github.com/jdx/mr-boxington/compare/v1.7.0...v1.8.0) - 2026-09-04

### Added

- *(cache)* restore Cargo workspace state from exports ([#337](https://github.com/jdx/mr-boxington/pull/337))

### Fixed

- verify NFS compiler inputs by content ([#338](https://github.com/jdx/mr-boxington/pull/338))

## [1.7.0](https://github.com/jdx/mr-boxington/compare/v1.6.0...v1.7.0) - 2026-09-03

### Added

- *(cache)* inherit predictions from earlier lockfiles ([#327](https://github.com/jdx/mr-boxington/pull/327))

### Other

- use blocking Windows agent I/O ([#333](https://github.com/jdx/mr-boxington/pull/333))
- keep hot-edit bookkeeping off the build's critical path ([#331](https://github.com/jdx/mr-boxington/pull/331))
- reuse Windows cache agent connections ([#332](https://github.com/jdx/mr-boxington/pull/332))
- keep the cone above an edited crate incremental ([#326](https://github.com/jdx/mr-boxington/pull/326))
- *(cache)* gate prefetch on matching adapters ([#321](https://github.com/jdx/mr-boxington/pull/321))

## [1.6.0](https://github.com/jdx/mr-boxington/compare/v1.5.0...v1.6.0) - 2026-09-03

### Added

- manage profile-specific linkers ([#319](https://github.com/jdx/mr-boxington/pull/319))

### Fixed

- preserve caching when Unix listeners are blocked ([#317](https://github.com/jdx/mr-boxington/pull/317))
- verify compiler inputs across clock domains ([#318](https://github.com/jdx/mr-boxington/pull/318))

## [1.5.0](https://github.com/jdx/mr-boxington/compare/v1.4.1...v1.5.0) - 2026-09-02

### Added

- *(cc)* cache preprocessed assembly ([#291](https://github.com/jdx/mr-boxington/pull/291))
- *(cc)* write the caller's dependency list instead of bypassing it ([#294](https://github.com/jdx/mr-boxington/pull/294))

### Fixed

- stop cache hits from keeping Cargo targets stale ([#300](https://github.com/jdx/mr-boxington/pull/300))
- scale the stale-manifest note to what was predicted ([#289](https://github.com/jdx/mr-boxington/pull/289))
- *(remote)* bound what a build loses to failed cache reads ([#292](https://github.com/jdx/mr-boxington/pull/292))
- keep learned incremental state for large crates ([#282](https://github.com/jdx/mr-boxington/pull/282))
- *(setup)* preserve native compiler path when disabled ([#281](https://github.com/jdx/mr-boxington/pull/281))

### Other

- carry the file-digest ledger across sessions ([#285](https://github.com/jdx/mr-boxington/pull/285))

## [1.4.1](https://github.com/jdx/mr-boxington/compare/v1.4.0...v1.4.1) - 2026-09-02

### Other

- trim the README and correct link caching claims ([#277](https://github.com/jdx/mr-boxington/pull/277))

## [1.4.0](https://github.com/jdx/mr-boxington/compare/v1.3.2...v1.4.0) - 2026-09-02

### Added

- explain cache misses from session history ([#274](https://github.com/jdx/mr-boxington/pull/274))
- add quiet build summaries ([#264](https://github.com/jdx/mr-boxington/pull/264))
- *(scheduler)* respect build CPU limits ([#267](https://github.com/jdx/mr-boxington/pull/267))

### Fixed

- avoid racing persistent Windows shims ([#276](https://github.com/jdx/mr-boxington/pull/276))
- fix managed target lifecycle edges ([#269](https://github.com/jdx/mr-boxington/pull/269))
- release cache pinned by phantom checkouts ([#270](https://github.com/jdx/mr-boxington/pull/270))
- fix build-script caching and doctor toolchain ([#272](https://github.com/jdx/mr-boxington/pull/272))
- *(setup)* isolate rust-analyzer target directory ([#261](https://github.com/jdx/mr-boxington/pull/261))
- cache clippy workspace compilations ([#273](https://github.com/jdx/mr-boxington/pull/273))
- reuse enclosing sessions for nested cargo ([#265](https://github.com/jdx/mr-boxington/pull/265))
- handle rustc workspace wrappers ([#263](https://github.com/jdx/mr-boxington/pull/263))
- *(cache)* map symlinked Cargo registries ([#259](https://github.com/jdx/mr-boxington/pull/259))

### Other

- preserve Cargo rustc probe cache ([#268](https://github.com/jdx/mr-boxington/pull/268))
- make workspace edit loops incremental ([#271](https://github.com/jdx/mr-boxington/pull/271))

## [1.3.2](https://github.com/jdx/mr-boxington/compare/v1.3.1...v1.3.2) - 2026-09-01

### Fixed

- share predictions across Cargo commands ([#256](https://github.com/jdx/mr-boxington/pull/256))

## [1.3.1](https://github.com/jdx/mr-boxington/compare/v1.3.0...v1.3.1) - 2026-09-01

### Fixed

- avoid reentering mise Cargo wrappers ([#252](https://github.com/jdx/mr-boxington/pull/252))

## [1.3.0](https://github.com/jdx/mr-boxington/compare/v1.2.0...v1.3.0) - 2026-08-31

### Added

- *(setup)* use mise command wrappers ([#249](https://github.com/jdx/mr-boxington/pull/249))

### Other

- cache build scripts with Cargo's default inputs ([#245](https://github.com/jdx/mr-boxington/pull/245))

## [1.2.0](https://github.com/jdx/mr-boxington/compare/v1.1.0...v1.2.0) - 2026-08-31

### Added

- support Mercurial and Sapling checkouts ([#232](https://github.com/jdx/mr-boxington/pull/232))

### Fixed

- *(setup)* prevent Cargo shim recursion after HOME changes ([#234](https://github.com/jdx/mr-boxington/pull/234))
- document Cargo shim activation for agents ([#233](https://github.com/jdx/mr-boxington/pull/233))
- support Delta worktrees ([#231](https://github.com/jdx/mr-boxington/pull/231))

### Other

- bound remote cache prefetch work ([#239](https://github.com/jdx/mr-boxington/pull/239))

## [1.1.0](https://github.com/jdx/mr-boxington/compare/v1.0.1...v1.1.0) - 2026-08-30

### Added

- cache build script execution ([#225](https://github.com/jdx/mr-boxington/pull/225))
- *(cache)* deduplicate in-flight work across runners ([#223](https://github.com/jdx/mr-boxington/pull/223))
- cache Windows links and MSVC compiles ([#224](https://github.com/jdx/mr-boxington/pull/224))
- cache rustdoc actions ([#226](https://github.com/jdx/mr-boxington/pull/226))
- *(cache)* export portable build closures ([#227](https://github.com/jdx/mr-boxington/pull/227))
- *(mbx)* prescribe fixes for cache bypasses ([#222](https://github.com/jdx/mr-boxington/pull/222))

### Fixed

- *(rustc)* compact large action predictions ([#218](https://github.com/jdx/mr-boxington/pull/218))

### Other

- remove pre-v1 format fallbacks ([#219](https://github.com/jdx/mr-boxington/pull/219))
- *(mbx)* split session responsibilities ([#216](https://github.com/jdx/mr-boxington/pull/216))
- share cache path mapping ([#215](https://github.com/jdx/mr-boxington/pull/215))
- *(mbx)* split CLI commands into modules ([#212](https://github.com/jdx/mr-boxington/pull/212))

## [1.0.1](https://github.com/jdx/mr-boxington/compare/v1.0.0...v1.0.1) - 2026-08-29

### Fixed

- support Jujutsu repositories in mbx exec ([#207](https://github.com/jdx/mr-boxington/pull/207))

### Other

- recognize Cargo, sccache, and kache ([#205](https://github.com/jdx/mr-boxington/pull/205))

## [1.0.0](https://github.com/jdx/mr-boxington/compare/v0.7.2...v1.0.0) - 2026-08-29

### Other

- lead the landing page with three feature cards ([#198](https://github.com/jdx/mr-boxington/pull/198))
- cache linked proc macros ([#197](https://github.com/jdx/mr-boxington/pull/197))
- corrections, editorial rebalance, and a CI anchor check ([#195](https://github.com/jdx/mr-boxington/pull/195))
- *(benchmarks)* demonstrate parallel lint scheduling ([#191](https://github.com/jdx/mr-boxington/pull/191))

## [0.7.2](https://github.com/jdx/mr-boxington/compare/v0.7.1...v0.7.2) - 2026-08-29

### Fixed

- allow caching release-marked builds ([#194](https://github.com/jdx/mr-boxington/pull/194))

## [0.7.1](https://github.com/jdx/mr-boxington/compare/v0.7.0...v0.7.1) - 2026-08-29

### Added

- *(release)* add GNU Linux artifacts ([#181](https://github.com/jdx/mr-boxington/pull/181))
- *(rustc)* cache native links by default ([#178](https://github.com/jdx/mr-boxington/pull/178))
- *(rustc)* cache the compilations that never link ([#177](https://github.com/jdx/mr-boxington/pull/177))
- a machine-wide, memory-aware compiler scheduler ([#170](https://github.com/jdx/mr-boxington/pull/170))

### Fixed

- *(cc)* make an object independent of the directory it was built in ([#185](https://github.com/jdx/mr-boxington/pull/185))
- *(cc)* say what diverged, and describe when C objects legitimately do ([#182](https://github.com/jdx/mr-boxington/pull/182))

### Other

- *(scheduler)* drop the release watch, which measured as nothing ([#183](https://github.com/jdx/mr-boxington/pull/183))
- *(scheduler)* weigh an unmeasured link by what this machine's links cost ([#180](https://github.com/jdx/mr-boxington/pull/180))
- share OUT_DIR artifacts across worktrees ([#176](https://github.com/jdx/mr-boxington/pull/176))
- *(scheduler)* retire the link guess, and wake waiters on release ([#174](https://github.com/jdx/mr-boxington/pull/174))
- reduce mbx startup relocations ([#175](https://github.com/jdx/mr-boxington/pull/175))

## [0.7.0](https://github.com/jdx/mr-boxington/compare/v0.6.0...v0.7.0) - 2026-08-29

### Added

- *(cache-rustc)* cache macOS debug links behind an oso_prefix the shim appends ([#166](https://github.com/jdx/mr-boxington/pull/166))
- *(cli)* read the toolchain instead of forwarding it ([#159](https://github.com/jdx/mr-boxington/pull/159))

### Fixed

- *(cache-rustc)* predict a native search directory by name, not by its contents ([#162](https://github.com/jdx/mr-boxington/pull/162))

### Other

- keep outputs that already hold the cached bytes ([#165](https://github.com/jdx/mr-boxington/pull/165))
- [**breaking**] stop rehashing inputs the session already read in full ([#164](https://github.com/jdx/mr-boxington/pull/164))
- *(doctor)* reach the failure line without spawning a process ([#163](https://github.com/jdx/mr-boxington/pull/163))

## [0.6.0](https://github.com/jdx/mr-boxington/compare/v0.5.4...v0.6.0) - 2026-08-28

### Fixed

- *(cc)* [**breaking**] keep shim diagnostics off the intercepted compiler's stderr ([#154](https://github.com/jdx/mr-boxington/pull/154))
- *(mbx)* bump the stats report version for the new field ([#157](https://github.com/jdx/mr-boxington/pull/157))
- *(cache-rustc)* key inert native search directories by path ([#153](https://github.com/jdx/mr-boxington/pull/153))

### Other

- stop rereading cached artifacts on warm hits ([#152](https://github.com/jdx/mr-boxington/pull/152))

## [0.5.4](https://github.com/jdx/mr-boxington/compare/v0.5.3...v0.5.4) - 2026-08-28

### Fixed

- *(cc)* keep compiler shims stable across sessions ([#150](https://github.com/jdx/mr-boxington/pull/150))

### Other

- release ([#149](https://github.com/jdx/mr-boxington/pull/149))

## [0.5.3](https://github.com/jdx/mr-boxington/compare/v0.5.2...v0.5.3) - 2026-08-28

### Added

- *(cc)* cache the C and C++ a cross build compiles ([#143](https://github.com/jdx/mr-boxington/pull/143))
- add Windows ARM64 support ([#147](https://github.com/jdx/mr-boxington/pull/147))

### Fixed

- *(exec)* never let a shim stand in for the compiler it shims ([#144](https://github.com/jdx/mr-boxington/pull/144))

### Other

- hand the shim search a PATH instead of setting one ([#146](https://github.com/jdx/mr-boxington/pull/146))

## [0.5.2](https://github.com/jdx/mr-boxington/compare/v0.5.1...v0.5.2) - 2026-08-27

### Added

- cache standalone C and C++ builds through mbx exec ([#138](https://github.com/jdx/mr-boxington/pull/138))
- cache C and C++ compiles from build scripts ([#132](https://github.com/jdx/mr-boxington/pull/132))
- cache natively linked test binaries ([#129](https://github.com/jdx/mr-boxington/pull/129))
- cache to an S3-compatible object store ([#140](https://github.com/jdx/mr-boxington/pull/140))
- *(cache)* expose shared Cargo cache integration ([#130](https://github.com/jdx/mr-boxington/pull/130))
- batch remote action lookups and blob uploads ([#131](https://github.com/jdx/mr-boxington/pull/131))
- publish remote objects after the build asks for them ([#126](https://github.com/jdx/mr-boxington/pull/126))
- compile churning crates incrementally ([#127](https://github.com/jdx/mr-boxington/pull/127))
- mbx tui, a live view of every build's cache activity ([#128](https://github.com/jdx/mr-boxington/pull/128))

### Fixed

- *(rustc)* restore results into the checkout that asked for them ([#141](https://github.com/jdx/mr-boxington/pull/141))
- symlink the session shim so macOS cannot kill it at exec ([#134](https://github.com/jdx/mr-boxington/pull/134))

### Other

- define download_timeout as a whole-download deadline ([#142](https://github.com/jdx/mr-boxington/pull/142))

## [0.5.1](https://github.com/jdx/mr-boxington/compare/v0.5.0...v0.5.1) - 2026-08-26

### Fixed

- cache libraries with native search paths ([#120](https://github.com/jdx/mr-boxington/pull/120))

## [0.5.0](https://github.com/jdx/mr-boxington/compare/v0.4.0...v0.5.0) - 2026-08-26

### Added

- [**breaking**] open the extensible public types to extension ([#103](https://github.com/jdx/mr-boxington/pull/103))
- count remote cache failures in the summary ([#112](https://github.com/jdx/mr-boxington/pull/112))
- make landing demo interactive and tag output ([#94](https://github.com/jdx/mr-boxington/pull/94))

### Other

- document MBX_LOG and how to report a problem ([#99](https://github.com/jdx/mr-boxington/pull/99))
- simplify the landing page for 1.0 ([#96](https://github.com/jdx/mr-boxington/pull/96))
- let the agent's statistics grow without breaking ([#114](https://github.com/jdx/mr-boxington/pull/114))
- give every published crate its crates.io metadata ([#97](https://github.com/jdx/mr-boxington/pull/97))
- version each crate by what it promises ([#100](https://github.com/jdx/mr-boxington/pull/100))

### Security

- bound remote downloads and protect release assets ([#109](https://github.com/jdx/mr-boxington/pull/109))

## [0.4.0](https://github.com/jdx/mr-boxington/compare/v0.3.0...v0.4.0) - 2026-08-25

### Added

- make mbx build the golden path and hide setup ([#75](https://github.com/jdx/mr-boxington/pull/75))
- explain the cache and its caps on the first build ([#74](https://github.com/jdx/mr-boxington/pull/74))
- report what mbx has saved on this machine ([#73](https://github.com/jdx/mr-boxington/pull/73))
- scale disk budgets to the disk and prune idle targets by default ([#72](https://github.com/jdx/mr-boxington/pull/72))
- add cache inspection commands ([#63](https://github.com/jdx/mr-boxington/pull/63))
- add managed target retention policies ([#62](https://github.com/jdx/mr-boxington/pull/62))
- add JSON inspection output ([#60](https://github.com/jdx/mr-boxington/pull/60))
- add installation doctor ([#57](https://github.com/jdx/mr-boxington/pull/57))
- report compiler time saved and spent ([#59](https://github.com/jdx/mr-boxington/pull/59))
- complete setup lifecycle ([#61](https://github.com/jdx/mr-boxington/pull/61))
- add explicit remote prefetch ([#64](https://github.com/jdx/mr-boxington/pull/64))
- *(config)* add safe workspace policy ([#67](https://github.com/jdx/mr-boxington/pull/67))
- *(protocol)* share remote cache contract ([#68](https://github.com/jdx/mr-boxington/pull/68))
- explain cache bypasses ([#58](https://github.com/jdx/mr-boxington/pull/58))
- cache compiler-linked wasm outputs ([#45](https://github.com/jdx/mr-boxington/pull/45))
- cache plain cargo commands after setup ([#40](https://github.com/jdx/mr-boxington/pull/40))
- add direct cargo wrapper and docs website ([#28](https://github.com/jdx/mr-boxington/pull/28))

### Fixed

- probe reflinks across the span the restore actually copies ([#84](https://github.com/jdx/mr-boxington/pull/84))
- deflake two tests that race the machine ([#82](https://github.com/jdx/mr-boxington/pull/82))
- restore the build after a merge skewed a verify call ([#71](https://github.com/jdx/mr-boxington/pull/71))

### Other

- give every crate one synchronized version ([#86](https://github.com/jdx/mr-boxington/pull/86))
- stop checking the CLI library's public API ([#77](https://github.com/jdx/mr-boxington/pull/77))
- wrap project cargo commands with mbx ([#34](https://github.com/jdx/mr-boxington/pull/34))
- *(deps)* bump the cargo-dependencies group across 1 directory with 2 updates ([#55](https://github.com/jdx/mr-boxington/pull/55))
- add Bats end-to-end harness ([#46](https://github.com/jdx/mr-boxington/pull/46))
- establish compatibility and security policy ([#37](https://github.com/jdx/mr-boxington/pull/37))
- move inline tests into focused modules ([#42](https://github.com/jdx/mr-boxington/pull/42))
- define published Rust API surface ([#41](https://github.com/jdx/mr-boxington/pull/41))
- *(cache)* avoid rereading reflinked outputs ([#44](https://github.com/jdx/mr-boxington/pull/44))
- *(config)* generate settings docs with usage-rs ([#30](https://github.com/jdx/mr-boxington/pull/30))

### Added

- *(cli)* run a Cargo command with actionable cache-bypass diagnostics using `mbx explain`

### Changed

- *(cache)* restore verified outputs with observable copy-on-write materialization

## [0.3.0](https://github.com/jdx/mr-boxington/compare/v0.2.0...v0.3.0) - 2026-08-23

### Added

- *(target)* place target directories so a deleted checkout frees them ([#24](https://github.com/jdx/mr-boxington/pull/24))
- *(store)* collect automatically, and release deleted checkouts first ([#23](https://github.com/jdx/mr-boxington/pull/23))

## [0.2.0](https://github.com/jdx/mr-boxington/compare/v0.1.0...v0.2.0) - 2026-08-22

### Added

- *(session)* share compilations that read OUT_DIR across checkouts ([#21](https://github.com/jdx/mr-boxington/pull/21))
- *(session)* let a build opt into incremental compilation ([#20](https://github.com/jdx/mr-boxington/pull/20))
- *(session)* count the compilations the cache was never asked about ([#18](https://github.com/jdx/mr-boxington/pull/18))

## [0.1.0](https://github.com/jdx/mr-boxington/compare/v0.0.0...v0.1.0) - 2026-08-21

### Added

- *(release)* publish prebuilt binaries on a tag ([#14](https://github.com/jdx/mr-boxington/pull/14))
- *(session)* log why each compilation was not cached ([#11](https://github.com/jdx/mr-boxington/pull/11))
- *(session)* count compilations the cache declined ([#10](https://github.com/jdx/mr-boxington/pull/10))
- *(cli)* add build, gc, and cache commands ([#7](https://github.com/jdx/mr-boxington/pull/7))
- *(session)* add the cache session and rustc shim ([#6](https://github.com/jdx/mr-boxington/pull/6))

### Other

- *(cli)* stop the target-dir probe test reading the ambient environment ([#15](https://github.com/jdx/mr-boxington/pull/15))
- qualify cross-checkout sharing, and test the boundary ([#12](https://github.com/jdx/mr-boxington/pull/12))
- *(session)* stop fsyncing restored outputs ([#9](https://github.com/jdx/mr-boxington/pull/9))
- add workspace scaffolding and CI ([#2](https://github.com/jdx/mr-boxington/pull/2))
