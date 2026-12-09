//! The `descale cache sweep` command.
//!
//! The sweep removes three kinds of data from the build directories of every worktree:
//! incremental compilation data nobody touched for a while, compiled third party crates whose
//! version no worktree resolves to any more, and build directories of removed worktrees.
//! The Cargo locks of a profile directory are held while anything inside it is removed.

mod incremental;
pub(crate) mod lock;
mod output;
mod remove;
mod versions;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead as _, IsTerminal as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime};

use crate::cargo_dirs::{self, BuildDirs, Packages};
use crate::context::{Context, Outcome};
use crate::disk::Walker;
use crate::error::Error;
use crate::layout::{self, UnitKey};
use crate::orphans::{self, Certainty, lenient_canonical};
use crate::render::Skipped;
use crate::worktree::{self, Worktree};

use self::incremental::Finding;
use self::versions::UnitFacts;

/// Number of worktrees whose `cargo metadata` processes run at the same time.
const METADATA_PARALLELISM: usize = 8;

const SECONDS_PER_DAY: u64 = 86_400;

/// Options of `descale cache sweep`.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub dry_run: bool,
    pub yes: bool,
    /// Incremental data whose newest file is older than this many days is stale.
    pub max_age: u64,
    /// Also remove leftover build directories with [`Certainty::SourcesGone`].
    pub include_unmatched: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Category {
    Incremental,
    Obsolete,
    Leftover,
}

impl Category {
    pub const ALL: [Category; 3] = [Category::Incremental, Category::Obsolete, Category::Leftover];
}

#[derive(Debug, Clone)]
pub enum Detail {
    /// A crate directory of incremental data whose newest file is `days` old.
    Stale { krate: String, days: u64 },
    /// A session directory with a newer finalized session next to it.
    Superseded { krate: String },
    /// A compiled unit of a package version that no worktree uses.
    Obsolete { krate: String, version: String, profile: String },
    /// The build directory of a worktree that no longer exists.
    Leftover { source: PathBuf, certainty: Certainty },
}

/// Something the sweep removes or would remove.
#[derive(Debug, Clone)]
pub struct Item {
    pub category: Category,
    pub detail: Detail,
    /// Paths removed in this order. The first one names the item.
    pub paths: Vec<PathBuf>,
    /// Files removed after all `paths` are gone.
    pub trailing: Vec<PathBuf>,
    /// Lock files of rustc sessions held while removing.
    pub session_locks: Vec<PathBuf>,
    /// Allocated bytes, without blocks that data which stays also uses.
    pub bytes: u64,
    /// Removed by a run that is not a dry run.
    pub selected: bool,
    pub removed: bool,
    pub error: Option<String>,
    /// Worktree whose build directory holds the item.
    pub worktree: Option<PathBuf>,
    /// Canonical directory that every path must lie inside.
    pub root: PathBuf,
    /// Profile directories whose Cargo locks are held while removing.
    pub profiles: Vec<PathBuf>,
}

/// Everything a sweep found and did.
#[derive(Debug, Default)]
pub struct Sweep {
    pub dry_run: bool,
    pub max_age: u64,
    pub include_unmatched: bool,
    pub worktrees: usize,
    pub items: Vec<Item>,
    /// Why obsolete dependency builds were not looked for at all.
    pub obsolete_disabled: Vec<String>,
    /// Build directories in which obsolete dependency builds were not looked for.
    pub obsolete_skipped: Vec<(PathBuf, String)>,
    /// Units of third party packages kept because their version could not be read.
    pub unknown_versions: usize,
    /// Directories left alone because they are in use or cannot be locked.
    pub locked: Vec<(PathBuf, String)>,
    pub skipped: Vec<Skipped>,
    pub unreadable: u64,
    /// The answer to the confirmation question, absent when no question was asked.
    pub confirmed: Option<bool>,
}

impl Sweep {
    pub fn selected(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|item| item.selected)
    }

    pub fn selected_bytes(&self) -> u64 {
        self.selected().map(|item| item.bytes).sum()
    }

    pub fn removed(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|item| item.removed)
    }
}

