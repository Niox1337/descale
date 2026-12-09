//! The `descale worktree seed` command.
//!
//! Seeding clones the compiled third party crates of one worktree into another one, so the
//! first build of the new worktree only compiles the packages of the workspace itself.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::cargo_dirs::{self, BuildDirs};
use crate::clone::{self, Stats};
use crate::context::{Context, Outcome};
use crate::disk::Walker;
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
    /// Cloned units that belong to packages of the worktree.
    pub local_units: usize,
    /// Source files of the destination that are identical to the source worktree and were
    /// given its modification time.
    pub dated_files: usize,
    /// Source files of the destination that differ from the source worktree and were touched.
    pub touched_files: usize,
    /// Whether the units of the worktree's own packages were reused.
    pub workspace: bool,
    /// Units that could not be cloned, with the reason.
    pub failed: Vec<(String, String)>,
    pub stats: Stats,
    pub elapsed: Duration,
}

/// One path to clone.
#[derive(Debug)]
struct Action {
    source: PathBuf,
    destination: PathBuf,
    /// Position of the unit the path belongs to.
    unit: usize,
    name: String,
}

/// Seeds the worktree that contains `dir` from the worktree at `source`.
pub fn run(ctx: &Context, source: &Path, dry_run: bool, workspace: bool) -> Result<Outcome, Error> {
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

    let mut source_dirs =
        cargo_dirs::resolve(&source.path).map_err(|err| context(&source.path, err))?;
    let mut destination_dirs =
        cargo_dirs::resolve(&destination.path).map_err(|err| context(&destination.path, err))?;
    let source_local =
        cargo_dirs::local_packages(&source.path).map_err(|err| context(&source.path, err))?;
    let destination_local = cargo_dirs::local_packages(&destination.path)
        .map_err(|err| context(&destination.path, err))?;
    source_dirs.packages = source_local.names;
    destination_dirs.packages = destination_local.names;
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
    let reuse_workspace = workspace
        && (dry_run
            || sync_times(
                &source.path,
                &destination.path,
                &destination_local.dirs,
                &[
                    destination_dirs.build.clone(),
                    destination_dirs.target.clone(),
                ],
                &mut summary,
            ));
    summary.workspace = reuse_workspace;
    let actions = plan(
        &source_dirs,
        &destination_dirs,
        reuse_workspace,
        &mut summary,
    )?;
    if !dry_run {
        execute(&actions, &destination_dirs.build, &mut summary);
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

/// Takes a shared Cargo lock on the source, so several seeds may read it at once, and an
/// exclusive one on the destination, so no build runs while units are cloned into it.
///
/// The destination profile directories and lock files are created first, because a destination
/// that was never built has none and Cargo would otherwise start building unobserved.
fn lock_builds(source: &BuildDirs, destination: &BuildDirs) -> Result<(Held, Held), Error> {
    let busy = |role: &str, busy: lock::Busy| {
        Error::Seed(format!(
            "Cargo is using the build directory of the {role} worktree ({}), try again when it has finished",
            busy.reason()
        ))
    };
    let source_profiles = layout::profile_roots(&source.build);
    let held_source =
        lock::lock_existing_shared(&source_profiles).map_err(|err| busy("source", err))?;

    let mut destination_profiles = Vec::new();
    for profile in &source_profiles {
        let Ok(relative) = profile.strip_prefix(&source.build) else {
            continue;
        };
        let target = destination.build.join(relative);
        let io_error = |source| Error::Io {
            context: format!("failed to prepare {}", target.display()),
            source,
        };
        std::fs::create_dir_all(&target).map_err(io_error)?;
        for name in lock::CARGO_LOCK_FILES {
            let wanted = target.join(name);
            if profile.join(name).is_file() && !wanted.exists() {
                std::fs::File::create(&wanted).map_err(io_error)?;
            }
        }
        destination_profiles.push(target);
    }
    let held_destination =
        lock::lock_existing(&destination_profiles).map_err(|err| busy("destination", err))?;
    Ok((held_source, held_destination))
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
    let wanted = path
        .canonicalize()
        .map_err(|err| Error::Seed(format!("cannot read {}: {err}", path.display())))?;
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
fn plan(
    source: &BuildDirs,
    destination: &BuildDirs,
    reuse_workspace: bool,
    summary: &mut Summary,
) -> Result<Vec<Action>, Error> {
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
    let packages: BTreeSet<&String> = source
        .packages
        .iter()
        .chain(&destination.packages)
        .collect();
    let needles = path_needles(&source.build);
    let classification = layout::classify(&source.build, &mut Walker::new());
    let mut actions = Vec::new();
    for (key, paths) in classification.units {
        summary.source_units += 1;
        let name = key.name.replace('-', "_");
        let local = packages.contains(&name) || has_local_source(&paths, &needles);
        if local && !reuse_workspace {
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
        let unit = summary.units;
        summary.units += 1;
        summary.local_units += usize::from(local);
        summary.planned_bytes += paths.iter().map(|path| clone::tree_len(path)).sum::<u64>();
        actions.extend(
            paths
                .into_iter()
                .zip(targets)
                .map(|(source, destination)| Action {
                    source,
                    destination,
                    unit,
                    name: key.name.clone(),
                }),
        );
    }
    // Fingerprints go last so a unit only looks complete once its outputs exist.
    actions.sort_by_key(|action| {
        action
            .destination
            .components()
            .any(|part| part.as_os_str() == ".fingerprint")
    });
    Ok(actions)
}

/// Prepares the modification times in the destination so that Cargo's own check finds the
/// cloned units of the worktree's packages up to date exactly when their sources are.
///
/// Cargo decides whether a path package is fresh by comparing the modification times of its
/// source files with its build outputs. A file that is byte for byte identical to the same
/// file of the source worktree gets the source's modification time, so it is older than the
/// cloned outputs. Every other file, changed or new, is touched, so it is newer than the cloned
/// outputs and Cargo rebuilds what depends on it. Returns false when a changed file could not
/// be touched, in which case the units of the worktree must not be cloned.
fn sync_times(
    source_root: &Path,
    destination_root: &Path,
    dirs: &[PathBuf],
    skip: &[PathBuf],
    summary: &mut Summary,
) -> bool {
    let mut sync = Sync {
        source_root: canonical(source_root),
        destination_root: canonical(destination_root),
        skip: skip.iter().map(|path| canonical(path)).collect(),
        seen: BTreeSet::new(),
        now: SystemTime::now(),
        dated: 0,
        touched: 0,
        failed: false,
    };
    for dir in dirs {
        sync.directory(dir);
    }
    summary.dated_files += sync.dated;
    summary.touched_files += sync.touched;
    !sync.failed
}

struct Sync {
    source_root: PathBuf,
    destination_root: PathBuf,
    skip: Vec<PathBuf>,
    seen: BTreeSet<PathBuf>,
    now: SystemTime,
    dated: usize,
    touched: usize,
    failed: bool,
}

impl Sync {
    /// Handles one directory of the destination and returns whether it holds exactly what the
    /// same directory of the source worktree holds.
    fn directory(&mut self, dir: &Path) -> bool {
        let dir = canonical(dir);
        if !self.seen.insert(dir.clone()) {
            return false;
        }
        let Ok(relative) = dir.strip_prefix(&self.destination_root) else {
            return false;
        };
        let source_dir = self.source_root.join(relative);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return false;
        };
        let mut identical = source_dir.is_dir();
        let mut names = BTreeSet::new();
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                identical = false;
                continue;
            };
            if kind.is_dir() {
                if self.is_skipped(&name, &path) {
                    continue;
                }
                names.insert(name);
                identical &= self.directory(&path);
            } else if kind.is_file() {
                let counterpart = source_dir.join(&name);
                names.insert(name);
                identical &= self.file(&path, &counterpart);
            } else {
                names.insert(name);
                identical = false;
            }
        }
        if identical {
            let missing = std::fs::read_dir(&source_dir)
                .into_iter()
                .flat_map(|entries| entries.filter_map(Result::ok))
                .any(|entry| {
                    !names.contains(&entry.file_name())
                        && !self.is_skipped(&entry.file_name(), &entry.path())
                });
            identical = !missing;
        }
        let time = match std::fs::metadata(&source_dir).and_then(|meta| meta.modified()) {
            Ok(time) if identical => time,
            _ => self.now,
        };
        let _ = set_mtime(&dir, time);
        identical
    }

    fn file(&mut self, destination: &Path, source: &Path) -> bool {
        let same = files_equal(destination, source);
        let time = match std::fs::metadata(source).and_then(|meta| meta.modified()) {
            Ok(time) if same => time,
            _ => self.now,
        };
        if set_mtime(destination, time).is_err() {
            // A changed file that keeps an old time would look built, an identical one only
            // costs a rebuild.
            self.failed |= !same;
            return same;
        }
        if same {
            self.dated += 1;
        } else {
            self.touched += 1;
        }
        same
    }

    /// Build output, repository data and other repositories nested in the worktree are left alone.
    fn is_skipped(&self, name: &std::ffi::OsStr, path: &Path) -> bool {
        name == ".git"
            || name == "target"
            || self.skip.iter().any(|skip| canonical(path) == *skip)
            || (path.join(".git").exists() && canonical(path) != self.destination_root)
    }
}

/// Whether both paths are regular files with the same content.
fn files_equal(first: &Path, second: &Path) -> bool {
    let (Ok(a), Ok(b)) = (std::fs::metadata(first), std::fs::metadata(second)) else {
        return false;
    };
    if !a.is_file() || !b.is_file() || a.len() != b.len() {
        return false;
    }
    let (Ok(mut a), Ok(mut b)) = (std::fs::File::open(first), std::fs::File::open(second)) else {
        return false;
    };
    let (mut left, mut right) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let (Ok(read_left), Ok(read_right)) = (a.read(&mut left), b.read(&mut right)) else {
            return false;
        };
        if read_left != read_right {
            // A short read on one side only, compare what both can deliver by retrying whole.
            return files_equal_slow(first, second);
        }
        if read_left == 0 {
            return true;
        }
        if left[..read_left] != right[..read_right] {
            return false;
        }
    }
}

