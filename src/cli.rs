//! Command line interface definition.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// Top-level command line arguments.
#[derive(Debug, Parser)]
#[command(name = "descale", version, about, long_about = None)]
pub struct Cli {
    /// Print one JSON document instead of text.
    #[arg(long, global = true)]
    pub json: bool,
    /// Exit with status 2 when a command finds something to act on.
    #[arg(long, global = true)]
    pub strict: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Audit build directory disk usage and duplication across git worktrees.
    Report {
        /// Show every worktree instead of the largest ones.
        #[arg(long)]
        all: bool,
        /// Also summarize the dependency bloat of this workspace, which runs `cargo tree`.
        #[arg(long)]
        deps: bool,
        /// With --strict, fail when more than this much is duplicated, for example 500MB (default 100MB).
        #[arg(long, value_name = "SIZE", value_parser = parse_size)]
        max_duplicated: Option<u64>,
        /// With --strict, fail when build directories of missing worktrees take more than this (default 100MB).
        #[arg(long, value_name = "SIZE", value_parser = parse_size)]
        max_stale: Option<u64>,
    },
    /// Show duplicate crate versions and which dependencies weigh the most.
    Deps {
        /// Rows shown in each section.
        #[arg(
            long,
            default_value_t = 10,
            value_name = "N",
            value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..)
        )]
        top: usize,
        /// Count the dependencies of this target triple, or `all` for every platform. Defaults to
        /// the platform Cargo builds for.
        #[arg(long, value_name = "TRIPLE")]
        target: Option<String>,
        /// Only count the builds of this Cargo profile, such as `dev` or `release`.
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
    },
    /// Find Cargo features that are enabled but never used.
    Trim {
        /// Print the proposed Cargo.toml changes without writing them. This is the default.
        #[arg(long, conflicts_with = "fix")]
        dry_run: bool,
        /// Rewrite Cargo.toml, verify the result and roll back on failure.
        #[arg(long)]
        fix: bool,
        /// Edit manifests that have uncommitted changes.
        #[arg(long, requires = "fix")]
        allow_dirty: bool,
        /// Also run the test suites when verifying a change, not only build them.
        #[arg(long, requires = "fix")]
        run_tests: bool,
        /// Also apply proposals of medium confidence, after the same verification. Without it
        /// only high confidence proposals are applied.
        #[arg(long, requires = "fix")]
        apply_medium: bool,
    },
    /// Inspect and clean the target/ directory.
    Cache {
        #[command(subcommand)]
        command: CacheCommand,
    },
    /// Share build artifacts across git worktrees.
    Worktree {
        #[command(subcommand)]
        command: WorktreeCommand,
    },
}

fn parse_size(text: &str) -> Result<u64, String> {
    crate::ui::parse_size(text).ok_or_else(|| format!("`{text}` is not a size, try 500MB or 2GB"))
}

#[derive(Debug, Subcommand)]
pub enum CacheCommand {
    /// Explain why cargo, clippy and rust-analyzer invalidate each other's builds.
    Why {
        /// Only look at this package.
        #[arg(long, short)]
        package: Option<String>,
    },
    /// Remove stale artifacts while keeping warm dependencies.
    Sweep {
        /// List what would be removed without deleting anything.
        #[arg(long)]
        dry_run: bool,
        /// Remove without asking for confirmation.
        #[arg(long, short)]
        yes: bool,
        /// Incremental data and build directories of missing worktrees not touched for this
        /// many days count as stale.
        #[arg(long, default_value_t = 14, value_name = "DAYS")]
        max_age: u64,
        /// Also remove leftover build directories whose sources are gone but that no worktree
        /// of this repository is known to have used.
        #[arg(long)]
        include_unmatched: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum WorktreeCommand {
    /// Clone the compiled dependencies of another worktree into this one with copy-on-write.
    Seed {
        /// Path to the worktree whose build directory is reused.
        source: PathBuf,
        /// Show what would be cloned without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Clone only third party dependencies and leave the packages of the worktree alone,
        /// which keeps the modification times of your source files untouched.
        #[arg(long)]
        no_workspace: bool,
        /// Also reuse the packages of the worktree that keep its path in what was compiled,
        /// for example in build information. Until Cargo rebuilds them they name the source
        /// worktree, and code that opens files through that path reads them there.
        #[arg(long, conflicts_with = "no_workspace")]
        reuse_embedded_paths: bool,
    },
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::{CacheCommand, Cli, Command};

    #[test]
    fn definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn deps_shows_ten_rows_by_default() {
        let cli = Cli::try_parse_from(["descale", "deps"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Deps {
                top: 10,
                target: None,
                profile: None
            }
        ));
        assert!(Cli::try_parse_from(["descale", "deps", "--top", "0"]).is_err());
    }

    #[test]
    fn sweep_accepts_its_options() {
        let cli = Cli::try_parse_from([
            "descale",
            "cache",
            "sweep",
            "--dry-run",
            "--max-age",
            "3",
            "--include-unmatched",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Cache {
                command: CacheCommand::Sweep {
                    dry_run: true,
                    yes: false,
                    max_age: 3,
                    include_unmatched: true
                }
            }
        ));
    }

    #[test]
    fn trim_rejects_dry_run_with_fix() {
        let result = Cli::try_parse_from(["descale", "trim", "--dry-run", "--fix"]);
        assert!(result.is_err());
    }

    #[test]
    fn trim_fix_options_require_fix() {
        assert!(Cli::try_parse_from(["descale", "trim", "--allow-dirty"]).is_err());
        assert!(Cli::try_parse_from(["descale", "trim", "--run-tests"]).is_err());
        assert!(Cli::try_parse_from(["descale", "trim", "--apply-medium"]).is_err());
        let cli = Cli::try_parse_from([
            "descale",
            "trim",
            "--fix",
            "--allow-dirty",
            "--run-tests",
            "--apply-medium",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Trim {
                fix: true,
                allow_dirty: true,
                run_tests: true,
                apply_medium: true,
                ..
            }
        ));
    }

    #[test]
    fn global_flags_apply_to_every_command() {
        let cli = Cli::try_parse_from(["descale", "cache", "sweep", "--json", "--strict"]).unwrap();
        assert!(cli.json && cli.strict);
        assert!(matches!(
            cli.command,
            Command::Cache {
                command: CacheCommand::Sweep {
                    dry_run: false,
                    yes: false,
                    max_age: 14,
                    include_unmatched: false
                }
            }
        ));
    }
}
