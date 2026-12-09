//! The `descale report` command.

use std::collections::HashMap;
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
    let mut owners: HashMap<PathBuf, usize> = HashMap::new();
    let mut configured = Vec::new();
    for (worktree, dirs) in resolved {
        let index = measured.len();
        let mut usage = DirUsage::default();
        let mut shared_with = None;
        let mut directories = vec![dirs.target.clone()];
        if dirs.build != dirs.target {
            directories.push(dirs.build.clone());
        }
        for directory in directories {
            let key = directory.canonicalize().unwrap_or_else(|_| directory.clone());
            match owners.get(&key) {
                Some(owner) => {
                    shared_with.get_or_insert(*owner);
                }
                None => {
                    owners.insert(key, index);
                    usage.merge(layout::scan(&directory, &mut walker));
                }
            }
            configured.push(directory);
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