fn files_equal_slow(first: &Path, second: &Path) -> bool {
    matches!((std::fs::read(first), std::fs::read(second)), (Ok(a), Ok(b)) if a == b)
}

/// Sets the modification time of a file or directory without following symlinks.
#[cfg(unix)]
fn set_mtime(path: &Path, time: SystemTime) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let since_epoch = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(std::io::Error::other)?;
    let modified = libc::timespec {
        tv_sec: since_epoch.as_secs() as libc::time_t,
        tv_nsec: since_epoch.subsec_nanos() as _,
    };
    let keep = libc::timespec {
        tv_sec: 0,
        tv_nsec: libc::UTIME_OMIT as _,
    };
    let times = [keep, modified];
    let path =
        std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    // SAFETY: `path` is a NUL terminated string and `times` holds the two timespecs the call reads.
    let status = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn set_mtime(path: &Path, time: SystemTime) -> std::io::Result<()> {
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    file.set_modified(time)
}

/// Whether a unit is built from sources that may differ between worktrees. Cargo checks the
/// files of path, directory and git sources by modification time, and such a unit hashes the
/// same in every worktree. A unit is cloned only when every source it names is an absolute
/// path inside a registry or git checkout, which are the same files for every worktree, or a
/// file that a build script generated in the build directory being cloned.
fn has_local_source(paths: &[PathBuf], build_dirs: &[Vec<u8>]) -> bool {
    let checks_by_time = paths
        .iter()
        .flat_map(|path| [path.join("fingerprint"), path.clone()])
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|entries| entries.filter_map(Result::ok))
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
        .any(|text| text.contains("CheckDepInfo"));
    if !checks_by_time {
        return false;
    }
    let sources: Vec<PathBuf> = paths
        .iter()
        .flat_map(|path| dep_info_files(path))
        .flat_map(|file| layout::dep_info_entries(&file))
        .collect();
    let generated = |source: &Path| {
        let text = source.to_string_lossy();
        build_dirs
            .iter()
            .any(|dir| text.as_bytes().starts_with(dir.as_slice()))
    };
    sources.is_empty()
        || sources.iter().any(|source| {
            !source.is_absolute() || !(layout::is_external_source(source) || generated(source))
        })
}