/// Sweeps the build directories of every worktree of the repository that contains the
/// current directory.
pub fn run(ctx: &Context, options: &Options) -> Result<Outcome, Error> {
    let mut sweep = plan(&ctx.dir, options)?;
    let home = crate::report::home_directory();
    let count = sweep.selected().count();

    if !ctx.json {
        crate::ui::print(&output::plan_text(&sweep, home.as_deref(), true))?;
    }
    if !options.dry_run && count > 0 {
        let proceed = if options.yes {
            true
        } else {
            if ctx.json {
                eprint!("{}", output::plan_text(&sweep, home.as_deref(), false));
            }
            let answer = confirm(count, sweep.selected_bytes())?;
            sweep.confirmed = Some(answer);
            answer
        };
        if proceed {
            execute(&mut sweep);
        }
    }

    let text = if ctx.json {
        output::json(&sweep)
    } else {
        output::final_text(&sweep, home.as_deref(), true)
    };
    crate::ui::print(&text)?;
    Ok(if sweep.items.is_empty() {
        Outcome::Clean
    } else {
        Outcome::Findings
    })
}

/// Asks on the terminal whether to remove `count` items.
fn confirm(count: usize, bytes: u64) -> Result<bool, Error> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(Error::Sweep(
            "standard input is not a terminal, pass --yes to remove the listed items or --dry-run to only list them"
                .to_owned(),
        ));
    }
    let noun = if count == 1 { "item" } else { "items" };
    eprint!("Remove {count} {noun} ({})? [y/N] ", crate::ui::format_bytes(bytes));
    let _ = io::stderr().flush();
    let mut answer = String::new();
    stdin.lock().read_line(&mut answer).map_err(|source| Error::Io {
        context: "failed to read the answer".to_owned(),
        source,
    })?;
    Ok(matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

/// A worktree that exists, with what Cargo said about it.
struct Live<'a> {
    worktree: &'a Worktree,
    dirs: Result<BuildDirs, String>,
    packages: Result<Packages, String>,
}

/// A build directory to sweep.
struct Scanned {
    /// The directory that is walked. Every planned path starts with it.
    path: PathBuf,
    canonical: PathBuf,
    worktree: PathBuf,
}

/// Finds everything to remove without removing anything.
fn plan(dir: &Path, options: &Options) -> Result<Sweep, Error> {
    let worktrees: Vec<Worktree> = worktree::list(dir)?
        .into_iter()
        .filter(|worktree| !worktree.bare)
        .collect();
    let mut sweep = Sweep {
        dry_run: options.dry_run,
        max_age: options.max_age,
        include_unmatched: options.include_unmatched,
        ..Sweep::default()
    };

    for worktree in worktrees.iter().filter(|w| w.locked && !w.path.is_dir()) {
        sweep.obsolete_disabled.push(format!(
            "the locked worktree {} is not available",
            worktree.path.display()
        ));
    }
    let present: Vec<&Worktree> = worktrees.iter().filter(|w| w.path.is_dir()).collect();
    let live = resolve_all(&present);
    let mut configured = Vec::new();
    let mut scanned: Vec<Scanned> = Vec::new();
    for entry in &live {
        if let Err(reason) = &entry.packages {
            sweep.obsolete_disabled.push(format!(
                "the dependency graph of {} cannot be read: {reason}",
                entry.worktree.path.display()
            ));
        }
        match &entry.dirs {
            Ok(dirs) => {
                configured.push(dirs.build.clone());
                configured.push(dirs.target.clone());
                for path in [&dirs.build, &dirs.target] {
                    if let Ok(canonical) = path.canonicalize() {
                        scanned.push(Scanned {
                            path: canonical.clone(),
                            canonical,
                            worktree: entry.worktree.path.clone(),
                        });
                    }
                }
            }
            Err(reason) => sweep.skipped.push(Skipped {
                path: entry.worktree.path.clone(),
                reason: reason.clone(),
            }),
        }
    }
    sweep.worktrees = live.iter().filter(|entry| entry.dirs.is_ok()).count();

    // A directory inside another scanned directory is swept as part of the outer one.
    scanned.sort_by_key(|dir| dir.canonical.components().count());
    let mut distinct: Vec<Scanned> = Vec::new();
    for dir in scanned {
        if !distinct.iter().any(|kept| dir.canonical.starts_with(&kept.canonical)) {
            distinct.push(dir);
        }
    }

    let graph = sweep
        .obsolete_disabled
        .is_empty()
        .then(|| Graph::new(&worktrees, &live, &configured));
    let cutoff = SystemTime::now().checked_sub(Duration::from_secs(
        options.max_age.saturating_mul(SECONDS_PER_DAY),
    ));
    let mut walker = Walker::new();
    let mut swept = Vec::new();
    for dir in distinct {
        if !layout::looks_like_build_dir(&dir.canonical) {
            sweep.skipped.push(Skipped {
                path: dir.path.clone(),
                reason: "not recognizably a Cargo build directory".to_owned(),
            });
            continue;
        }
        plan_directory(&dir, graph.as_ref(), cutoff, &mut walker, &mut sweep);
        swept.push(dir);
    }

    measure(&swept, &mut sweep.items, &mut walker);

    for orphan in orphans::find(&worktrees, &configured, &mut walker) {
        let profiles = layout::profile_roots(&orphan.path);
        if let Err(busy) = lock::lock_existing(&profiles) {
            sweep.locked.push((orphan.path.clone(), busy.reason()));
            continue;
        }
        let Some(root) = orphan.path.parent().and_then(|parent| parent.canonicalize().ok()) else {
            continue;
        };
        sweep.items.push(Item {
            category: Category::Leftover,
            selected: orphan.certainty == Certainty::Removed || options.include_unmatched,
            detail: Detail::Leftover {
                source: orphan.source,
                certainty: orphan.certainty,
            },
            paths: vec![orphan.path],
            trailing: Vec::new(),
            session_locks: Vec::new(),
            bytes: orphan.bytes,
            removed: false,
            error: None,
            worktree: None,
            root,
            profiles,
        });
    }
    sweep.unreadable = walker.unreadable();
    Ok(sweep)
}

