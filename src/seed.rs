//! The `descale worktree seed` command.
//!
//! Seeding clones the compiled third party crates of one worktree into another one, so the
//! first build of the new worktree only compiles the packages of the workspace itself.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cargo_dirs::{self, BuildDirs};
use crate::clone::{self, Stats};
use crate::disk::Walker;
use crate::error::Error;
use crate::layout;
use crate::render;
use crate::worktree::{self, Worktree};

/// What a seed run did or would do.
#[derive(Debug, Default)]
pub struct Summary {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub dry_run: bool,
    /// Compiled units cloned into the destination.
    pub units: usize,
    /// Workspace packages that were not cloned because Cargo recompiles them.
    pub workspace_packages: BTreeSet<String>,
    /// Units that the destination already had.
    pub present: usize,
    pub stats: Stats,
    pub elapsed: Duration,
}

/// One path to clone.
#[derive(Debug)]
struct Action {
    source: PathBuf,
    destination: PathBuf,
}

/// Seeds the worktree that contains `dir` from the worktree at `source`.
pub fn run(dir: &Path, source: &Path, dry_run: bool) -> Result<(), Error> {
    let worktrees: Vec<Worktree> = worktree::list(dir)?
        .into_iter()
        .filter(|worktree| !worktree.bare)
        .collect();
    let destination = enclosing_worktree(&worktrees, dir)?;
    let source = matching_worktree(&worktrees, source)?;
    if canonical(&source.path) == canonical(&destination.path) {
        return Err(Error::Seed("the source is the worktree to seed".to_owned()));
    }

    let source_dirs = cargo_dirs::resolve(&source.path).map_err(|err| context(&source.path, err))?;
    let destination_dirs =
        cargo_dirs::resolve(&destination.path).map_err(|err| context(&destination.path, err))?;
    let mut summary = Summary {
        source: source.path.clone(),
        destination: destination.path.clone(),
        dry_run,
        ..Summary::default()
    };
    let started = Instant::now();
    let actions = plan(&source_dirs, &destination_dirs, &mut summary)?;
    if !dry_run {
        execute(&actions, &mut summary)?;
    } else {
        summary.stats.cloned_bytes = actions.iter().map(|action| clone::tree_len(&action.source)).sum();
    }
    summary.elapsed = started.elapsed();

    let home = crate::report::home_directory();
    let text = render::seed_summary(&summary, home.as_deref(), true);
    let mut stdout = anstream::stdout().lock();
    match stdout.write_all(text.as_bytes()).and_then(|()| stdout.flush()) {
        Err(source) if source.kind() != std::io::ErrorKind::BrokenPipe => Err(Error::Io {
            context: "failed to write the summary".to_owned(),
            source,
        }),
        _ => Ok(()),
    }
}

fn context(worktree: &Path, err: Error) -> Error {
    Error::Seed(format!("{}: {err}", worktree.display()))
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The worktree whose directory contains `dir`.
fn enclosing_worktree<'a>(worktrees: &'a [Worktree], dir: &Path) -> Result<&'a Worktree, Error> {
    let dir = canonical(dir);
    worktrees
        .iter()
        .filter(|worktree| dir.starts_with(canonical(&worktree.path)))
        .max_by_key(|worktree| worktree.path.components().count())
        .ok_or_else(|| Error::Seed("the current directory is not inside a worktree".to_owned()))
}

/// The worktree that lives at `path`.
fn matching_worktree<'a>(worktrees: &'a [Worktree], path: &Path) -> Result<&'a Worktree, Error> {
    let wanted = path.canonicalize().map_err(|err| {
        Error::Seed(format!("cannot read {}: {err}", path.display()))
    })?;
    worktrees
        .iter()
        .find(|worktree| canonical(&worktree.path) == wanted)
        .ok_or_else(|| {
            Error::Seed(format!(
                "{} is not a worktree of this repository",
                path.display()
            ))
        })
}

/// Decides which paths of the source build directory to clone.
fn plan(source: &BuildDirs, destination: &BuildDirs, summary: &mut Summary) -> Result<Vec<Action>, Error> {
    if canonical(&source.build) == canonical(&destination.build) {
        return Err(Error::Seed(
            "both worktrees already use the same build directory".to_owned(),
        ));
    }
    if !source.build.is_dir() {
        return Err(Error::Seed(format!(
            "{} does not exist, build the source worktree first",
            source.build.display()
        )));
    }
    let packages: BTreeSet<&String> = source.packages.iter().chain(&destination.packages).collect();
    let classification = layout::classify(&source.build, &mut Walker::new());
    let mut actions = Vec::new();
    for (key, paths) in classification.units {
        let name = key.name.replace('-', "_");
        if packages.contains(&name) {
            summary.workspace_packages.insert(key.name);
            continue;
        }
        let targets: Vec<PathBuf> = paths
            .iter()
            .filter_map(|path| path.strip_prefix(&source.build).ok())
            .map(|relative| destination.build.join(relative))
            .collect();
        if targets.iter().any(|target| target.exists()) {
            summary.present += 1;
            continue;
        }
        summary.units += 1;
        actions.extend(paths.into_iter().zip(targets).map(|(source, destination)| Action {
            source,
            destination,
        }));
    }
    Ok(actions)
}

