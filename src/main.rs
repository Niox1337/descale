mod analysis;
mod cargo_dirs;
mod cli;
mod disk;
mod error;
mod layout;
mod orphans;
mod render;
mod worktree;

use std::process::ExitCode;

use clap::Parser;

use crate::cli::{Cli, Command};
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
    Err(Error::NotImplemented(command.to_string()))
}