/// The resolved dependency graphs of all worktrees together.
struct Graph {
    live: BTreeSet<(String, String)>,
    workspace: BTreeSet<String>,
    /// Canonical worktree directories, including those of removed worktrees.
    worktrees: Vec<PathBuf>,
    /// Canonical directories whose files belong to this repository: worktrees, path
    /// dependencies and the configured build directories.
    known_roots: Vec<PathBuf>,
}

impl Graph {
    fn new(worktrees: &[Worktree], live: &[Live<'_>], configured: &[PathBuf]) -> Self {
        let worktrees: Vec<PathBuf> = worktrees.iter().map(|w| lenient_canonical(&w.path)).collect();
        let mut graph = Graph {
            live: BTreeSet::new(),
            workspace: BTreeSet::new(),
            known_roots: worktrees.clone(),
            worktrees,
        };
        graph
            .known_roots
            .extend(configured.iter().map(|dir| lenient_canonical(dir)));
        for packages in live.iter().filter_map(|entry| entry.packages.as_ref().ok()) {
            graph.live.extend(packages.live.iter().cloned());
            graph.workspace.extend(packages.workspace.iter().cloned());
            graph
                .known_roots
                .extend(packages.local_roots.iter().map(|dir| lenient_canonical(dir)));
        }
        graph
    }
}

/// Adds the stale incremental data and obsolete units of one build directory to the plan.
fn plan_directory(
    dir: &Scanned,
    graph: Option<&Graph>,
    cutoff: Option<SystemTime>,
    walker: &mut Walker,
    sweep: &mut Sweep,
) {
    let mut free_profiles = BTreeSet::new();
    for profile in layout::profile_roots(&dir.path) {
        match lock::lock_profile(&profile) {
            Ok(_) => {
                free_profiles.insert(profile);
            }
            Err(busy) => sweep.locked.push((profile, busy.reason())),
        }
    }
    let classification = layout::classify(&dir.path, walker);
    let item = |category, detail, paths: Vec<PathBuf>, profile: &Path| Item {
        category,
        detail,
        paths,
        trailing: Vec::new(),
        session_locks: Vec::new(),
        bytes: 0,
        selected: true,
        removed: false,
        error: None,
        worktree: Some(dir.worktree.clone()),
        root: dir.canonical.clone(),
        profiles: vec![profile.to_path_buf()],
    };

    let now = SystemTime::now();
    for incremental_dir in &classification.incremental {
        let Some(profile) = incremental_dir.parent() else {
            continue;
        };
        if !free_profiles.contains(profile) {
            continue;
        }
        for finding in incremental::inspect(incremental_dir, cutoff) {
            match finding {
                Finding::Stale {
                    dir: crate_dir,
                    newest,
                    locks,
                } => {
                    let age = now.duration_since(newest).unwrap_or_default();
                    let detail = Detail::Stale {
                        krate: crate_name(&crate_dir),
                        days: age.as_secs() / SECONDS_PER_DAY,
                    };
                    let mut entry = item(Category::Incremental, detail, vec![crate_dir], profile);
                    entry.session_locks = locks;
                    sweep.items.push(entry);
                }
                Finding::Superseded { dir: session, lock } => {
                    let krate = session.parent().map(crate_name).unwrap_or_default();
                    let detail = Detail::Superseded { krate };
                    let mut entry = item(Category::Incremental, detail, vec![session], profile);
                    entry.session_locks = vec![lock.clone()];
                    entry.trailing = vec![lock];
                    sweep.items.push(entry);
                }
            }
        }
    }

    let Some(graph) = graph else {
        return;
    };
    let mut profiles: BTreeMap<String, BTreeMap<UnitKey, (String, UnitFacts)>> = BTreeMap::new();
    for (key, paths) in &classification.units {
        if free_profiles.contains(&profile_dir(&dir.path, &key.profile)) {
            let facts = versions::read_unit(&key.hash, paths);
            profiles
                .entry(key.profile.clone())
                .or_default()
                .insert(key.clone(), (key.name.clone(), facts));
        }
    }
    if profiles.is_empty() {
        return;
    }
    if let Err(reason) = ownership(dir, graph, profiles.values().flat_map(BTreeMap::values)) {
        sweep.obsolete_skipped.push((dir.canonical.clone(), reason));
        return;
    }
    for (profile, units) in &profiles {
        let versions = versions::profile_versions(units);
        for key in units.keys() {
            let name = key.name.replace('-', "_");
            if graph.workspace.contains(&name) {
                continue;
            }
            let Some(version) = versions.get(key) else {
                sweep.unknown_versions += 1;
                continue;
            };
            if graph.live.contains(&(name, version.clone())) {
                continue;
            }
            let mut paths = classification.units.get(key).cloned().unwrap_or_default();
            // The fingerprint goes first, so an interrupted removal leaves a unit Cargo rebuilds.
            paths.sort_by_key(|path| !path.components().any(|part| part.as_os_str() == ".fingerprint"));
            let detail = Detail::Obsolete {
                krate: key.name.clone(),
                version: version.clone(),
                profile: profile.clone(),
            };
            let profile = profile_dir(&dir.path, profile);
            sweep.items.push(item(Category::Obsolete, detail, paths, &profile));
        }
    }
}

/// Checks that a build directory only holds builds of this repository.
///
/// The evidence are the absolute source paths in the dep-info files next to the final
/// artifacts and in those of the units. Cargo writes the sources of workspace members as
/// relative paths into unit dep-info files, so a directory outside every worktree needs final
/// artifacts or absolute unit sources that lead back to a worktree. Every local source must
/// belong to this repository.
fn ownership<'a>(
    dir: &Scanned,
    graph: &Graph,
    units: impl Iterator<Item = &'a (String, UnitFacts)>,
) -> Result<(), String> {
    let mut traced = graph.worktrees.iter().any(|worktree| dir.canonical.starts_with(worktree));
    let unit_sources = units
        .flat_map(|(_, facts)| facts.sources.iter())
        .filter(|source| source.is_absolute() && !is_external(source))
        .cloned();
    for source in layout::source_hints(&dir.path).into_iter().chain(unit_sources) {
        let source = lenient_canonical(&source);
        if source.starts_with(&dir.canonical) {
            continue;
        }
        if !graph.known_roots.iter().any(|root| source.starts_with(root)) {
            return Err(format!(
                "it also holds builds of {}, which belongs to no worktree",
                source.display()
            ));
        }
        traced = true;
    }
    if traced {
        Ok(())
    } else {
        Err("no build in it could be traced back to a worktree".to_owned())
    }
}

