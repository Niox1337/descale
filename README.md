<p align="center">
  <img src="assets/banner.png" alt="descale: share Rust builds across git worktrees and AI agents. A single copy-on-write target directory fans out to agent-1, agent-2 and feature-x at +0 GB each." width="100%">
</p>

# descale

**Share Rust build artifacts across git worktrees and AI coding agents. Stop every worktree from recompiling the same dependencies and filling your disk with duplicate `target/` directories.**

descale is a Cargo companion CLI that seeds new worktrees from existing builds with copy-on-write, sweeps stale `target/` data without a full `cargo clean`, explains why Cargo keeps rebuilding, and points out dependency bloat.

[![CI](https://github.com/Niox1337/descale/actions/workflows/ci.yml/badge.svg)](https://github.com/Niox1337/descale/actions/workflows/ci.yml)
![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)
![MSRV 1.85](https://img.shields.io/badge/MSRV-1.85-orange)

> **Status:** 0.1.0 candidate. `report`, `worktree seed`, `cache sweep`, `cache why` and `deps` are implemented, reviewed on real repositories and covered by tests. `trim` is experimental, see its section. Developed and measured on macOS (APFS) and Linux (XFS, btrfs, ext4). The Windows code compiles but has not been run.

## What it does for you

Debug builds of one extra worktree made from the same commit, measured on an otherwise idle machine (M-series Mac, 10 cores, and an aarch64 Linux VM on the same Mac). Times are for the worktree's first `cargo build`, disk is what the new worktree added.

| Project | Where | Plain `cargo build` | Seeded: seed, then first build | Disk added when seeded |
|---|---|---|---|---|
| [starship](https://github.com/starship/starship), 254 crates | macOS, APFS | 32 to 34 s, 1.96 GB | 0.6 to 1.1 s, then 0.3 s | 12 to 35 MB |
| [nushell](https://github.com/nushell/nushell), 582 crates | macOS, APFS | 73 to 93 s, 6.0 GB | 2.6 to 2.9 s, then 0.6 s | 8 to 84 MB |
| starship, 264 crates | Linux, btrfs (reflinks) | 26 s, 2.2 GB | 0.4 s, then 0.1 s | 2 MB |
| starship, 264 crates | Linux, no reflinks (copy fallback) | 28 s, 2.4 GB | 2.9 to 3.4 s copying 1.95 GB, then 0.2 s | 1.96 to 1.99 GB |

The first build of a seeded worktree compiles nothing as long as its sources equal the source worktree's. Once you edit a file, Cargo rebuilds exactly what depends on it. In the seeded nushell worktree, changing the binary crate rebuilt one crate in 7 s, changing a deep library crate (`nu-path`) rebuilt 26 crates in 30 s, the same as in the source worktree. Without cloning (last row) seeding still saves all compile time but not disk. Numbers depend on your machine and project, `descale report` shows your own.

## The problem: one repository, many `target/` directories

Parallel work on one Rust repository is now normal. You keep git worktrees for several branches, or you run AI coding agents such as Claude Code, Codex or Cursor side by side, each in its own worktree. Every worktree then:

- gets its own `target/` directory,
- compiles the whole dependency tree from scratch on its first build,
- and adds another 10 to 30 GB to your disk.

The common workarounds each break something.

| Workaround | What goes wrong |
|---|---|
| One shared `CARGO_TARGET_DIR` | Cargo locks the build directory, so parallel builds queue behind each other, and binaries from different worktrees overwrite one another. |
| One shared `CARGO_BUILD_BUILD_DIR` | A single `cargo clean` in any worktree wipes the cache for all of them. |
| `cargo clean` in every worktree | The disk is free again, but the next build starts cold. |
| sccache | Helps with compiler output, but each worktree still keeps its own full `target/` and the setup is heavy for a laptop. |

descale takes a different route. Every worktree keeps its own private build directory, but new worktrees start from an existing build through copy-on-write, so the shared parts cost no extra disk and no recompilation.

## Who it is for

- Developers who keep several git worktrees of a Rust project.
- Anyone running multiple AI coding agents in parallel on a Rust codebase.
- Teams whose `target/` directories grow to tens of gigabytes and who are tired of `cargo clean`.
- CI pipelines and agent orchestrators that want to catch build directory and dependency regressions.

## Installation

Build it from source with Rust 1.85 or newer:

```sh
cargo install --git https://github.com/Niox1337/descale
```

## Quick start

```sh
# See where the disk goes across all worktrees of the repository
descale report

# Make a worktree for a new branch or agent and seed it from a built one
git worktree add ../feature-x
cd ../feature-x
descale worktree seed ../main-repo
cargo build            # compiles only this workspace's own crates

# Clean stale artifacts across worktrees without wiping warm dependencies
descale cache sweep --dry-run
descale cache sweep

# Find out why builds are not shared
descale cache why

# Dependency bloat and feature hints
descale deps
descale trim
```

Every command accepts `--json` for one machine readable document on standard output. `--strict` turns findings into exit status 2, see [CI guardrails](#ci-guardrails).

## Commands

### `descale report`

Read only and zero configuration. It finds every worktree of the repository, asks Cargo where each one builds, and measures all build directories in one pass.

- Leads with one line such as `7.7 GB in 5 worktrees, 2.5 GB duplicated (32%)`, then a table with a usage bar per worktree. Seeded worktrees add almost nothing to the duplicated figure, and a repository without duplicates says `nothing duplicated`.
- Shows how much of each build directory is incremental cache and how much is dependency builds that another worktree already holds.
- Ranks the crates whose copies waste the most space.
- Lists build directories whose sources are gone, such as leftovers of a removed worktree that built into an external `target-dir`. `worktree gone` means git still lists the worktree as missing, `sources gone` means the sources were deleted and the directory may belong to another project.
- Ends with next steps that name the command to run, for example `descale cache sweep --dry-run` for the leftovers or `descale worktree seed` for duplicated builds. On a file system that cannot share blocks it says that seeding saves compile time but not disk.
- With `--deps` it adds a one line summary of the dependency bloat of the workspace, which runs `cargo tree`.
- Understands both build directory layouts (`deps/` and `.fingerprint/` before Cargo 1.100, `build/<package>/<hash>/` since) and honors `target-dir`, `build-dir` and their environment variables.

The output fits the terminal. Columns are dropped from the least important one (the bars, then the branch) and long paths are cut in the middle before anything else goes. The table lists the 12 largest worktrees and sums up the rest in one row, worktrees without any build are counted in a line below, and `--all` lists every worktree. Colors follow `NO_COLOR` and are left out when the output is piped, where paths stay whole and the width comes from `COLUMNS` if you set it.

```text
7.7 GB in 5 worktrees, 2.5 GB duplicated (32%)

Worktrees in ~/code/bench
  WORKTREE  BRANCH       BUILD DIR  INCREMENTAL  DUPLICATED
  starship  (detached)      2.0 GB     179.9 MB         0 B  ████████████████████████
  base1     bench-base1     2.0 GB     179.9 MB      1.2 GB  █████████░░░░░░░░░░░░░░░
  base2     bench-base2     2.0 GB     179.9 MB      1.2 GB  █████████░░░░░░░░░░░░░░░
  seed1     bench-seed1   800.8 MB     179.9 MB     10.0 MB  ██████████
  seed2     bench-seed2   792.3 MB     179.9 MB      1.6 MB  ██████████
  █ own data   ░ duplicated in another worktree

Next steps
  - Start new worktrees from a built one instead of compiling them, run
    `descale worktree seed ~/code/bench/starship` inside the new worktree.
  - To reclaim the 1.2 GB that base2 duplicates, run
    `cd ~/code/bench/base2 && cargo clean && descale worktree seed ~/code/bench/starship`.
```

In that listing `base1` and `base2` were built from scratch and `seed1` and `seed2` were seeded. A dependency build counts as duplicated when the same crate with the same hash exists in more than one worktree, and the copy in the earliest listed worktree is the reference. Blocks that clones share are counted once, so seeded worktrees show almost no duplication. The packages of the workspace itself are left out because Cargo rebuilds them in every worktree.

### `descale worktree seed <source>`

Run it inside a new worktree. It clones the compiled crates of the `<source>` worktree into the current one, so the first `cargo build` compiles nothing and later builds only rebuild what you changed.

- macOS uses `clonefile` on APFS, Linux uses reflinks (`FICLONE`) on XFS and btrfs. Any other file system, or a source on another volume, falls back to a plain copy and says so.
- Third party crates are cloned. The crates of the worktree itself are cloned too, and Cargo only trusts them by the modification time of their source files, so seed fixes the times in the new worktree. A source file that is byte for byte identical to the source worktree's gets the source's modification time, and every changed or new file is touched. The same goes for the files that build scripts watch outside of their crate and for the files that symbolic links lead to. Cargo then rebuilds exactly the crates that depend on a changed file. The contents of your files are never modified. `--no-workspace` clones only third party crates and leaves your files alone.
- Cargo records some paths of a crate as absolute paths of the worktree it was built in. A crate that includes a file outside of its own directory or through a symbolic link, embeds `env!("CARGO_MANIFEST_DIR")` in what it compiles for anything but including a file (code that is not compiled into a unit, such as `#[cfg(test)]` code in a library, does not count, except in a package at the root of the worktree), or names the source worktree in its build script output is not cloned, because the new worktree would look at or embed the source's files. Seed lists these crates and Cargo compiles them.
- A worktree that already has builds of its own crates keeps its file times and gets third party crates only.
- Build script output that contains the source path is left out, except generated Rust files, which the compiler reads while compiling.
- Every path is cloned to a temporary name and renamed into place with fingerprints last, so an interrupted run leaves nothing Cargo would trust. Existing units are never overwritten.
- It takes Cargo's own locks, so it refuses while either side is building.
- `--dry-run` shows what would be cloned.

### `descale cache sweep`

Cleans the build directories of all worktrees without a `cargo clean`:

- incremental data that has not been touched for `--max-age` days (default 14), and superseded sessions,
- dependency builds of crate versions that no worktree resolves to anymore,
- build directories whose worktree git lists as missing or whose sources were deleted (the latter only with `--include-unmatched`).

It keeps anything it cannot prove stale. Directories shared with other projects, units of unknown version, directories Cargo is using (checked through its lock files) and recently used leftovers are left alone. The `Cargo.lock` files of nested workspaces inside a worktree and, for a build directory outside the worktrees such as a global `CARGO_TARGET_DIR`, of clones up to two levels beside the worktrees count as in use. A worktree moved with plain `mv` is found through its `.git` file and counts at its new place, run `git worktree repair` to tell git. A worktree that is gone from where git lists it and cannot be found nearby is treated as removed. Without `--yes` it prints the plan and asks, without a terminal it refuses, `--dry-run` only lists. Reported sizes are allocated bytes, and the output says when blocks are shared with files outside the swept directories.

### `descale cache why`

Explains why Cargo builds of the same package are not shared, from what Cargo wrote into the fingerprint files. It names the cause per package and prints one suggestion per cause:

- `RUSTFLAGS` or environment variables that differ, including variables a build script tracks,
- feature sets that differ through feature unification (`-p a` against `--workspace`, dev dependencies),
- different profiles, toolchains or `--target`, and the build-override profile that `cargo check` and `cargo build` use for proc macros and build scripts,
- left over copies from an earlier configuration.

`cargo build`, `check`, `clippy`, `doc` and `test` keep separate builds by design and are shown on their own line instead of as waste. A separate rust-analyzer target directory or a non-host `--target` directory is kept apart the same way.

### `descale deps`

Dependency bloat of the workspace in the current directory, from the resolved graph and from what is on disk:

- crates compiled in several versions, who pulls each version in, how large each is, and whether upgrading, raising a requirement or waiting for a dependency would remove it (checked against the local registry index cache, offline),
- crates compiled several times with different features or for build scripts and for the target,
- the weight of every direct dependency: transitive crates, crates only reachable through it, bytes and proc macros,
- the heaviest proc macros and build scripts.

The numbers follow `cargo tree` (the tool compares them in its tests against it). It never uses the network and never writes `Cargo.lock`.

### `descale trim`

Proposes smaller Cargo feature sets for dependencies that enable an umbrella feature such as `tokio = { features = ["full"] }` or a heavy default. It scans the dependency's own source for what each feature gates, looks for uses in your workspace, and proposes only changes that stop at least one crate from being compiled. A feature whose effect cannot be attributed, that also changes internal code, that switches to other code or that depends on the platform is always kept.

`descale trim` only reports, it never edits anything. `descale trim --fix` edits `Cargo.toml` (comments and formatting are preserved), verifies each change with `cargo check` and a test build of the workspace and of every affected member, bisects when something breaks and restores the original manifest and `Cargo.lock` byte for byte. It applies only proposals of high confidence, which means the compiled crate set is the only thing that changes. `--apply-medium` also applies medium confidence ones, `--run-tests` runs the tests as part of the verification, and `--allow-dirty` permits editing manifests with uncommitted changes. A run that is killed is undone by the next `descale trim`.

Experimental in 0.1.0. Verification catches changes that stop compiling but cannot see changes that compile and behave differently, and a change is not verified on platforms other than yours. Review the diff before you commit it.

## CI guardrails

Every command prints one JSON document with `--json` (`{"command": ..., "schema": 1, ...}`, sizes in bytes, nothing else on standard output). With `--strict` a command that found something exits with status 2, errors exit with 1. `cache sweep` counts only what it would remove, items it keeps on purpose are no finding.

- `report` fails when more than 100 MB is duplicated or when build directories of missing worktrees take more than 100 MB. Change the limits with `--max-duplicated <SIZE>` and `--max-stale <SIZE>`, for example `--max-duplicated 0` to require fully seeded worktrees. Leftovers marked `sources gone` do not count because they may belong to other projects. With `--strict` or a limit on the command line the text ends with a `Limits` section that shows each measurement against its limit and names the flag to raise.
- `report --json` lists, in `schema` 1, `total_bytes`, `duplicated_bytes`, `incremental_bytes` and `stale_bytes` for the whole repository and then `worktrees` (`path`, `branch`, `detached`, `locked`, `prunable`, `build_dir`, `target_dir`, `layouts`, `total_bytes`, `incremental_bytes`, `duplicated_bytes`, `shares_directory_with`), `duplicated_crates` (`name`, `worktrees`, `duplicated_bytes`), `stale_directories` (`path`, `total_bytes`, `built_from`, `state` as `worktree_missing` or `sources_deleted`), `skipped`, `unreadable_entries`, `strict`, `limits` (`max_duplicated_bytes`, `max_stale_bytes`), `findings` (`kind` as `duplicated` or `stale`, `measured_bytes`, `limit_bytes`), `notes` and `dependency_bloat`. The document always holds every row, `--all` only changes the text. Fields are never renamed within a schema version, new ones can appear.
- `deps` fails when a crate is compiled in several versions.
- `cache why` fails when packages are compiled more than once or a build script would rerun in this environment.
- `cache sweep` fails while stale data remains, `trim` fails while it has proposals.

## How descale compares

| Tool | Shares builds across worktrees | Sweeps stale `target/` data | Explains rebuilds | Dependency hints |
|---|---|---|---|---|
| **descale** | Yes, copy-on-write seeding | Yes, across all worktrees | Yes | Yes |
| `cargo clean` | No | Deletes everything | No | No |
| [cargo-sweep](https://github.com/holmgr/cargo-sweep) | No | Yes, per directory | No | No |
| [kondo](https://github.com/tbillington/kondo) | No | Deletes whole build directories | No | No |
| [sccache](https://github.com/mozilla/sccache) | Through a compiler cache | No | No | No |
| [cargo-machete](https://github.com/bnjbvr/cargo-machete), [cargo-shear](https://github.com/Boshen/cargo-shear) | No | No | No | Unused dependencies |
| [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) | No | No | No | Duplicate versions, licenses, advisories |

descale works well next to these tools. Keep cargo-machete or cargo-deny in CI if you already use them.

## Known limits

- The Cargo workspace is looked up below the worktree root of the directory you run in. A worktree without that directory is listed as skipped.
- Seeding only helps when the source and the destination agree on `RUSTFLAGS`, profile and toolchain, otherwise Cargo recompiles what it cannot reuse. Debug information in reused crates names the source worktree's paths.
- Sharing is detected through the first data block of each file of at least 32 KiB, and of every file in units that look cloned. Partially rewritten files and small files outside cloned units count in full. On macOS that costs one open per checked file, so `report` takes seconds on build directories with 100,000 files.
- Blocks shared with files outside the measured directories (backups, snapshots) still count as used.
- `report` applies a `CARGO_TARGET_DIR` of your shell to every worktree and says so.
- Windows: the code compiles, nothing was run there. Hard links count once on Unix only, block sharing is not detected and locks are not held.
- Sizes are allocated bytes in decimal units.

## FAQ

### Why is my Rust `target/` directory so big?

Every profile, every set of features and every toolchain gets its own copy of each compiled crate, and incremental caches keep growing until you delete them. With several git worktrees, each one holds a full copy of all of that. `descale report` shows where the space goes.

### Can multiple git worktrees share one Cargo target directory?

They can, but Cargo locks the directory during a build, so parallel builds in different worktrees wait for each other, and same-named binaries overwrite each other. descale keeps one build directory per worktree and shares the common parts through copy-on-write instead.

### How do I speed up Rust builds for parallel AI coding agents?

Give each agent its own worktree and seed its build directory from a worktree that has already been built with `descale worktree seed`. The agent's first build then only compiles the crates of your workspace instead of the whole dependency tree.

### How do I clean `target/` without losing the build cache?

Run `descale cache sweep`. It removes stale incremental data, dependency builds of versions nobody uses and leftovers of removed worktrees while keeping the builds your current branches still use.

### Does copy-on-write seeding work on my file system?

Copy-on-write needs APFS (macOS), btrfs or XFS with reflinks. On other file systems such as ext4 or NTFS, descale falls back to a plain copy, which still saves the compile time but not the disk space, and it tells you which happened.

## Roadmap

- [x] Command line interface
- [x] `descale report`: disk usage and duplication across worktrees
- [x] `descale worktree seed` with copy-on-write on APFS, btrfs and XFS
- [x] `descale cache sweep` across worktrees
- [x] `descale cache why`
- [x] JSON output and CI exit codes
- [x] `descale deps`
- [x] `descale trim` proposals
- [x] `descale trim --fix` with verification and rollback (experimental)
- [ ] Windows testing, block sharing detection on ReFS
- [ ] A cheaper clone detection on macOS through `getattrlistbulk`

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