/// Clones every planned path. A path that fails halfway is removed again.
fn execute(actions: &[Action], summary: &mut Summary) -> Result<(), Error> {
    for action in actions {
        let result = match action.destination.parent() {
            Some(parent) => std::fs::create_dir_all(parent),
            None => Ok(()),
        }
        .and_then(|()| clone::clone_path(&action.source, &action.destination, &mut summary.stats));
        if let Err(err) = result {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                let _ = std::fs::remove_dir_all(&action.destination)
                    .or_else(|_| std::fs::remove_file(&action.destination));
            }
            return Err(Error::Io {
                context: format!("failed to clone {}", action.source.display()),
                source: err,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;

    use super::{Summary, execute, matching_worktree, plan};
    use crate::cargo_dirs::BuildDirs;
    use crate::worktree::Worktree;

    const HASH: &str = "0123456789abcdef";
    const OTHER_HASH: &str = "fedcba9876543210";

    fn write(root: &Path, relative: &str, bytes: usize) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![1u8; bytes]).unwrap();
    }

    fn dirs(root: &Path, packages: &[&str]) -> BuildDirs {
        BuildDirs {
            target: root.to_path_buf(),
            build: root.to_path_buf(),
            packages: packages.iter().map(|name| (*name).to_owned()).collect::<BTreeSet<_>>(),
        }
    }

    #[test]
    fn clones_dependencies_and_leaves_out_workspace_packages() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        write(&source, &format!("debug/build/serde/{HASH}/out/libserde.rlib"), 4_000);
        write(&source, &format!("debug/build/my-app/{HASH}/out/libmy_app.rlib"), 4_000);
        write(&source, &format!("debug/.fingerprint/syn-{HASH}/lib-syn"), 100);
        write(&source, &format!("debug/deps/libsyn-{HASH}.rlib"), 3_000);
        write(&source, &format!("debug/deps/libmy_app-{OTHER_HASH}.rlib"), 3_000);
        write(&source, &format!("debug/.fingerprint/my-app-{OTHER_HASH}/lib-my_app"), 100);
        write(&source, "debug/my-app", 5_000);
        write(&source, "debug/incremental/my_app-1/data", 9_000);

        let mut summary = Summary::default();
        let actions = plan(&dirs(&source, &["my_app"]), &dirs(&destination, &[]), &mut summary).unwrap();
        execute(&actions, &mut summary).unwrap();

        assert_eq!(summary.units, 2);
        assert_eq!(summary.workspace_packages.len(), 1);
        assert!(summary.workspace_packages.contains("my-app"));
        assert!(destination.join(format!("debug/build/serde/{HASH}/out/libserde.rlib")).is_file());
        assert!(destination.join(format!("debug/deps/libsyn-{HASH}.rlib")).is_file());
        assert!(destination.join(format!("debug/.fingerprint/syn-{HASH}/lib-syn")).is_file());
        assert!(!destination.join(format!("debug/build/my-app/{HASH}")).exists());
        assert!(!destination.join(format!("debug/deps/libmy_app-{OTHER_HASH}.rlib")).exists());
        assert!(!destination.join("debug/my-app").exists());
        assert!(!destination.join("debug/incremental").exists());
        assert_eq!(summary.stats.total(), 4_000 + 100 + 3_000);
    }

    #[test]
    fn keeps_units_the_destination_already_has() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        write(&source, &format!("debug/build/serde/{HASH}/out/a"), 100);
        write(&source, &format!("debug/build/rand/{HASH}/out/b"), 100);
        write(&destination, &format!("debug/build/serde/{HASH}/out/local"), 7);

        let mut summary = Summary::default();
        let actions = plan(&dirs(&source, &[]), &dirs(&destination, &[]), &mut summary).unwrap();
        execute(&actions, &mut summary).unwrap();

        assert_eq!(summary.units, 1);
        assert_eq!(summary.present, 1);
        assert!(destination.join(format!("debug/build/serde/{HASH}/out/local")).is_file());
        assert!(!destination.join(format!("debug/build/serde/{HASH}/out/a")).exists());
        assert!(destination.join(format!("debug/build/rand/{HASH}/out/b")).is_file());
    }

    #[test]
    fn refuses_a_shared_or_missing_build_directory() {
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared");
        fs::create_dir(&shared).unwrap();
        let err = plan(&dirs(&shared, &[]), &dirs(&shared, &[]), &mut Summary::default()).unwrap_err();
        assert!(err.to_string().contains("same build directory"), "{err}");

        let missing = temp.path().join("missing");
        let err = plan(&dirs(&missing, &[]), &dirs(&shared, &[]), &mut Summary::default()).unwrap_err();
        assert!(err.to_string().contains("build the source worktree first"), "{err}");
    }

    #[test]
    fn rejects_a_directory_that_is_not_a_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let known = temp.path().join("repo");
        let stranger = temp.path().join("stranger");
        fs::create_dir(&known).unwrap();
        fs::create_dir(&stranger).unwrap();
        let worktrees = [Worktree {
            path: known.clone(),
            branch: None,
            bare: false,
            detached: false,
            locked: false,
            prunable: false,
        }];
        assert!(matching_worktree(&worktrees, &known).is_ok());
        let err = matching_worktree(&worktrees, &stranger).unwrap_err();
        assert!(err.to_string().contains("not a worktree"), "{err}");
    }
}