/// Whether a source path belongs to a registry, a git checkout or the Rust toolchain.
fn is_external(source: &Path) -> bool {
    source.components().any(|component| match component {
        Component::Normal(part) => matches!(part.to_str(), Some("registry" | "checkouts" | "rustlib")),
        _ => false,
    })
}

fn profile_dir(root: &Path, profile: &str) -> PathBuf {
    profile.split('/').fold(root.to_path_buf(), |path, part| path.join(part))
}

/// The crate name of an incremental directory named `<crate>-<id>`.
fn crate_name(dir: &Path) -> String {
    let name = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.rsplit_once('-') {
        Some((krate, _)) => krate.to_owned(),
        None => name,
    }
}

/// Measures the planned items. Everything that stays is measured first, so blocks an item
/// shares with data that stays, such as copy-on-write clones and hard links, are not counted
/// for the item.
fn measure(dirs: &[Scanned], items: &mut [Item], walker: &mut Walker) {
    let planned: BTreeSet<PathBuf> = items.iter().flat_map(|item| item.paths.iter().cloned()).collect();
    for dir in dirs {
        measure_except(walker, &dir.path, &planned);
    }
    for item in items {
        item.bytes = item.paths.iter().map(|path| walker.size(path)).sum();
    }
}

fn measure_except(walker: &mut Walker, dir: &Path, skip: &BTreeSet<PathBuf>) {
    walker.own(dir);
    for child in walker.children(dir) {
        if skip.contains(&child.path) {
            continue;
        }
        let holds_planned = skip
            .range(child.path.clone()..)
            .next()
            .is_some_and(|path| path.starts_with(&child.path));
        if child.is_dir && holds_planned {
            measure_except(walker, &child.path, skip);
        } else {
            walker.size(&child.path);
        }
    }
}

