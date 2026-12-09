//! The `descale report` command.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

use crate::analysis::{self, Measured};
use crate::cargo_dirs::{self, BuildDirs};
use crate::clone;
use crate::context::{Context, Outcome};
use crate::disk::Walker;
use crate::error::Error;
use crate::layout::{self, DirUsage};
use crate::orphans;
use crate::render::{self, Finding, Report, Skipped};
use crate::worktree::{self, Worktree};

/// Number of `cargo metadata` processes that run at the same time.
const METADATA_PARALLELISM: usize = 8;

/// What a measurement may reach before a strict run fails, in bytes.
pub const DEFAULT_LIMIT: u64 = 100_000_000;

/// Options of the report that the command line sets.
#[derive(Debug, Clone)]
pub struct Options {
    /// Show every worktree.
    pub all: bool,
    /// Add a summary of the dependency bloat of the workspace, which runs `cargo tree`.
    pub deps: bool,
    /// Duplicated bytes above this are a finding.
    pub max_duplicated: u64,
    /// Bytes of build directories whose worktree git lists as missing above this are a finding.
    pub max_stale: u64,
    /// The run fails on findings, which the text states.
    pub strict: bool,
    /// The command line set a limit, so the text states how the run measured against them.
    pub limit_given: bool,
}

/// Audits the build directories of every worktree of the repository containing `dir` and prints the result.
pub fn run(ctx: &Context, options: &Options) -> Result<Outcome, Error> {
    let dir = ctx.dir.as_path();
    let listed = match worktree::list(dir) {
        Ok(listed) => listed,
        Err(Error::Git(_)) => vec![single_workspace(dir)?],
        Err(other) => return Err(other),
    };
    let worktrees: Vec<Worktree> = listed
        .into_iter()
        .filter(|worktree| !worktree.bare)
        .collect();

    let subdir = workspace_subdir(dir, &worktrees);

    let mut skipped = Vec::new();
    let mut resolved = Vec::new();
    for (worktree, result) in worktrees.iter().zip(resolve_all(&worktrees, &subdir)) {
        match result {
            Ok(dirs) => resolved.push((worktree, dirs)),
            Err(reason) => skipped.push(Skipped {
                path: worktree.path.clone(),
                reason,
            }),
        }
    }

    if resolved.is_empty() {
        if let Some(first) = skipped.first() {
            return Err(Error::Report(format!(
                "no worktree could be measured, {}: {}",
                first.path.display(),
                first.reason
            )));
        }
    }

    let mut measured: Vec<Measured> = resolved
        .iter()
        .map(|(worktree, dirs)| Measured {
            worktree: (*worktree).clone(),
            usage: DirUsage::default(),
            packages: dirs.packages.clone(),
            shared_with: None,
            build_dir: dirs.build.clone(),
            target_dir: dirs.target.clone(),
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
                measured[index]
                    .usage
                    .merge(layout::scan(&directory, &mut walker));
            }
        }
    }

    // A worktree moved with plain `mv` did not leave its build directories behind.
    let moved = crate::neighbours::find_moved(dir, &worktrees);
    let (known, _) = crate::neighbours::relocate(&worktrees, &moved);
    let orphans = orphans::find(&known, &configured, &mut walker);
    let analysis = analysis::analyze(&measured);
    let home = home_directory();
    let bloat = if options.deps {
        crate::deps::summarize(ctx).ok()
    } else {
        None
    };
    let mut notes = Vec::new();
    for variable in [
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
    ] {
        if env::var_os(variable).is_some() {
            notes.push(format!(
                "{variable} is set in this environment, so it applies to every worktree. Unset it to measure the target directory of each worktree."
            ));
        }
    }
    let mut findings = Vec::new();
    if analysis.duplicated > options.max_duplicated {
        findings.push(Finding {
            kind: "duplicated",
            bytes: analysis.duplicated,
            limit: options.max_duplicated,
        });
    }
    let stale: u64 = orphans
        .iter()
        .filter(|orphan| orphan.certainty == orphans::Certainty::Removed)
        .map(|orphan| orphan.bytes)
        .sum();
    if stale > options.max_stale {
        findings.push(Finding {
            kind: "stale",
            bytes: stale,
            limit: options.max_stale,
        });
    }
    let report = Report {
        measured: &measured,
        analysis: &analysis,
        orphans: &orphans,
        skipped: &skipped,
        unreadable: walker.unreadable(),
        home: home.as_deref(),
        bloat: bloat.as_ref(),
        notes: &notes,
        all: options.all,
        findings: &findings,
        limits: render::Limits {
            max_duplicated: options.max_duplicated,
            max_stale: options.max_stale,
        },
        strict: options.strict,
        cloning: measured
            .first()
            .and_then(|first| clone::shares_blocks(nearest_existing(&first.build_dir))),
        show_limits: options.strict || options.limit_given,
    };

    let text = if ctx.json {
        render::report_json(&report)
    } else {
        render::render(&report, true, crate::ui::terminal_width())
    };
    crate::ui::print(&text)?;
    Ok(if findings.is_empty() {
        Outcome::Clean
    } else {
        Outcome::Findings
    })
}