/// The dep-info files of one path of a unit: the file itself in the legacy `deps` directory,
/// or the files directly in a directory (the legacy build script directory) or in its `out`
/// directory (layout v2).
fn dep_info_files(path: &Path) -> Vec<PathBuf> {
    let is_dep_info = |candidate: &Path| candidate.extension().is_some_and(|ext| ext == "d");
    if path.is_file() {
        return if is_dep_info(path) {
            vec![path.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    [path.to_path_buf(), path.join("out")]
        .iter()
        .flat_map(|dir| std::fs::read_dir(dir).into_iter())
        .flat_map(|entries| entries.filter_map(Result::ok))
        .map(|entry| entry.path())
        .filter(|candidate| candidate.is_file() && is_dep_info(candidate))
        .collect()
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
const ARTIFACT_EXTENSIONS: [&str; 9] =
    ["rlib", "rmeta", "o", "a", "so", "dylib", "dll", "lib", "d"];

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
        || paths
            .iter()
            .any(|path| bakes_path_into_build(path, needles))
}

/// Whether the recorded output of a build script sets an environment variable of the compiled
/// crate to a value that contains the source path. Cargo rewrites link search paths when a
/// build directory moves but keeps these values. A path to a generated Rust file is accepted,
/// because the compiler reads such a file while compiling and the program never uses the path.
fn bakes_path_into_build(unit: &Path, needles: &[Vec<u8>]) -> bool {
    let mentions = |bytes: &[u8]| {
        needles.iter().any(|needle| {
            bytes
                .windows(needle.len())
                .any(|window| window == needle.as_slice())
        })
    };
    [unit.join("run").join("stdout"), unit.join("output")]
        .iter()
        .filter_map(|file| std::fs::read(file).ok())
        .any(|content| {
            content.split(|byte| *byte == b'\n').any(|line| {
                let rest = line
                    .strip_prefix(b"cargo:")
                    .map(|rest| rest.strip_prefix(b":").unwrap_or(rest));
                let Some(assignment) = rest.and_then(|rest| rest.strip_prefix(b"rustc-env="))
                else {
                    return false;
                };
                let value = assignment
                    .splitn(2, |byte| *byte == b'=')
                    .nth(1)
                    .unwrap_or(&[]);
                mentions(value) && !value.ends_with(b".rs")
            })
        })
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
        if needles.iter().any(|needle| {
            content
                .windows(needle.len())
                .any(|window| window == needle.as_slice())
        }) {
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
    make_writable(path);
    let _ = std::fs::remove_dir_all(path).or_else(|_| std::fs::remove_file(path));
}

/// Gives the owner write access to directories below `path` so they can be removed.
#[cfg(unix)]
fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let mut permissions = meta.permissions();
    permissions.set_mode(permissions.mode() | 0o700);
    let _ = std::fs::set_permissions(path, permissions);
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.filter_map(Result::ok) {
            make_writable(&entry.path());
        }
    }
}

#[cfg(not(unix))]
fn make_writable(_path: &Path) {}

/// Clones every planned path to a temporary name and renames it into place, so an interrupted
/// run never leaves a truncated file under a name Cargo trusts. A unit that fails is skipped
/// and reported, the others still go through.
fn execute(actions: &[Action], destination: &Path, summary: &mut Summary) {
    remove_partials(destination, 0);
    let mut failed: BTreeSet<usize> = BTreeSet::new();
    for action in actions {
        if failed.contains(&action.unit) {
            continue;
        }
        let partial = partial_path(&action.destination);
        if let Err(err) = clone_into_place(action, &partial, &mut summary.stats) {
            remove_any(&partial);
            failed.insert(action.unit);
            summary.failed.push((action.name.clone(), err.to_string()));
        }
    }
    summary.units -= failed.len();
}

/// Removes temporary names that an interrupted run left below `dir`.
fn remove_partials(dir: &Path, depth: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if entry
            .file_name()
            .to_string_lossy()
            .ends_with(PARTIAL_SUFFIX)
        {
            remove_any(&path);
        } else if depth < 5 && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_partials(&path, depth + 1);
        }
    }
}

