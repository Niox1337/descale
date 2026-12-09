//! The `descale worktree seed` command.
//!
//! Seeding clones the compiled third party crates of one worktree into another one, so the
//! first build of the new worktree only compiles the packages of the workspace itself.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cargo_dirs::{self, BuildDirs};
use crate::clone::{self, Stats};
use crate::disk::Walker;
use crate::context::{Context, Outcome};
use crate::error::Error;
use crate::layout;
use crate::render;
use crate::sweep::lock::{self, Held};
use crate::worktree::{self, Worktree};

/// What a seed run did or would do.
#[derive(Debug, Default)]
pub struct Summary {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub dry_run: bool,
    /// Compiled units cloned into the destination.
    pub units: usize,
    /// Packages inside the worktrees that were not cloned because Cargo recompiles them.
    pub local_packages: BTreeSet<String>,
    /// Units the source has, cloned or not.
    pub source_units: usize,
    /// Units left out because files they wrote refer to the directory of the source.
    pub path_dependent: usize,
    /// Logical size of everything that is cloned or planned to be cloned.
    pub planned_bytes: u64,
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
pub fn run(ctx: &Context, source: &Path, dry_run: bool) -> Result<Outcome, Error> {
    let dir = ctx.dir.as_path();
    let worktrees: Vec<Worktree> = worktree::list(dir)?
        .into_iter()
        .filter(|worktree| !worktree.bare)
        .collect();
    let destination = enclosing_worktree(&worktrees, dir)?;
    let source = matching_worktree(&worktrees, source)?;
    if canonical(&source.path) == canonical(&destination.path) {
        return Err(Error::Seed("the source is the worktree to seed".to_owned()));
    }

    let mut source_dirs = cargo_dirs::resolve(&source.path).map_err(|err| context(&source.path, err))?;
    let mut destination_dirs =
        cargo_dirs::resolve(&destination.path).map_err(|err| context(&destination.path, err))?;
    source_dirs.packages =
        cargo_dirs::local_packages(&source.path).map_err(|err| context(&source.path, err))?;
    destination_dirs.packages =
        cargo_dirs::local_packages(&destination.path).map_err(|err| context(&destination.path, err))?;
    let mut summary = Summary {
        source: source.path.clone(),
        destination: destination.path.clone(),
        dry_run,
        ..Summary::default()
    };
    let started = Instant::now();
    let _locks = if dry_run {
        None
    } else {
        Some(lock_builds(&source_dirs, &destination_dirs)?)
    };
    let actions = plan(&source_dirs, &destination_dirs, &mut summary)?;
    if !dry_run {
        execute(&actions, &mut summary)?;
    }
    summary.elapsed = started.elapsed();

    let text = if ctx.json {
        render::seed_json(&summary)
    } else {
        let home = crate::report::home_directory();
        render::seed_summary(&summary, home.as_deref(), true)
    };
    crate::ui::print(&text)?;
    Ok(Outcome::Clean)
}

/// Takes the Cargo locks of both build directories so no build runs while units are cloned.
fn lock_builds(source: &BuildDirs, destination: &BuildDirs) -> Result<(Held, Held), Error> {
    let take = |dirs: &BuildDirs, role: &str| {
        lock::lock_existing(&layout::profile_roots(&dirs.build)).map_err(|busy| {
            Error::Seed(format!(
                "Cargo is using the build directory of the {role} worktree ({}), try again when it has finished",
                busy.reason()
            ))
        })
    };
    Ok((take(source, "source")?, take(destination, "destination")?))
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
    let needles = path_needles(&source.build);
    let classification = layout::classify(&source.build, &mut Walker::new());
    let mut actions = Vec::new();
    for (key, paths) in classification.units {
        summary.source_units += 1;
        let name = key.name.replace('-', "_");
        if packages.contains(&name) {
            summary.local_packages.insert(key.name);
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
        if refers_to_source(&paths, &needles) {
            summary.path_dependent += 1;
            continue;
        }
        summary.units += 1;
        summary.planned_bytes += paths.iter().map(|path| clone::tree_len(path)).sum::<u64>();
        actions.extend(paths.into_iter().zip(targets).map(|(source, destination)| Action {
            source,
            destination,
        }));
    }
    // Fingerprints go last so a unit only looks complete once its outputs exist.
    actions.sort_by_key(|action| action.destination.components().any(|part| part.as_os_str() == ".fingerprint"));
    Ok(actions)
}

/// The spellings of the source build directory that tools may have written into files.
fn path_needles(build: &Path) -> Vec<Vec<u8>> {
    let mut needles = vec![build.to_string_lossy().into_owned().into_bytes()];
    let canonical = canonical(build).to_string_lossy().into_owned().into_bytes();
    if canonical != needles[0] {
        needles.push(canonical);
    }
    needles
}

/// Files up to this size in a unit's `out` directory are searched for the source path.
const NEEDLE_FILE_LIMIT: u64 = 256 * 1024;

/// Upper bounds on the work spent searching one unit.
const NEEDLE_FILE_COUNT: usize = 5_000;
const NEEDLE_BYTE_BUDGET: u64 = 64 * 1024 * 1024;

/// Extensions of compiled artifacts, which cannot be relocated by editing and are not searched.
const ARTIFACT_EXTENSIONS: [&str; 9] = ["rlib", "rmeta", "o", "a", "so", "dylib", "dll", "lib", "d"];

/// Whether a file that a unit wrote into its `out` directory contains the path of the source
/// build directory. Such files, for example CMake caches, break when they are moved.
///
/// shortcut: units whose search exceeds the file or byte budget count as referring to the
/// source, upgrade when a real project needs bigger budgets.
fn refers_to_source(paths: &[PathBuf], needles: &[Vec<u8>]) -> bool {
    let mut files = 0;
    let mut bytes = 0;
    paths
        .iter()
        .map(|path| path.join("out"))
        .filter(|out| out.is_dir())
        .any(|out| mentions_path(&out, needles, &mut files, &mut bytes))
}

fn mentions_path(dir: &Path, needles: &[Vec<u8>], files: &mut usize, bytes: &mut u64) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if mentions_path(&path, needles, files, bytes) {
                return true;
            }
            continue;
        }
        let artifact = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ARTIFACT_EXTENSIONS.contains(&ext));
        if !kind.is_file() || artifact {
            continue;
        }
        *files += 1;
        if *files > NEEDLE_FILE_COUNT || *bytes > NEEDLE_BYTE_BUDGET {
            return true;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() > NEEDLE_FILE_LIMIT {
            continue;
        }
        *bytes += meta.len();
        let Ok(content) = std::fs::read(&path) else {
            continue;
        };
        if needles
            .iter()
            .any(|needle| content.windows(needle.len()).any(|window| window == needle.as_slice()))
        {
            return true;
        }
    }
    false
}

