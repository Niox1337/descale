mod analysis;
mod cargo_dirs;
mod cli;
mod clone;
mod disk;
mod error;
mod layout;
mod orphans;
mod render;
mod report;
mod seed;
mod ui;
mod worktree;

use std::env;
use std::process::ExitCode;

use clap::Parser;

use crate::cli::{Cli, Command, WorktreeCommand};
use crate::error::Error;

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<(), Error> {
    match command {
        Command::Report => {
            let dir = env::current_dir().map_err(|source| Error::Io {
                context: "failed to read the current directory".to_owned(),
                source,
            })?;
            report::run(&dir)
        }
        Command::Worktree {
            command: WorktreeCommand::Seed { source, dry_run },
        } => {
            let dir = env::current_dir().map_err(|source| Error::Io {
                context: "failed to read the current directory".to_owned(),
                source,
            })?;
            seed::run(&dir, &source, dry_run)
        }
        other => Err(Error::NotImplemented(other.to_string())),
    }
}
