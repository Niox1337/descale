<p align="center">
  <img src="assets/banner.png" alt="descale: share Rust builds across git worktrees and AI agents. A single copy-on-write target directory fans out to agent-1, agent-2 and feature-x at +0 GB each." width="100%">
</p>

# descale

**Share Rust build artifacts across git worktrees and AI coding agents. Stop every worktree from recompiling the same dependencies and filling your disk with duplicate `target/` directories.**

descale is a Cargo companion CLI that seeds new worktrees from existing builds with copy-on-write, sweeps stale `target/` data without a full `cargo clean`, explains why Cargo keeps rebuilding, and points out dependency bloat.

[![CI](https://github.com/Niox1337/descale/actions/workflows/ci.yml/badge.svg)](https://github.com/Niox1337/descale/actions/workflows/ci.yml)
![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)
![MSRV 1.85](https://img.shields.io/badge/MSRV-1.85-orange)

> **Status:** early development. `descale report` works. The other subcommands are in the command line interface but still exit with a "not implemented yet" error. See the [roadmap](#roadmap).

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
- CI pipelines that want to catch build directory and dependency regressions.

## Features

### Seed new worktrees from existing builds: `descale worktree seed`

- Copies a finished build directory into a new worktree, so the first build only compiles the workspace's own crates.
- Uses native copy-on-write: `clonefile` on APFS (macOS) and reflinks on btrfs and XFS (Linux). Seeded files take no extra disk space until they change. Other file systems fall back to a plain copy.
- Each worktree keeps its own build directory: no shared lock, no shared `cargo clean` hazard.

### Audit disk usage across worktrees: `descale report`

- Read-only and zero configuration. It finds every worktree of the repository, asks Cargo where each one builds, and inspects all build directories in one pass.
- Leads with one line, for example `38.2 GB in 4 worktrees, 24.1 GB duplicated`.
- Shows the disk usage of each worktree, how much of it is incremental cache, and how much of it is dependency builds that another worktree already holds.
- Ranks the crates whose copies waste the most space.
- Lists build directories whose sources have been deleted, such as the leftovers of a removed worktree that built into an external `target-dir`.
- Understands both the legacy build directory layout (`deps/`, `.fingerprint/`) and the layout of Cargo 1.100 and newer (`build/<package>/<hash>/`), and honors `target-dir`, `build-dir` and the matching environment variables.

```text
378.1 MB in 3 worktrees, 153.0 MB duplicated

Worktrees
  WORKTREE          BRANCH  BUILD DIR  INCREMENTAL  DUPLICATED
  ~/code/descale    main     158.7 MB      32.2 MB     10.3 MB
  ~/code/descale-a  tmp-a    109.7 MB      11.3 MB     66.2 MB
  ~/code/descale-b  tmp-b    109.7 MB      11.3 MB     76.5 MB

Most duplicated dependencies
  CRATE         WORKTREES  DUPLICATED
  clap_builder          3     59.9 MB
  serde_core            3     22.0 MB
  syn                   3     20.5 MB
```

A dependency build counts as duplicated when the same crate, with the same hash and profile, exists in more than one worktree. The largest copy is kept and every other copy counts as duplicated, so the number is what sharing could save at most. Cargo derives the hash of a registry crate from its version, features, profile, compiler and target, not from the worktree path, which is why copies in different worktrees can be recognized. The packages of the workspace itself are left out because Cargo rebuilds them in every worktree.

Known limits of this version:

- Blocks shared through copy-on-write are not detected, so a cloned build directory still counts as duplicated.
- The Cargo workspace must be at the root of the worktree. A worktree without `Cargo.toml` in its root is listed as skipped.
- Path dependencies outside the workspace are counted like registry crates even though Cargo may rebuild them.
- Stale build directories are recognized from the dep-info files next to the final artifacts, and only among the direct siblings of the configured directories. Build directories that hold only intermediate artifacts, for example from a `{workspace-path-hash}` template, are not reported.
- Sizes are allocated bytes in decimal units. Hard linked files are counted once on Unix. On Windows every link counts.

### Clean `target/` without `cargo clean`: `descale cache sweep`

- Removes stale incremental caches, obsolete dependency builds and artifacts left behind by deleted branches and worktrees.
- Keeps warm dependencies in place, so the next build stays fast.
- Works across every worktree of a repository and follows the artifact data Cargo reports instead of guessing from directory names.

### Find out why Cargo keeps rebuilding: `descale cache why`

- Explains why rust-analyzer, `cargo clippy`, `cargo check` and `cargo test` keep invalidating each other's builds.
- Points at the cause: mismatched `RUSTFLAGS`, environment variables, profiles or feature unification sets.

### Dependency hints: `descale deps` and `descale trim`

- **Duplicate versions and bloat attribution.** Detects crates with several versions in `Cargo.lock` (for example `syn`, `hashbrown` or `windows-sys`) and highlights heavy proc-macro or transitive dependencies on the critical compilation path.
- **Minimal feature hints.** Flags features enabled through `default-features` or `full` presets such as `tokio/full` that your code does not appear to use, and suggests a smaller set.
- **Verified auto-fix (`trim --fix`).** Rewrites `Cargo.toml` while preserving comments and formatting, verifies the change with `cargo check` and tests, and rolls back automatically if anything breaks.

### CI guardrails

- Machine-readable JSON output and strict exit codes for every report, so pull requests can catch build directory and dependency regressions.

## Example workflow

```sh
# Create a worktree for a new branch or agent, then seed its build directory
git worktree add ../feature-x
cd ../feature-x
descale worktree seed ../main-repo

# Read-only audit of build directories across all worktrees
descale report

# Clean stale artifacts across worktrees without wiping warm dependencies
descale cache sweep

# Diagnose why rust-analyzer and cargo test keep invalidating each other
descale cache why

# Show duplicate crate versions and heavy dependency subtrees
descale deps

# Preview minimal Cargo feature trims, then apply them with verification
descale trim --dry-run
descale trim --fix
```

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

Give each agent its own worktree and seed its build directory from a worktree that has already been built with `descale worktree seed`. The agent's first build then only compiles the crates of your workspace instead of the whole dependency tree.

### How do I clean `target/` without losing the build cache?

Run `descale cache sweep`. It removes stale incremental data and artifacts of deleted branches and worktrees while keeping the dependency builds your current branches still use.

### Does copy-on-write seeding work on my file system?

Copy-on-write needs APFS (macOS), btrfs or XFS. On other file systems such as ext4 or NTFS, descale falls back to a plain copy, which still saves the compile time but not the disk space.

## Installation

descale is not published to crates.io yet. Build it from source with Rust 1.85 or newer:

```sh
cargo install --git https://github.com/Niox1337/descale
```

## Roadmap

- [x] Command line interface skeleton
- [x] `descale report`: disk usage and duplication across worktrees
- [ ] `descale worktree seed` with copy-on-write on APFS, btrfs and XFS
- [ ] `descale cache sweep` across worktrees
- [ ] `descale cache why`
- [ ] JSON output and CI exit codes
- [ ] `descale deps`
- [ ] `descale trim --dry-run`
- [ ] `descale trim --fix` with verification and rollback

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
