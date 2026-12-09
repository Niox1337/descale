//! The `descale cache why` command.
//!
//! Cargo gives every compiled unit a hash and keeps units with different hashes side by side.
//! When the same target of a package exists several times in one profile of a build
//! directory, invocations differed in something Cargo hashes, such as features, flags,
//! the toolchain or the target platform. Each build directory of every worktree is analyzed on
//! its own. The fingerprint documents Cargo writes for each unit name the difference, see
//! [`fingerprint`] for the fields that are read.

mod diff;
mod fingerprint;
mod output;

use std::path::{Path, PathBuf};
use std::thread;

use crate::cargo_dirs::{self, BuildDirs};
use crate::context::{Context, Outcome};
use crate::disk::Walker;
use crate::error::Error;
use crate::layout;
use crate::render::Skipped;
use crate::report::home_directory;
use crate::worktree::{self, Worktree};

use diff::{Findings, Unit};
use output::{Entry, Why};

/// Number of `cargo metadata` processes that run at the same time.
const METADATA_PARALLELISM: usize = 8;

/// Explains why packages are compiled more than once in the build directories of every
/// worktree of the repository containing the current directory.
pub fn run(ctx: &Context, package: Option<&str>) -> Result<Outcome, Error> {
    let worktrees: Vec<Worktree> = worktree::list(&ctx.dir)?
        .into_iter()
        .filter(|worktree| !worktree.bare)
        .collect();

    let mut walker = Walker::new();
    let mut owners: Vec<(PathBuf, usize)> = Vec::new();
    let mut entries: Vec<Entry> = Vec::new();
    let mut skipped = Vec::new();
    for (worktree, result) in worktrees.iter().zip(resolve_all(&worktrees)) {
        let dirs = match result {
            Ok(dirs) => dirs,
            Err(reason) => {
                skipped.push(Skipped {
                    path: worktree.path.clone(),
                    reason,
                });
                continue;
            }
        };
        let canonical = dirs.build.canonicalize().unwrap_or_else(|_| dirs.build.clone());
        let shared_with = owners
            .iter()
            .find(|(owned, _)| *owned == canonical)
            .map(|(_, owner)| *owner);
        let (units, findings) = if shared_with.is_none() {
            owners.push((canonical, entries.len()));
            let mut units = collect_units(&dirs.build, &mut walker);
            diff::settle_actions(&mut units);
            let findings = diff::analyze(&units, package);
            (units, findings)
        } else {
            (Vec::new(), Findings::default())
        };
        entries.push(Entry {
            worktree: worktree.clone(),
            build_dir: dirs.build,
            shared_with,
            units,
            findings,
        });
    }

    let home = home_directory();
    let why = Why {
        entries: &entries,
        skipped: &skipped,
        package,
        home: home.as_deref(),
    };
    let text = if ctx.json {
        output::to_json(&why)
    } else {
        output::render(&why, true)
    };
    crate::ui::print(&text)?;
    Ok(if why.has_findings() { Outcome::Findings } else { Outcome::Clean })
}

/// Reads every unit of the build directory `root` that has a fingerprint.
fn collect_units(root: &Path, walker: &mut Walker) -> Vec<Unit> {
    if !root.is_dir() {
        return Vec::new();
    }
    let classification = layout::classify(root, walker);
    let mut units = Vec::new();
    for (key, paths) in classification.units {
        let Some(files) = fingerprint::read_unit(&paths) else {
            continue;
        };
        let bytes = paths.iter().map(|path| walker.size(path)).sum();
        units.push(Unit {
            package: key.name,
            hash: key.hash,
            location: key.profile,
            bytes,
            action: files.action,
            fingerprint: files.fingerprint,
            proc_macro: files.proc_macro,
        });
    }
    units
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