/// Removes the selected items. Items of the same profile directories are removed together
/// while the Cargo locks of those directories are held.
fn execute(sweep: &mut Sweep) {
    let mut groups: BTreeMap<(bool, Vec<PathBuf>), Vec<usize>> = BTreeMap::new();
    for (index, item) in sweep.items.iter().enumerate() {
        if item.selected {
            let leftover = item.category == Category::Leftover;
            groups.entry((leftover, item.profiles.clone())).or_default().push(index);
        }
    }
    for ((leftover, profiles), indices) in groups {
        let held = if leftover {
            lock::lock_existing(&profiles)
        } else {
            profiles
                .first()
                .map_or(Err(lock::Busy::NoLockFile), |profile| lock::lock_profile(profile))
        };
        let _held = match held {
            Ok(held) => held,
            Err(busy) => {
                let reason = busy.reason();
                for index in &indices {
                    sweep.items[*index].error = Some(format!("skipped, the directory is {reason}"));
                }
                if let Some(first) = profiles.first() {
                    sweep.locked.push((first.clone(), reason));
                }
                continue;
            }
        };
        for index in indices {
            let item = &mut sweep.items[index];
            match remove_item(item) {
                Ok(()) => item.removed = true,
                Err(message) => item.error = Some(message),
            }
        }
    }
}

/// Removes one item after checking once more that every path lies where it was planned.
fn remove_item(item: &Item) -> Result<(), String> {
    if item.category == Category::Leftover {
        let Some(path) = item.paths.first() else {
            return Ok(());
        };
        let direct_child = path
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .is_some_and(|parent| parent == item.root);
        if !direct_child || !layout::looks_like_build_dir(path) || path.join("Cargo.toml").exists() {
            return Err("no longer looks like a leftover Cargo build directory".to_owned());
        }
    } else if !layout::looks_like_build_dir(&item.root) {
        return Err("the build directory is no longer recognizable".to_owned());
    }
    for path in item.paths.iter().chain(&item.trailing) {
        if !remove::is_inside(path, &item.root) {
            return Err(format!("{} lies outside {}", path.display(), item.root.display()));
        }
    }
    let _sessions = lock::lock_all(&item.session_locks)
        .map_err(|busy| format!("skipped, a compiler session is {}", busy.reason()))?;
    for path in item.paths.iter().chain(&item.trailing) {
        remove::remove_tree(path).map_err(|err| format!("failed to remove {}: {err}", path.display()))?;
    }
    if item.category == Category::Obsolete {
        // A layout v2 unit lives in `build/<package>/<hash>`, an emptied package directory goes too.
        for parent in item.paths.iter().filter_map(|path| path.parent()) {
            if parent.parent().and_then(Path::file_name).is_some_and(|name| name == "build") {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
    Ok(())
}

/// Resolves the build directories and dependency graphs of all worktrees, a few at a time.
fn resolve_all<'a>(worktrees: &[&'a Worktree]) -> Vec<Live<'a>> {
    let mut results = Vec::with_capacity(worktrees.len());
    for batch in worktrees.chunks(METADATA_PARALLELISM) {
        thread::scope(|scope| {
            let handles: Vec<_> = batch
                .iter()
                .map(|worktree| {
                    scope.spawn(|| {
                        (
                            cargo_dirs::resolve(&worktree.path).map_err(message),
                            cargo_dirs::resolve_packages(&worktree.path).map_err(message),
                        )
                    })
                })
                .collect();
            for (worktree, handle) in batch.iter().zip(handles) {
                let internal = || "internal error while reading cargo metadata".to_owned();
                let (dirs, packages) = handle
                    .join()
                    .unwrap_or_else(|_| (Err(internal()), Err(internal())));
                results.push(Live {
                    worktree,
                    dirs,
                    packages,
                });
            }
        });
    }
    results
}

fn message(err: Error) -> String {
    match err {
        Error::Cargo(message) => message,
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests;