/// `path` or its closest ancestor that exists.
fn nearest_existing(path: &Path) -> &Path {
    path.ancestors()
        .find(|ancestor| ancestor.exists())
        .unwrap_or(path)
}

/// The home directory of the current user, used to shorten printed paths.
pub fn home_directory() -> Option<PathBuf> {
    let variables = if cfg!(windows) {
        ["USERPROFILE", "HOME"]
    } else {
        ["HOME", "USERPROFILE"]
    };
    variables
        .into_iter()
        .find_map(env::var_os)
        .map(PathBuf::from)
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

/// A Cargo workspace outside any git repository, reported as its only worktree.
fn single_workspace(dir: &Path) -> Result<Worktree, Error> {
    let output = Command::new("cargo")
        .current_dir(dir)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .output();
    let root = output
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| {
            let manifest = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            Path::new(&manifest).parent().map(Path::to_path_buf)
        });
    match root {
        Some(path) => Ok(Worktree {
            path,
            branch: None,
            bare: false,
            detached: false,
            locked: false,
            prunable: false,
        }),
        None => Err(Error::Report(
            "descale report audits the worktrees of a git repository, run it inside one or inside a Cargo project".to_owned(),
        )),
    }
}

/// The location of the Cargo workspace below the root of the worktree that contains `dir`,
/// empty when the workspace is at the root or cannot be found.
fn workspace_subdir(dir: &Path, worktrees: &[Worktree]) -> PathBuf {
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let here = canonical(dir);
    let owner = worktrees
        .iter()
        .filter(|worktree| here.starts_with(canonical(&worktree.path)))
        .max_by_key(|worktree| worktree.path.components().count());
    let Some(owner) = owner else {
        return PathBuf::new();
    };
    let output = Command::new("cargo")
        .current_dir(dir)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .output();
    let Ok(output) = output else {
        return PathBuf::new();
    };
    if !output.status.success() {
        return PathBuf::new();
    }
    let manifest = String::from_utf8_lossy(&output.stdout);
    let Some(workspace) = Path::new(manifest.trim()).parent() else {
        return PathBuf::new();
    };
    canonical(workspace)
        .strip_prefix(canonical(&owner.path))
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

/// Resolves the build directories of all worktrees, a few at a time.
fn resolve_all(worktrees: &[Worktree], subdir: &Path) -> Vec<Result<BuildDirs, String>> {
    let mut results = Vec::with_capacity(worktrees.len());
    for batch in worktrees.chunks(METADATA_PARALLELISM) {
        thread::scope(|scope| {
            let handles: Vec<_> = batch
                .iter()
                .map(|worktree| scope.spawn(|| resolve_one(worktree, subdir)))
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

fn resolve_one(worktree: &Worktree, subdir: &Path) -> Result<BuildDirs, String> {
    if !worktree.path.is_dir() {
        return Err(render::MISSING_DIRECTORY.to_owned());
    }
    let workspace = worktree.path.join(subdir);
    if !workspace.is_dir() {
        return Err(format!("has no directory {}", subdir.display()));
    }
    cargo_dirs::resolve(&workspace).map_err(|err| match err {
        Error::Cargo(message) => message,
        other => other.to_string(),
    })
}