/// Suffix of the temporary name a path carries until it is complete.
const PARTIAL_SUFFIX: &str = ".descale-partial";

fn partial_path(destination: &Path) -> PathBuf {
    let mut name = destination.file_name().unwrap_or_default().to_os_string();
    name.push(PARTIAL_SUFFIX);
    destination.with_file_name(name)
}

fn remove_any(path: &Path) {
    let _ = std::fs::remove_dir_all(path).or_else(|_| std::fs::remove_file(path));
}

/// Clones every planned path to a temporary name and renames it into place, so an interrupted
/// run never leaves a truncated file under a name Cargo trusts.
fn execute(actions: &[Action], summary: &mut Summary) -> Result<(), Error> {
    for action in actions {
        let partial = partial_path(&action.destination);
        let result = clone_into_place(action, &partial, &mut summary.stats);
        if let Err(err) = result {
            remove_any(&partial);
            return Err(Error::Io {
                context: format!("failed to clone {}", action.source.display()),
                source: err,
            });
        }
    }
    Ok(())
}

fn clone_into_place(action: &Action, partial: &Path, stats: &mut clone::Stats) -> std::io::Result<()> {
    if let Some(parent) = action.destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    remove_any(partial);
    let exists = || std::io::Error::from(std::io::ErrorKind::AlreadyExists);
    if action.destination.exists() {
        return Err(exists());
    }
    clone::clone_path(&action.source, partial, stats)?;
    if action.destination.exists() {
        return Err(exists());
    }
    std::fs::rename(partial, &action.destination)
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
        assert_eq!(summary.local_packages.len(), 1);
        assert!(summary.local_packages.contains("my-app"));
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
    fn leaves_out_units_whose_output_names_the_source_directory() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        write(&source, &format!("debug/build/plain/{HASH}/out/generated.rs"), 100);
        let cache = source.join(format!("debug/build/cmake-lib/{HASH}/out/build/CMakeCache.txt"));
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        fs::write(&cache, format!("CMAKE_CACHEFILE_DIR:INTERNAL={}/out/build\n", source.display())).unwrap();

        let mut summary = Summary::default();
        let actions = plan(&dirs(&source, &[]), &dirs(&destination, &[]), &mut summary).unwrap();
        execute(&actions, &mut summary).unwrap();

        assert_eq!(summary.units, 1);
        assert_eq!(summary.path_dependent, 1);
        assert_eq!(summary.source_units, 2);
        assert!(destination.join(format!("debug/build/plain/{HASH}")).is_dir());
        assert!(!destination.join(format!("debug/build/cmake-lib/{HASH}")).exists());
    }

    #[test]
    fn writes_fingerprints_last_and_leaves_no_temporary_names_behind() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        write(&source, &format!("debug/.fingerprint/syn-{HASH}/lib-syn"), 100);
        write(&source, &format!("debug/deps/libsyn-{HASH}.rlib"), 3_000);
        write(&source, &format!("debug/deps/syn-{HASH}.d"), 100);

        let mut summary = Summary::default();
        let actions = plan(&dirs(&source, &[]), &dirs(&destination, &[]), &mut summary).unwrap();

        let last = actions.last().unwrap();
        assert!(last.destination.to_string_lossy().contains(".fingerprint"));
        assert_eq!(actions.len(), 3);

        execute(&actions, &mut summary).unwrap();
        let leftovers: Vec<_> = walk(&destination)
            .into_iter()
            .filter(|path| path.to_string_lossy().ends_with(".descale-partial"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(walk(&path));
            }
            found.push(path);
        }
        found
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
