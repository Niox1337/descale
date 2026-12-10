mod analysis;
mod cargo_dirs;
mod cli;
mod clone;
mod context;
mod deps;
mod disk;
mod error;
mod layout;
mod neighbours;
mod orphans;
mod render;
mod report;
mod seed;
mod sweep;
mod trim;
mod ui;
mod why;
mod worktree;

use std::env;
use std::process::ExitCode;

use clap::Parser;

use crate::cli::{CacheCommand, Cli, Command, WorktreeCommand};
use crate::context::{Context, Outcome};
use crate::error::Error;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let strict = cli.strict;
    match run(cli) {
        Ok(Outcome::Findings) if strict => ExitCode::from(2),
        Ok(_) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<Outcome, Error> {
    let dir = env::current_dir().map_err(|source| Error::Io {
        context: "failed to read the current directory".to_owned(),
        source,
    })?;
    let ctx = Context {
        dir,
        json: cli.json,
    };
    match cli.command {
        Command::Report {
            all,
            deps,
            max_duplicated,
            max_stale,
        } => report::run(
            &ctx,
            &report::Options {
                all,
                deps,
                max_duplicated: max_duplicated.unwrap_or(report::DEFAULT_LIMIT),
                max_stale: max_stale.unwrap_or(report::DEFAULT_LIMIT),
                strict: cli.strict,
                limit_given: max_duplicated.is_some() || max_stale.is_some(),
            },
        ),
        Command::Deps {
            top,
            target,
            profile,
        } => deps::run(
            &ctx,
            &deps::Options {
                top,
                target,
                profile,
            },
        ),
        Command::Trim {
            dry_run: _,
            fix,
            allow_dirty,
            run_tests,
            apply_medium,
        } => trim::run(
            &ctx,
            &trim::Options {
                fix,
                allow_dirty,
                run_tests,
                apply_medium,
            },
        ),
        Command::Cache { command } => match command {
            CacheCommand::Why { package } => why::run(&ctx, package.as_deref()),
            CacheCommand::Sweep {
                dry_run,
                yes,
                max_age,
                include_unmatched,
            } => sweep::run(
                &ctx,
                &sweep::Options {
                    dry_run,
                    yes,
                    max_age,
                    include_unmatched,
                },
            ),
        },
        Command::Worktree {
            command:
                WorktreeCommand::Seed {
                    source,
                    dry_run,
                    no_workspace,
                    reuse_embedded_paths,
                },
        } => seed::run(
            &ctx,
            &source,
            seed::Options {
                dry_run,
                workspace: !no_workspace,
                reuse_embedded_paths,
            },
        ),
    }
}
