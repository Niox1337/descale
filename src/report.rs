//! The `descale report` command.

use std::env;
use std::path::{Path, PathBuf};
use std::thread;

use crate::analysis::{self, Measured};
use crate::cargo_dirs::{self, BuildDirs};
use crate::disk::Walker;
use crate::context::{Context, Outcome};
use crate::error::Error;
use crate::layout::{self, DirUsage};
use crate::orphans;
use crate::render::{self, Report, Skipped};
use crate::worktree::{self, Worktree};

/// Number of `cargo metadata` processes that run at the same time.
const METADATA_PARALLELISM: usize = 8;

/// Audits the build directories of every worktree of the repository containing `dir` and prints the result.
pub fn run(ctx: &Context) -> Result<Outcome, Error> {
    let dir = ctx.dir.as_path();
    let worktrees: Vec<Worktree> = worktree::list(dir)?
        .into_iter()
        .filter(|worktree| !worktree.bare)
        .collect();

    let mut skipped = Vec::new();
    let mut resolved = Vec::new();
    for (worktree, result) in worktrees.iter().zip(resolve_all(&worktrees)) {
        match result {
            Ok(dirs) => resolved.push((worktree, dirs)),
            Err(reason) => skipped.push(Skipped {
                path: worktree.path.clone(),
                reason,
            }),
        }
    }

    let mut measured: Vec<Measured> = resolved
        .iter()
        .map(|(worktree, dirs)| Measured {
            worktree: (*worktree).clone(),
            usage: DirUsage::default(),
            packages: dirs.packages.clone(),
            shared_with: None,
        })
        .collect();
    let mut configured = Vec::new();
    let mut pending = Vec::new();
    for (index, (_, dirs)) in resolved.iter().enumerate() {
        configured.push(dirs.build.clone());
        configured.push(dirs.target.clone());
        for (directory, key) in distinct_directories(dirs) {
            if directory.exists() {
                pending.push((index, directory, key));
            }
        }
    }
    // A directory that contains another one is scanned first so the nested one is not counted twice.
    pending.sort_by_key(|(_, _, key)| key.components().count());

    let mut walker = Walker::new();
    let mut owners: Vec<(PathBuf, usize)> = Vec::new();
    for (index, directory, key) in pending {
        match owners.iter().find(|(owned, _)| key.starts_with(owned)) {
            Some((_, owner)) if *owner != index => {
                measured[index].shared_with.get_or_insert(*owner);
            }
            Some(_) => {}
            None => {
                owners.push((key, index));
                measured[index].usage.merge(layout::scan(&directory, &mut walker));
            }
        }
    }

    let orphans = orphans::find(&worktrees, &configured, &mut walker);
    let analysis = analysis::analyze(&measured);
    let home = home_directory();
    let bloat = crate::deps::summarize(ctx).ok();
    let report = Report {
        measured: &measured,
        analysis: &analysis,
        orphans: &orphans,
        skipped: &skipped,
        unreadable: walker.unreadable(),
        home: home.as_deref(),
        bloat: bloat.as_ref(),
    };

    let text = if ctx.json {
        render::report_json(&report)
    } else {
        render::render(&report, true)
    };
    crate::ui::print(&text)?;
    let findings = analysis.duplicated > 0 || !orphans.is_empty();
    Ok(if findings { Outcome::Findings } else { Outcome::Clean })
}

/// The home directory of the current user, used to shorten printed paths.
pub fn home_directory() -> Option<PathBuf> {
    let variables = if cfg!(windows) {
        ["USERPROFILE", "HOME"]
    } else {
        ["HOME", "USERPROFILE"]
    };
    variables.into_iter().find_map(env::var_os).map(PathBuf::from)
}

/// Returns the directories of one workspace with their canonical paths, each distinct location once.
/// The build directory comes first, which attributes hard linked artifacts to their unit.
fn distinct_directories(dirs: &BuildDirs) -> Vec<(PathBuf, PathBuf)> {
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let build = (dirs.build.clone(), canonical(&dirs.build));
    let target = (dirs.target.clone(), canonical(&dirs.target));
    if build.1 == target.1 {
        vec![build]
    } else {
        vec![build, target]
    }
}

/// Resolves the build directories of all worktrees, a few at a time.
fn resolve_all(worktrees: &[Worktree]) -> Vec<Result<BuildDirs, String>> {
    let mut results = Vec::with_capacity(worktrees.len());
    for batch in worktrees.chunks(METADATA_PARALLELISM) {
        thread::scope(|scope| {
            let handles: Vec<_> = batch
                .iter()
                .map(|worktree| scope.spawn(|| resolve_one(worktree)))
                .collect();
            for handle in handles {
                results.push(
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("internal error while reading cargo metadata".to_owned())),
                );
            }
        });
    }
    results
}

fn resolve_one(worktree: &Worktree) -> Result<BuildDirs, String> {
    if !worktree.path.is_dir() {
        return Err("directory is missing".to_owned());
    }
    cargo_dirs::resolve(&worktree.path).map_err(|err| match err {
        Error::Cargo(message) => message,
        other => other.to_string(),
    })
}