fn clone_into_place(
    action: &Action,
    partial: &Path,
    stats: &mut clone::Stats,
) -> std::io::Result<()> {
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

    use std::time::{Duration, SystemTime};

    use super::{Summary, execute, matching_worktree, plan, set_mtime, sync_times};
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
            packages: packages
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<BTreeSet<_>>(),
        }
    }

    #[test]
    fn clones_dependencies_and_leaves_out_workspace_packages() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        write(
            &source,
            &format!("debug/build/serde/{HASH}/out/libserde.rlib"),
            4_000,
        );
        write(
            &source,
            &format!("debug/build/my-app/{HASH}/out/libmy_app.rlib"),
            4_000,
        );
        write(
            &source,
            &format!("debug/.fingerprint/syn-{HASH}/lib-syn"),
            100,
        );
        write(&source, &format!("debug/deps/libsyn-{HASH}.rlib"), 3_000);
        write(
            &source,
            &format!("debug/deps/libmy_app-{OTHER_HASH}.rlib"),
            3_000,
        );
        write(
            &source,
            &format!("debug/.fingerprint/my-app-{OTHER_HASH}/lib-my_app"),
            100,
        );
        write(&source, "debug/my-app", 5_000);
        write(&source, "debug/incremental/my_app-1/data", 9_000);

        let mut summary = Summary::default();
        let actions = plan(
            &dirs(&source, &["my_app"]),
            &dirs(&destination, &[]),
            false,
            &mut summary,
        )
        .unwrap();
        execute(&actions, &destination, &mut summary);

        assert_eq!(summary.units, 2);
        assert_eq!(summary.local_packages.len(), 1);
        assert!(summary.local_packages.contains("my-app"));
        assert!(
            destination
                .join(format!("debug/build/serde/{HASH}/out/libserde.rlib"))
                .is_file()
        );
        assert!(
            destination
                .join(format!("debug/deps/libsyn-{HASH}.rlib"))
                .is_file()
        );
        assert!(
            destination
                .join(format!("debug/.fingerprint/syn-{HASH}/lib-syn"))
                .is_file()
        );
        assert!(
            !destination
                .join(format!("debug/build/my-app/{HASH}"))
                .exists()
        );
        assert!(
            !destination
                .join(format!("debug/deps/libmy_app-{OTHER_HASH}.rlib"))
                .exists()
        );
        assert!(!destination.join("debug/my-app").exists());
        assert!(!destination.join("debug/incremental").exists());
        assert_eq!(summary.stats.total(), 4_000 + 100 + 3_000);
    }

    #[test]
    fn leaves_out_units_whose_output_names_the_source_directory() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        write(
            &source,
            &format!("debug/build/plain/{HASH}/out/generated.rs"),
            100,
        );
        let cache = source.join(format!(
            "debug/build/cmake-lib/{HASH}/out/build/CMakeCache.txt"
        ));
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        fs::write(
            &cache,
            format!(
                "CMAKE_CACHEFILE_DIR:INTERNAL={}/out/build\n",
                source.display()
            ),
        )
        .unwrap();

        let mut summary = Summary::default();
        let actions = plan(
            &dirs(&source, &[]),
            &dirs(&destination, &[]),
            false,
            &mut summary,
        )
        .unwrap();
        execute(&actions, &destination, &mut summary);

        assert_eq!(summary.units, 1);
        assert_eq!(summary.path_dependent, 1);
        assert_eq!(summary.source_units, 2);
        assert!(
            destination
                .join(format!("debug/build/plain/{HASH}"))
                .is_dir()
        );
        assert!(
            !destination
                .join(format!("debug/build/cmake-lib/{HASH}"))
                .exists()
        );
    }

    #[test]
    fn writes_fingerprints_last_and_leaves_no_temporary_names_behind() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        write(
            &source,
            &format!("debug/.fingerprint/syn-{HASH}/lib-syn"),
            100,
        );
        write(&source, &format!("debug/deps/libsyn-{HASH}.rlib"), 3_000);
        write(&source, &format!("debug/deps/syn-{HASH}.d"), 100);

        let mut summary = Summary::default();
        let actions = plan(
            &dirs(&source, &[]),
            &dirs(&destination, &[]),
            false,
            &mut summary,
        )
        .unwrap();

        let last = actions.last().unwrap();
        assert!(last.destination.to_string_lossy().contains(".fingerprint"));
        assert_eq!(actions.len(), 3);

        execute(&actions, &destination, &mut summary);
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
        write(
            &destination,
            &format!("debug/build/serde/{HASH}/out/local"),
            7,
        );

        let mut summary = Summary::default();
        let actions = plan(
            &dirs(&source, &[]),
            &dirs(&destination, &[]),
            false,
            &mut summary,
        )
        .unwrap();
        execute(&actions, &destination, &mut summary);

        assert_eq!(summary.units, 1);
        assert_eq!(summary.present, 1);
        assert!(
            destination
                .join(format!("debug/build/serde/{HASH}/out/local"))
                .is_file()
        );
        assert!(
            !destination
                .join(format!("debug/build/serde/{HASH}/out/a"))
                .exists()
        );
        assert!(
            destination
                .join(format!("debug/build/rand/{HASH}/out/b"))
                .is_file()
        );
    }

    #[test]
    fn refuses_a_shared_or_missing_build_directory() {
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared");
        fs::create_dir(&shared).unwrap();
        let err = plan(
            &dirs(&shared, &[]),
            &dirs(&shared, &[]),
            false,
            &mut Summary::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("same build directory"), "{err}");

        let missing = temp.path().join("missing");
        let err = plan(
            &dirs(&missing, &[]),
            &dirs(&shared, &[]),
            false,
            &mut Summary::default(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("build the source worktree first"),
            "{err}"
        );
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

    #[test]
    fn leaves_out_units_whose_fingerprint_checks_sources_by_modification_time() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        write(
            &source,
            &format!("debug/build/helper/{HASH}/out/libhelper.rlib"),
            1_000,
        );
        write(
            &source,
            &format!("debug/build/helper/{HASH}/fingerprint/lib-helper.json"),
            0,
        );
        fs::write(
            source.join(format!(
                "debug/build/helper/{HASH}/fingerprint/lib-helper.json"
            )),
            r#"{"local":[{"CheckDepInfo":{"dep_info":"x.d","fingerprint":"mtime"}}]}"#,
        )
        .unwrap();
        write(
            &source,
            &format!("debug/build/serde/{OTHER_HASH}/out/libserde.rlib"),
            1_000,
        );
        fs::create_dir_all(source.join(format!("debug/build/serde/{OTHER_HASH}/fingerprint")))
            .unwrap();
        fs::write(
            source.join(format!(
                "debug/build/serde/{OTHER_HASH}/fingerprint/lib-serde.json"
            )),
            r#"{"local":[{"Precalculated":"1.0.0"}]}"#,
        )
        .unwrap();

        let mut summary = Summary::default();
        let actions = plan(
            &dirs(&source, &[]),
            &dirs(&destination, &[]),
            false,
            &mut summary,
        )
        .unwrap();
        execute(&actions, &destination, &mut summary);

        assert_eq!(summary.units, 1);
        assert!(summary.local_packages.contains("helper"));
        assert!(
            destination
                .join(format!("debug/build/serde/{OTHER_HASH}"))
                .is_dir()
        );
        assert!(
            !destination
                .join(format!("debug/build/helper/{HASH}"))
                .exists()
        );
    }

    #[test]
    fn clones_legacy_build_script_units_whose_sources_are_in_the_registry() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let registry = temp
            .path()
            .join(".cargo/registry/src/index/serde-1.0.0/build.rs");
        write(
            &source,
            &format!("debug/build/serde-{HASH}/build_script_build-{HASH}"),
            2_000,
        );
        fs::write(
            source.join(format!(
                "debug/build/serde-{HASH}/build_script_build-{HASH}.d"
            )),
            format!("build_script_build-{HASH}: {}\n", registry.display()),
        )
        .unwrap();
        let fingerprint = source.join(format!("debug/.fingerprint/serde-{HASH}"));
        fs::create_dir_all(&fingerprint).unwrap();
        fs::write(
            fingerprint.join("build-script-build-script-build.json"),
            r#"{"local":[{"CheckDepInfo":{"dep_info":"x","checksum":false}}]}"#,
        )
        .unwrap();

        let mut summary = Summary::default();
        let actions = plan(
            &dirs(&source, &[]),
            &dirs(&destination, &[]),
            false,
            &mut summary,
        )
        .unwrap();

        assert_eq!(summary.units, 1, "{:?}", summary.local_packages);
        assert!(summary.local_packages.is_empty());
        assert!(!actions.is_empty());
    }

    #[test]
    fn clones_units_that_include_files_generated_in_the_build_directory() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let registry = temp
            .path()
            .join(".cargo/registry/src/index/serde_core-1.0.0/src/lib.rs");
        let generated = source.join(format!(
            "debug/build/serde_core-{OTHER_HASH}/out/private.rs"
        ));
        write(
            &source,
            &format!("debug/deps/libserde_core-{HASH}.rlib"),
            2_000,
        );
        fs::write(
            source.join(format!("debug/deps/serde_core-{HASH}.d")),
            format!(
                "serde_core-{HASH}: {} {}\n",
                registry.display(),
                generated.display()
            ),
        )
        .unwrap();
        let fingerprint = source.join(format!("debug/.fingerprint/serde_core-{HASH}"));
        fs::create_dir_all(&fingerprint).unwrap();
        fs::write(
            fingerprint.join("lib-serde_core.json"),
            r#"{"local":[{"CheckDepInfo":{"dep_info":"x","checksum":false}}]}"#,
        )
        .unwrap();

        let mut summary = Summary::default();
        plan(
            &dirs(&source, &[]),
            &dirs(&destination, &[]),
            false,
            &mut summary,
        )
        .unwrap();

        assert_eq!(summary.units, 1, "{:?}", summary.local_packages);
        assert!(summary.local_packages.is_empty());
    }

    #[test]
    fn leaves_out_builds_that_bake_the_source_path_into_the_compiled_crate() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let baked = source.join(format!("debug/build/baked/{HASH}"));
        fs::create_dir_all(baked.join("run")).unwrap();
        fs::write(
            baked.join("run/stdout"),
            format!(
                "cargo:rustc-env=GEN_DIR={}/debug/build/baked/out\n",
                source.display()
            ),
        )
        .unwrap();
        let linked = source.join(format!("debug/build/linked/{OTHER_HASH}"));
        fs::create_dir_all(linked.join("run")).unwrap();
        fs::write(
            linked.join("run/stdout"),
            format!(
                "cargo:rustc-link-search=native={}/debug/build/linked/out\n",
                source.display()
            ),
        )
        .unwrap();

        let mut summary = Summary::default();
        let actions = plan(
            &dirs(&source, &[]),
            &dirs(&destination, &[]),
            false,
            &mut summary,
        )
        .unwrap();

        assert_eq!(summary.path_dependent, 1);
        assert_eq!(summary.units, 1);
        assert!(actions.iter().all(|action| action.name == "linked"));
    }

    #[test]
    fn accepts_a_generated_rust_file_in_a_baked_path() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let generated = source.join(format!("debug/build/gen/{HASH}"));
        fs::create_dir_all(generated.join("run")).unwrap();
        fs::write(
            generated.join("run/stdout"),
            format!(
                "cargo:rustc-env=GEN_PATH={}/out/table.rs\n",
                source.display()
            ),
        )
        .unwrap();
        let directory = source.join(format!("debug/build/dir/{OTHER_HASH}"));
        fs::create_dir_all(directory.join("run")).unwrap();
        fs::write(
            directory.join("run/stdout"),
            format!("cargo:rustc-env=GEN_DIR={}/out\n", source.display()),
        )
        .unwrap();

        let mut summary = Summary::default();
        let actions = plan(
            &dirs(&source, &[]),
            &dirs(&destination, &[]),
            false,
            &mut summary,
        )
        .unwrap();

        assert_eq!(summary.path_dependent, 1);
        assert!(actions.iter().all(|action| action.name == "gen"));
    }

    #[test]
    fn removes_temporary_names_left_by_an_interrupted_run() {
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("destination");
        write(
            &destination,
            &format!("debug/build/clap/{HASH}.descale-partial/out/x"),
            100,
        );
        write(
            &destination,
            "debug/deps/libx-0123456789abcdef.rlib.descale-partial",
            100,
        );
        write(
            &destination,
            &format!("debug/build/clap/{OTHER_HASH}/out/keep"),
            100,
        );

        execute(&[], &destination, &mut Summary::default());

        assert!(
            !destination
                .join(format!("debug/build/clap/{HASH}.descale-partial"))
                .exists()
        );
        assert!(
            !destination
                .join("debug/deps/libx-0123456789abcdef.rlib.descale-partial")
                .exists()
        );
        assert!(
            destination
                .join(format!("debug/build/clap/{OTHER_HASH}/out/keep"))
                .is_file()
        );
    }

    #[test]
    fn clones_units_of_the_worktree_when_asked() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        write(
            &source,
            &format!("debug/build/serde/{HASH}/out/libserde.rlib"),
            4_000,
        );
        write(
            &source,
            &format!("debug/build/my-app/{HASH}/out/libmy_app.rlib"),
            4_000,
        );

        let mut summary = Summary::default();
        let actions = plan(
            &dirs(&source, &["my_app"]),
            &dirs(&destination, &[]),
            true,
            &mut summary,
        )
        .unwrap();
        execute(&actions, &destination, &mut summary);

        assert_eq!(summary.units, 2);
        assert_eq!(summary.local_units, 1);
        assert!(summary.local_packages.is_empty());
        assert!(
            destination
                .join(format!("debug/build/my-app/{HASH}"))
                .is_dir()
        );
    }

    #[test]
    fn dates_identical_files_like_the_source_and_touches_the_others() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        for (root, changed) in [(&source, "old text"), (&destination, "new text")] {
            write(root, "pkg/src/same.rs", 50);
            fs::write(root.join("pkg/src/changed.rs"), changed).unwrap();
            write(root, "pkg/target/debug/artifact", 50);
        }
        write(&destination, "pkg/src/new.rs", 10);
        for name in ["pkg/src/same.rs", "pkg/src/changed.rs"] {
            set_mtime(&source.join(name), old).unwrap();
        }
        set_mtime(&destination.join("pkg/target/debug/artifact"), old).unwrap();

        let mut summary = Summary::default();
        let fine = sync_times(
            &source,
            &destination,
            &[destination.join("pkg")],
            &[],
            &mut summary,
        );

        assert!(fine);
        let modified = |name: &str| {
            fs::metadata(destination.join(name))
                .unwrap()
                .modified()
                .unwrap()
        };
        assert_eq!(modified("pkg/src/same.rs"), old);
        assert!(modified("pkg/src/changed.rs") > old + Duration::from_secs(1_000_000));
        assert!(modified("pkg/src/new.rs") > old + Duration::from_secs(1_000_000));
        assert_eq!(modified("pkg/target/debug/artifact"), old);
        assert_eq!((summary.dated_files, summary.touched_files), (1, 2));
    }
}
