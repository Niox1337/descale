//! The `descale report` command.

use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;

use crate::analysis::{self, Measured};
use crate::cargo_dirs::{self, BuildDirs};
use crate::disk::Walker;
use crate::error::Error;
use crate::layout::{self, DirUsage};
use crate::orphans;
use crate::render::{self, Report, Skipped};
use crate::worktree::{self, Worktree};

/// Number of `cargo metadata` processes that run at the same time.
const METADATA_PARALLELISM: usize = 8;

/// Audits the build directories of every worktree of the repository containing `dir` and prints the result.
pub fn run(dir: &Path) -> Result<(), Error> {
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

    let mut walker = Walker::new();
    let mut measured: Vec<Measured> = Vec::new();
    let mut owners: Vec<(PathBuf, usize)> = Vec::new();
    let mut configured = Vec::new();
    for (worktree, dirs) in resolved {
        let index = measured.len();
        let mut usage = DirUsage::default();
        let mut shared_with = None;
        configured.push(dirs.build.clone());
        configured.push(dirs.target.clone());
        for (directory, key) in distinct_directories(&dirs) {
            if !directory.exists() {
                continue;
            }
            match owners.iter().find(|(owned, _)| key.starts_with(owned)) {
                Some((_, owner)) if *owner != index => {
                    shared_with.get_or_insert(*owner);
                }
                Some(_) => {}
                None => {
                    owners.push((key, index));
                    usage.merge(layout::scan(&directory, &mut walker));
                }
            }
        }
        measured.push(Measured {
            worktree: worktree.clone(),
            usage,
            packages: dirs.packages,
            shared_with,
        });
    }

    let orphans = orphans::find(&worktrees, &configured, &mut walker);
    let analysis = analysis::analyze(&measured);
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let report = Report {
        measured: &measured,
        analysis: &analysis,
        orphans: &orphans,
        skipped: &skipped,
        unreadable: walker.unreadable(),
        home: home.as_deref(),
    };

    let text = render::render(&report, true);
    let mut stdout = anstream::stdout().lock();
    match stdout.write_all(text.as_bytes()).and_then(|()| stdout.flush()) {
        Err(source) if source.kind() != io::ErrorKind::BrokenPipe => Err(Error::Io {
            context: "failed to write the report".to_owned(),
            source,
        }),
        _ => Ok(()),
    }
}

/// Returns the directories of one workspace with their canonical paths, each distinct location once.
///
/// A directory that contains the other one comes first so the nested one is not counted twice.
/// Otherwise the build directory comes first, which attributes hard linked artifacts to their unit.
fn distinct_directories(dirs: &BuildDirs) -> Vec<(PathBuf, PathBuf)> {
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let build = (dirs.build.clone(), canonical(&dirs.build));
    let target = (dirs.target.clone(), canonical(&dirs.target));
    if build.1 == target.1 {
        vec![build]
    } else if build.1.starts_with(&target.1) {
        vec![target, build]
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
