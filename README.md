# descale

Descale your Rust builds. Strip bloated dependencies, prune unused Cargo features and tame `target/` sprawl across worktrees, all from one fast CLI.

> **Status:** early development. The command line interface is in place, but no command is implemented yet. Every subcommand currently exits with a "not implemented yet" error. See the [roadmap](#roadmap).

## Why

Rust gives you great runtime performance and safety, but workspaces collect "scale" over time on two fronts.

1. **Upstream bloat (dependencies and features).** Umbrella features like `tokio = { features = ["full"] }` and unneeded `default-features` quietly pull in dozens of unused crates, multiply duplicate crate versions in `Cargo.lock`, and slow down compile times while growing binary size.
2. **Downstream sprawl (`target/` and cache duplication).** `target/` directories often grow to tens of gigabytes. `cargo check`, `cargo clippy` and rust-analyzer bust each other's build caches, and multi-worktree workflows (parallel branches, AI coding agents) duplicate whole compiled dependency trees on disk.

Today you need several separate tools (`cargo-udeps`, `cargo-machete`, `cargo-sweep`, `cargo-cache`, `cargo-bloat`) to fight two halves of the same problem. descale brings both sides into one safe, opinionated tool that addresses the root cause (leaner dependency graphs) and the build artifacts (smarter `target/` governance).

## Features

### Workspace health audit: `descale report`

- Read-only diagnostics that inspect the dependency graph and local build artifacts in one pass.
- A breakdown of wasted disk space (stale artifacts, duplicated worktree builds) next to dependency bloat (over-provisioned features, duplicate crate versions, heavy transitive subtrees).

### Dependency and feature descaling: `descale deps` and `descale trim`

- **Minimal feature inference.** Finds Cargo features enabled through `default-features` or `full` presets that your code never uses, and recommends the minimal feature set.
- **Duplicate versions and bloat attribution.** Detects crates with several versions in `Cargo.lock` (for example `syn`, `hashbrown` or `windows-sys`) and highlights heavy proc-macro or transitive dependencies on the critical compilation path.
- **Safe, verified auto-fix (`--fix`).** Rewrites `Cargo.toml` while preserving comments and formatting, verifies the change with `cargo check` and tests, and rolls back automatically if anything breaks.
- **CI guardrails.** Machine-readable JSON output and strict exit codes to catch dependency and feature bloat in pull requests.

### `target/` and worktree governance: `descale cache` and `descale worktree`

- **Copy-on-write worktree seeding.** Shares compiled dependency artifacts across git worktrees with native OS copy-on-write, cutting disk usage and cold build times for new worktrees.
- **Cache-busting diagnostics.** Explains why rust-analyzer, clippy and `cargo test` keep triggering full rebuilds by surfacing mismatched `RUSTFLAGS`, environment variables, profiles or feature unification sets.
- **Smart artifact sweeping.** Removes stale incremental caches, obsolete dependency hashes and artifacts from deleted branches or worktrees while keeping warm dependencies, so you no longer need a full `cargo clean`.

## Example workflow

```sh
# Read-only audit of dependency bloat and target/ waste
descale report

# Preview minimal Cargo feature trims across the workspace
descale trim --dry-run

# Apply verified Cargo.toml trims
descale trim --fix

# Seed a fresh git worktree's target/ from an existing worktree via copy-on-write
descale worktree seed ../main-repo

# Diagnose why rust-analyzer and cargo test keep invalidating each other
descale cache why

# Clean stale artifacts without wiping warm dependencies
descale cache sweep
```

## Installation

descale is not published to crates.io yet. Build it from source with Rust 1.85 or newer:

```sh
cargo install --git https://github.com/Niox1337/descale
```

## Roadmap

- [x] Command line interface skeleton
- [ ] `descale report`
- [ ] `descale deps`
- [ ] `descale trim --dry-run`
- [ ] `descale trim --fix` with verification and rollback
- [ ] `descale cache why`
- [ ] `descale cache sweep`
- [ ] `descale worktree seed`
- [ ] JSON output and CI exit codes

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
