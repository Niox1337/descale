//! Command line interface definition.

use std::fmt;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// Top-level command line arguments.
#[derive(Debug, Parser)]
#[command(name = "descale", version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Audit build directory disk usage and duplication across git worktrees.
    Report,
    /// Show duplicate crate versions and heavy dependency subtrees.
    Deps,
    /// Find Cargo features that are enabled but never used.
    Trim {
        /// Print the proposed Cargo.toml changes without writing them.
        #[arg(long, conflicts_with = "fix")]
        dry_run: bool,
        /// Rewrite Cargo.toml, verify the result and roll back on failure.
        #[arg(long)]
        fix: bool,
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

#[derive(Debug, Subcommand)]
pub enum CacheCommand {
    /// Explain why cargo, clippy and rust-analyzer invalidate each other's builds.
    Why,
    /// Remove stale artifacts while keeping warm dependencies.
    Sweep {
        /// List what would be removed without deleting anything.
        #[arg(long)]
        dry_run: bool,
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
    },
}

/// Formats the command as it would be typed after `descale`.
impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Report => f.write_str("report"),
            Self::Deps => f.write_str("deps"),
            Self::Trim { dry_run, fix } => {
                f.write_str("trim")?;
                if *dry_run {
                    f.write_str(" --dry-run")?;
                }
                if *fix {
                    f.write_str(" --fix")?;
                }
                Ok(())
            }
            Self::Cache { command } => match command {
                CacheCommand::Why => f.write_str("cache why"),
                CacheCommand::Sweep { dry_run } => {
                    f.write_str("cache sweep")?;
                    if *dry_run {
                        f.write_str(" --dry-run")?;
                    }
                    Ok(())
                }
            },
            Self::Worktree { command } => match command {
                WorktreeCommand::Seed { source, dry_run } => {
                    write!(f, "worktree seed {}", source.display())?;
                    if *dry_run {
                        f.write_str(" --dry-run")?;
                    }
                    Ok(())
                }
            },
        }
    }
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
    fn trim_rejects_dry_run_with_fix() {
        let result = Cli::try_parse_from(["descale", "trim", "--dry-run", "--fix"]);
        assert!(result.is_err());
    }

    #[test]
    fn display_round_trips_through_parser() {
        let args = ["descale", "cache", "sweep", "--dry-run"];
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(matches!(
            cli.command,
            Command::Cache {
                command: CacheCommand::Sweep { dry_run: true }
            }
        ));
        assert_eq!(cli.command.to_string(), args[1..].join(" "));
    }
}
