//! The `descale cache why` command.
//!
//! Cargo gives every compiled unit a hash and keeps units with different hashes side by side.
//! When the same target of a package exists several times in one profile of a build
//! directory, invocations differed in something Cargo hashes, such as features, flags,
//! the toolchain or the target platform. Each build directory of every worktree is analyzed on
//! its own. The fingerprint documents Cargo writes for each unit name the difference, see
//! [`fingerprint`] for the fields that are read.

mod diff;
mod env;
mod fingerprint;
mod output;

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

use crate::cargo_dirs::{self, BuildDirs};
use crate::context::{Context, Outcome};
use crate::disk::Walker;
use crate::error::Error;
use crate::layout;
use crate::render::Skipped;
use crate::report::home_directory;
use crate::worktree::{self, Worktree};

use diff::{Findings, Scope, Unit};
use output::{Entry, Why};

/// Number of `cargo metadata` processes that run at the same time.
const METADATA_PARALLELISM: usize = 8;

/// Greatest number of threads that read fingerprints at the same time.
const READ_PARALLELISM: usize = 8;

/// Explains why packages are compiled more than once in the build directories of every
/// worktree of the repository containing the current directory.
pub fn run(ctx: &Context, package: Option<&str>) -> Result<Outcome, Error> {
    let worktrees: Vec<Worktree> = match worktree::list(&ctx.dir) {
        Ok(list) => list.into_iter().filter(|worktree| !worktree.bare).collect(),
        Err(Error::Git(_)) => vec![single_worktree(&ctx.dir)],
        Err(other) => return Err(other),
    };

    let host = cargo_dirs::host_triple(&ctx.dir).ok();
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
        let canonical = dirs
            .build
            .canonicalize()
            .unwrap_or_else(|_| dirs.build.clone());
        let shared_with = owners
            .iter()
            .find(|(owned, _)| *owned == canonical)
            .map(|(_, owner)| *owner);
        let (units, findings) = if shared_with.is_none() {
            owners.push((canonical, entries.len()));
            let mut units = collect_units(&dirs.build, &mut walker);
            diff::settle_actions(&mut units);
            let start = if ctx.dir.starts_with(&worktree.path) {
                &ctx.dir
            } else {
                &worktree.path
            };
            let config = env::ConfigEnv::load(start);
            let lookup = |var: &str| config.value(var, std::env::var(var).ok());
            let scope = Scope {
                package,
                host: host.as_deref(),
                env: &lookup,
            };
            let findings = diff::analyze(&units, &scope);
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

    if entries.is_empty() {
        let reason = skipped.first().map_or_else(
            || "no worktree found".to_owned(),
            |skipped| skipped.reason.clone(),
        );
        return Err(Error::Io {
            context: "nothing to analyze".to_owned(),
            source: io::Error::new(io::ErrorKind::NotFound, reason),
        });
    }

    let home = home_directory();
    let why = Why {
        entries: &entries,
        skipped: &skipped,
        package,
        home: home.as_deref(),
    };
    if let Some(package) = package {
        let any_units = entries.iter().any(|entry| !entry.units.is_empty());
        if any_units && !why.package_found() {
            return Err(Error::Io {
                context: format!("no package named {package}"),
                source: io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "it is not in the build directories of {}",
                        worktree_count(&entries)
                    ),
                ),
            });
        }
    }
    let text = if ctx.json {
        output::to_json(&why)
    } else {
        output::render(&why, true, output::terminal_width())
    };
    crate::ui::print(&text)?;
    Ok(if why.has_findings() {
        Outcome::Findings
    } else {
        Outcome::Clean
    })
}

fn worktree_count(entries: &[Entry]) -> String {
    let count = entries
        .iter()
        .filter(|entry| entry.shared_with.is_none())
        .count();
    format!(
        "{count} {}",
        if count == 1 { "worktree" } else { "worktrees" }
    )
}

/// The Cargo workspace containing `dir` as the only worktree, for directories outside a git
/// repository. Without a workspace, `dir` itself.
fn single_worktree(dir: &Path) -> Worktree {
    let root = Command::new("cargo")
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .current_dir(dir)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| {
            let manifest = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
            manifest.parent().map(Path::to_path_buf)
        })
        .unwrap_or_else(|| dir.to_path_buf());
    Worktree {
        path: root,
        branch: None,
        bare: false,
        detached: false,
        locked: false,
        prunable: false,
    }
}

/// Reads every unit of the build directory `root`. A unit without a readable fingerprint is
/// kept with an empty one so that it is counted as incomplete.
fn collect_units(root: &Path, walker: &mut Walker) -> Vec<Unit> {
    if !root.is_dir() {
        return Vec::new();
    }
    let classification = layout::classify(root, walker);
    let units: Vec<(layout::UnitKey, Vec<PathBuf>)> = classification.units.into_iter().collect();
    let files = read_all(&units);
    units
        .into_iter()
        .zip(files)
        .map(|((key, paths), files)| {
            let files = files.unwrap_or_else(|| fingerprint::UnitFiles {
                fingerprint: fingerprint::Fingerprint::from_text("", None, None),
                action: fingerprint::Action::Unknown,
                proc_macro: false,
            });
            Unit {
                package: key.name,
                hash: key.hash,
                location: key.profile,
                bytes: paths.iter().map(|path| walker.size(path)).sum(),
                action: files.action,
                fingerprint: files.fingerprint,
                proc_macro: files.proc_macro,
            }
        })
        .collect()
}

/// Reads the fingerprints and artifacts of `units` on several threads, in order.
fn read_all(units: &[(layout::UnitKey, Vec<PathBuf>)]) -> Vec<Option<fingerprint::UnitFiles>> {
    let threads = thread::available_parallelism()
        .map_or(1, |count| count.get())
        .min(READ_PARALLELISM);
    let chunk = units.len().div_ceil(threads).max(1);
    thread::scope(|scope| {
        let handles: Vec<_> = units
            .chunks(chunk)
            .map(|part| {
                let handle = scope.spawn(move || {
                    part.iter()
                        .map(|(key, paths)| fingerprint::read_unit(paths, &key.hash))
                        .collect::<Vec<_>>()
                });
                (part.len(), handle)
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|(len, handle)| {
                handle
                    .join()
                    .unwrap_or_else(|_| (0..len).map(|_| None).collect())
            })
            .collect()
    })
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
                results.push(handle.join().unwrap_or_else(|_| {
                    Err("internal error while reading cargo metadata".to_owned())
                }));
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
