<p align="center">
  <img src="assets/banner.png" alt="descale shares Rust builds across git worktrees and AI agents. A single copy-on-write target directory fans out to agent-1, agent-2 and feature-x at +0 GB each." width="100%">
</p>

# descale, the Rust `target/` directory manager for git worktrees

**Stop every git worktree from recompiling the same Rust dependencies and filling your disk with duplicate `target/` directories.**

descale is a Cargo companion CLI for people who work on one Rust repository in many places at once, with git worktrees or with AI coding agents running side by side. It seeds a new worktree from an existing build with copy-on-write (APFS `clonefile` on macOS, btrfs and XFS reflinks on Linux, plain copy elsewhere), so the first `cargo build` compiles very little and the new worktree needs only a fraction of the disk space.

[![CI](https://github.com/Niox1337/descale/actions/workflows/ci.yml/badge.svg)](https://github.com/Niox1337/descale/actions/workflows/ci.yml)
![License MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)
![MSRV 1.85](https://img.shields.io/badge/MSRV-1.85-orange)

## What you get

- **Much faster first builds.** A new nushell worktree was built in about 20 s with seeding instead of 67 to 74 s, and in under 6 s with `--reuse-embedded-paths`.
- **Much less disk.** The same worktree added about 0.5 GB instead of 6.2 GB.
- **Safe cleanup.** `descale cache sweep` frees stale `target/` data across all worktrees without a full `cargo clean` and without cooling the builds you still use.
- **Answers instead of guesses.** Find out where the space went, why Cargo keeps rebuilding and which dependencies bloat the build.
- **Nothing to configure.** No daemon, no shared directory, no wrapper around Cargo. Every worktree keeps its own private build directory.

## Results

Debug builds of one extra worktree made from the same commit, measured on an otherwise idle machine (M-series Mac with 10 cores). Times are for the worktree's first `cargo build`, disk is what the new worktree added.

| Project | Where | Plain `cargo build` | Seeded, seed then first build | Disk added when seeded |
|---|---|---|---|---|
| [starship](https://github.com/starship/starship), 254 crates | macOS, APFS | 25 to 26 s, 2.1 to 2.2 GB | 0.9 to 1.2 s, then 11 s | 0.80 to 0.87 GB |
| [nushell](https://github.com/nushell/nushell), 582 crates | macOS, APFS | 67 to 74 s, 6.2 GB | 6.5 to 6.7 s, then 10 to 15 s | 0.43 to 0.50 GB |
| starship with `--reuse-embedded-paths` | macOS, APFS | 25 to 26 s, 2.1 to 2.2 GB | 0.7 to 1.0 s, then 0.3 s | 2 MB |
| nushell with `--reuse-embedded-paths` | macOS, APFS | 67 to 74 s, 6.2 GB | 2.5 to 4.9 s, then 0.7 s | 7 MB |

Both projects have a crate that keeps the path of its worktree in what it compiles, so by default it is compiled again. [`--reuse-embedded-paths`](docs/commands.md#descale-worktree-seed-source) reuses it too, and the program names the source worktree until Cargo rebuilds that crate.

## Install

Install it from crates.io with Rust 1.85 or newer.

```sh
cargo install descale
```

Prebuilt binaries are on the [releases page](https://github.com/Niox1337/descale/releases), and `cargo binstall descale` downloads the right one for you.

descale runs on macOS and Linux. Copy-on-write needs APFS, btrfs or XFS with reflinks. Any other file system, such as ext4, falls back to a plain copy that still saves the compile time.

## Quick start

```sh
# See where the disk goes across all worktrees of the repository
descale report

# Create a worktree for a new branch or agent and seed it from a built one
git worktree add ../feature-x
cd ../feature-x
descale worktree seed ../main-repo
cargo build            # compiles only what seed could not reuse

# Free stale build data across worktrees, then check what else is wasteful
descale cache sweep --dry-run
descale cache sweep
descale cache why
descale deps
```

Every command accepts `--json` for one machine readable document on standard output. `--strict` turns findings into exit status 2.

## Commands

| Command | What it does |
|---|---|
| `descale report` | Shows how much disk every worktree's build directory uses, how much of it is duplicated, and which leftovers of removed worktrees can go. Read only, zero configuration. |
| `descale worktree seed <source>` | Clones the compiled crates of a built worktree into the current one with copy-on-write, so its first `cargo build` compiles very little. |
| `descale cache sweep` | Removes stale incremental data, unused dependency versions and leftovers of removed worktrees, and keeps everything it cannot prove stale. |
| `descale cache why` | Explains why Cargo builds of the same package are not shared, such as differing `RUSTFLAGS`, features, profiles or toolchains. |
| `descale deps` | Finds crates compiled in several versions, heavy direct dependencies, proc macros and build scripts, and says how to remove the bloat. |
| `descale trim` | Proposes smaller Cargo feature sets such as replacing `tokio = { features = ["full"] }`, and with `--fix` applies and verifies them. |

See the [command reference](docs/commands.md) for every option and the rules behind each command.

### Example output of `descale report`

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

In this listing `base1` and `base2` were built from scratch and `seed1` and `seed2` were seeded. Blocks that clones share are counted once, so seeded worktrees show almost no duplication.

## Why Rust projects waste so much disk with git worktrees

Every git worktree of a Rust project gets its own `target/` directory. Each one compiles the whole dependency tree from scratch on its first build and adds another 10 to 30 GB to your disk. Running several AI coding agents in parallel makes this worse, because each agent needs its own worktree.

The usual workarounds each break something.

| Workaround | What goes wrong |
|---|---|
| One shared `CARGO_TARGET_DIR` | Cargo locks the build directory, so parallel builds queue behind each other, and binaries from different worktrees overwrite one another. |
| One shared `CARGO_BUILD_BUILD_DIR` | A single `cargo clean` in any worktree wipes the cache for all of them. |
| `cargo clean` in every worktree | The disk is free again, but the next build starts cold. |
| sccache | Helps with compiler output, but each worktree still keeps its own full `target/` and the setup is heavy for a laptop. |

descale takes a different route. Every worktree keeps its own private build directory, and new worktrees start from an existing build through copy-on-write, so the shared parts cost no extra disk and no recompilation.

## Who it is for

- Developers who keep several git worktrees of a Rust project.
- Anyone running multiple AI coding agents in parallel on a Rust codebase.
- Teams whose `target/` directories grow to tens of gigabytes and who are tired of `cargo clean`.
- CI pipelines and agent orchestrators that want to catch build directory and dependency regressions.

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

## FAQ

### Why is my Rust `target/` directory so big?

Every profile, every set of features and every toolchain gets its own copy of each compiled crate, and incremental caches keep growing until you delete them. With several git worktrees, each one holds a full copy of all of that. `descale report` shows where the space goes.

### Can multiple git worktrees share one Cargo target directory?

They can, but Cargo locks the directory during a build, so parallel builds in different worktrees wait for each other, and same-named binaries overwrite each other. descale keeps one build directory per worktree and shares the common parts through copy-on-write instead.

### How do I speed up Rust builds for parallel AI coding agents?

Give each agent its own worktree and seed its build directory from a worktree that has already been built with `descale worktree seed`. The agent's first build then compiles only what could not be reused instead of the whole dependency tree.

### How do I clean `target/` without losing the build cache?

Run `descale cache sweep`. It removes stale incremental data, dependency builds of versions nobody uses and leftovers of removed worktrees while keeping the builds your current branches still use.

### Does copy-on-write seeding work on my file system?

Copy-on-write needs APFS (macOS), btrfs or XFS with reflinks. On other file systems such as ext4 or NTFS, descale falls back to a plain copy, which still saves the compile time but not the disk space, and it tells you which happened.

## Contributing

Bug reports, ideas and pull requests are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) to get started and [SECURITY.md](SECURITY.md) before reporting a vulnerability.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
