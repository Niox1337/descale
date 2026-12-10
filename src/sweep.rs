//! The `descale cache sweep` command.
//!
//! The sweep removes three kinds of data from the build directories of every worktree:
//! incremental compilation data nobody touched for a while, compiled third party crates whose
//! version no worktree resolves to any more, and build directories of removed worktrees.
//! The Cargo locks of a profile directory are held while anything inside it is removed.
//! Whenever the files on disk do not prove that data is unused, the data is kept.

mod incremental;
pub(crate) mod lock;
mod output;
mod remove;
mod versions;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, BufRead as _, IsTerminal as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime};

use crate::cargo_dirs::{self, BuildDirs, Packages};
use crate::context::{Context, Outcome};
use crate::disk::Walker;
use crate::error::Error;
use crate::layout::{self, UnitKey};
use crate::neighbours;
use crate::orphans::{self, Certainty, lenient_canonical};
use crate::render::Skipped;
use crate::worktree::{self, Worktree};

use self::incremental::Finding;
use self::versions::UnitFacts;

/// Number of worktrees whose `cargo metadata` processes run at the same time.
const METADATA_PARALLELISM: usize = 8;

const SECONDS_PER_DAY: u64 = 86_400;

/// Directory levels below a build directory searched for symlinked profile directories.
const PROFILE_DEPTH: usize = 3;

/// Options of `descale cache sweep`.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub dry_run: bool,
    pub yes: bool,
    /// Data whose newest file is older than this many days is stale.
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
    pub const ALL: [Category; 3] = [
        Category::Incremental,
        Category::Obsolete,
        Category::Leftover,
    ];
}

#[derive(Debug, Clone)]
pub enum Detail {
    /// A crate directory of incremental data whose newest file is `days` old.
    Stale {
        krate: String,
        days: u64,
        profile: String,
    },
    /// A session directory with a newer finalized session next to it.
    Superseded { krate: String, profile: String },
    /// A compiled unit of a package version that no worktree uses.
    Obsolete {
        krate: String,
        version: String,
        profile: String,
    },
    /// The build directory of a worktree that no longer exists.
    Leftover {
        source: PathBuf,
        certainty: Certainty,
        /// Something in it changed within the maximum age, so it is kept.
        recent: bool,
    },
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
    /// Allocated bytes, without blocks that data staying in the build directories uses.
    pub bytes: u64,
    /// The file system reports blocks of the item as shared with some other file.
    pub shares_blocks: bool,
    /// Removed by a run that is not a dry run.
    pub selected: bool,
    pub removed: bool,
    /// Bytes of the item that were still on disk when it was removed.
    pub freed: u64,
    pub error: Option<String>,
    /// Worktree whose build directory holds the item.
    pub worktree: Option<PathBuf>,
    /// Canonical directory that every path must lie inside.
    pub root: PathBuf,
    /// Profile directories whose Cargo locks are held while removing.
    pub profiles: Vec<PathBuf>,
    /// For items chosen by age, the time their newest file must stay older than.
    pub cutoff: Option<SystemTime>,
}

/// Everything a sweep found and did.
#[derive(Debug, Default)]
pub struct Sweep {
    pub dry_run: bool,
    pub max_age: u64,
    pub include_unmatched: bool,
    /// Worktrees whose build directories were swept.
    pub worktrees: Vec<PathBuf>,
    /// Other Cargo workspaces, such as clones and nested workspaces, whose builds count as in
    /// use because they may share the build directories.
    pub other_workspaces: Vec<PathBuf>,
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
    /// Blocks shared through copy-on-write were seen, so less space may be freed than listed.
    pub sharing_seen: bool,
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

    /// The outcome for `--strict`: findings remain while something the sweep would remove is
    /// still on disk. Items it keeps on purpose, such as recently used build directories, are
    /// not findings.
    fn outcome(&self) -> Outcome {
        let remaining = if self.dry_run {
            self.selected().next().is_some()
        } else {
            self.selected().any(|item| !item.removed)
        };
        if remaining {
            Outcome::Findings
        } else {
            Outcome::Clean
        }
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
            let answer = confirm(&sweep)?;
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
    Ok(sweep.outcome())
}

/// Asks on the terminal whether to remove the selected items.
fn confirm(sweep: &Sweep) -> Result<bool, Error> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(Error::Sweep(
            "standard input is not a terminal, pass --yes to remove the listed items or --dry-run to only list them"
                .to_owned(),
        ));
    }
    eprint!("Remove {}? [y/N] ", output::selection_summary(sweep));
    let _ = io::stderr().flush();
    let mut answer = String::new();
    stdin
        .lock()
        .read_line(&mut answer)
        .map_err(|source| Error::Io {
            context: "failed to read the answer".to_owned(),
            source,
        })?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// A worktree that exists, with what Cargo said about it.
struct Live<'a> {
    worktree: &'a Worktree,
    dirs: Result<BuildDirs, String>,
    packages: Result<Packages, String>,
}

/// A build directory to sweep.
struct Scanned {
    /// The canonical directory. Every planned path starts with it.
    path: PathBuf,
    worktree: PathBuf,
    /// Target directories of the worktrees that use this directory as their separate build
    /// directory. The dep-info files next to their final artifacts describe what was built here.
    targets: Vec<PathBuf>,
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
    // A worktree moved with plain `mv` is still listed under its old path. It counts at the
    // place it is now, and nothing that belongs to it is treated as left behind.
    let moved = neighbours::find_moved(dir, &worktrees);
    let (known, moved_worktrees) = neighbours::relocate(&worktrees, &moved);
    for moved in &moved {
        sweep.skipped.push(Skipped {
            path: moved.old.clone(),
            reason: format!(
                "git lists it but the worktree was moved to {}, it counts there, run `git worktree repair {}` to tell git",
                moved.new.display(),
                moved.new.display()
            ),
        });
    }
    let present: Vec<&Worktree> = worktrees
        .iter()
        .filter(|w| w.path.is_dir())
        .chain(&moved_worktrees)
        .collect();
    let live = resolve_all(&present);
    let mut configured = Vec::new();
    let mut scanned: Vec<Scanned> = Vec::new();
    for entry in &live {
        let path = &entry.worktree.path;
        if let Err(reason) = &entry.dirs {
            sweep.skipped.push(Skipped {
                path: path.clone(),
                reason: reason.clone(),
            });
            if !path.join("Cargo.toml").exists()
                && !layout::looks_like_build_dir(&path.join("target"))
            {
                // A worktree without a manifest and without a build directory builds nothing.
                continue;
            }
        }
        if let Err(reason) = &entry.packages {
            sweep.obsolete_disabled.push(format!(
                "the dependency graph of {} cannot be read: {reason}",
                path.display()
            ));
        }
        let Ok(dirs) = &entry.dirs else {
            continue;
        };
        sweep.worktrees.push(path.clone());
        configured.push(dirs.build.clone());
        configured.push(dirs.target.clone());
        let target = dirs.target.canonicalize().ok();
        if let Ok(build) = dirs.build.canonicalize() {
            let separate = target
                .iter()
                .filter(|target| **target != build)
                .cloned()
                .collect();
            scanned.push(Scanned {
                path: build,
                worktree: path.clone(),
                targets: separate,
            });
        }
        if let Some(target) = target {
            scanned.push(Scanned {
                path: target,
                worktree: path.clone(),
                targets: Vec::new(),
            });
        }
    }

    // A directory inside another scanned directory is swept as part of the outer one.
    scanned.sort_by_key(|dir| dir.path.components().count());
    let mut distinct: Vec<Scanned> = Vec::new();
    for dir in scanned {
        match distinct
            .iter_mut()
            .find(|kept| dir.path.starts_with(&kept.path))
        {
            Some(kept) => kept.targets.extend(dir.targets),
            None => distinct.push(dir),
        }
    }

    let graph = sweep.obsolete_disabled.is_empty().then(|| {
        let present: Vec<PathBuf> = live
            .iter()
            .map(|entry| entry.worktree.path.clone())
            .collect();
        let outside = distinct.iter().any(|dir| {
            !present
                .iter()
                .any(|path| dir.path.starts_with(lenient_canonical(path)))
        });
        let others = neighbours::find_others(&known, &present, outside);
        let canonical: Vec<PathBuf> = present.iter().map(|path| lenient_canonical(path)).collect();
        sweep.other_workspaces = others
            .roots
            .iter()
            .filter(|root| !canonical.contains(root))
            .cloned()
            .collect();
        let mut graph = Graph::new(&live, &configured, &canonical, &others);
        // What was built where a worktree used to be belongs to the worktree where it is now.
        graph
            .other_roots
            .extend(moved.iter().map(|moved| lenient_canonical(&moved.old)));
        graph
    });
    let cutoff = SystemTime::now().checked_sub(Duration::from_secs(
        options.max_age.saturating_mul(SECONDS_PER_DAY),
    ));
    let mut walker = Walker::new();
    let mut swept = Vec::new();
    for dir in distinct {
        if !layout::looks_like_build_dir(&dir.path) {
            sweep.skipped.push(Skipped {
                path: dir.path.clone(),
                reason: "not recognizably a Cargo build directory".to_owned(),
            });
            continue;
        }
        for link in symlinked_profiles(&dir.path, 0) {
            sweep.skipped.push(Skipped {
                path: link,
                reason: "a symlinked profile directory, symlinks are never followed".to_owned(),
            });
        }
        plan_directory(&dir, graph.as_ref(), cutoff, &mut walker, &mut sweep);
        swept.push(dir);
    }

    measure(&swept, &mut sweep.items, &mut walker);

    for orphan in orphans::find(&known, &configured, &mut walker) {
        let profiles = layout::profile_roots(&orphan.path);
        if let Err(busy) = lock::lock_existing(&profiles) {
            sweep.locked.push((orphan.path.clone(), busy.reason()));
            continue;
        }
        let Some(root) = orphan
            .path
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
        else {
            continue;
        };
        let recent = !older_than(&orphan.path, cutoff);
        let allowed = orphan.certainty == Certainty::Removed || options.include_unmatched;
        sweep.items.push(Item {
            category: Category::Leftover,
            selected: allowed && !recent,
            detail: Detail::Leftover {
                source: orphan.source,
                certainty: orphan.certainty,
                recent,
            },
            paths: vec![orphan.path],
            trailing: Vec::new(),
            session_locks: Vec::new(),
            bytes: orphan.bytes,
            shares_blocks: false,
            removed: false,
            freed: 0,
            error: None,
            worktree: None,
            root,
            profiles,
            cutoff,
        });
    }
    sweep.unreadable = walker.unreadable();
    sweep.sharing_seen =
        walker.shared_repeats() > 0 || sweep.items.iter().any(|item| item.shares_blocks);
    Ok(sweep)
}

/// Whether the newest file below `path` is older than `cutoff`. Without a cutoff nothing is.
fn older_than(path: &Path, cutoff: Option<SystemTime>) -> bool {
    match (incremental::newest_modification(path), cutoff) {
        (Some(newest), Some(cutoff)) => newest < cutoff,
        _ => false,
    }
}

/// Symlinks below `dir` that lead to profile directories, which are never swept.
fn symlinked_profiles(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    let mut children: Vec<(PathBuf, fs::FileType)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| Some((entry.path(), entry.file_type().ok()?)))
        .collect();
    children.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, kind) in children {
        if kind.is_symlink() && layout::is_profile_dir(&path) {
            found.push(path);
        } else if kind.is_dir() && !layout::is_profile_dir(&path) && depth + 1 < PROFILE_DEPTH {
            found.extend(symlinked_profiles(&path, depth + 1));
        }
    }
    found
}

/// The resolved dependency graphs of all worktrees together.
struct Graph {
    /// (name, version) of every package that a graph or a `Cargo.lock` lists.
    live: BTreeSet<(String, String)>,
    /// Every package name that a graph or a `Cargo.lock` lists.
    names: BTreeSet<String>,
    workspace: BTreeSet<String>,
    /// Names of path packages, workspace members included.
    local: BTreeSet<String>,
    /// Canonical directories of path packages and workspace roots. A local source file
    /// belongs to the repository when the nearest directory above it with a `Cargo.toml` is
    /// one of them.
    package_roots: BTreeSet<PathBuf>,
    /// Canonical build and target directories of the worktrees, which hold generated sources.
    configured: Vec<PathBuf>,
    /// Canonical directories of the worktrees.
    worktrees: Vec<PathBuf>,
    /// Canonical directories of other Cargo workspaces whose `Cargo.lock` counts.
    other_roots: BTreeSet<PathBuf>,
    /// Why every other workspace below the worktrees could not be looked for.
    nested_incomplete: Option<String>,
    /// Why other workspaces beside the worktrees could not all be looked for.
    siblings_incomplete: Option<String>,
}

impl Graph {
    /// The graph of the `live` worktrees, which `worktrees` lists by canonical directory,
    /// together with everything the `Cargo.lock` files of the `others` list.
    fn new(
        live: &[Live<'_>],
        configured: &[PathBuf],
        worktrees: &[PathBuf],
        others: &neighbours::Others,
    ) -> Self {
        let mut graph = Graph {
            live: BTreeSet::new(),
            names: BTreeSet::new(),
            workspace: BTreeSet::new(),
            local: BTreeSet::new(),
            package_roots: BTreeSet::new(),
            configured: configured
                .iter()
                .map(|dir| lenient_canonical(dir))
                .collect(),
            worktrees: worktrees.to_vec(),
            other_roots: others.roots.clone(),
            nested_incomplete: others.nested_incomplete.clone(),
            siblings_incomplete: others.siblings_incomplete.clone(),
        };
        for package in &others.packages {
            graph.names.insert(package.name.clone());
            if package.local {
                graph.local.insert(package.name.clone());
            }
            graph
                .live
                .insert((package.name.clone(), package.version.clone()));
        }
        for packages in live.iter().filter_map(|entry| entry.packages.as_ref().ok()) {
            graph.live.extend(packages.live.iter().cloned());
            graph.names.extend(packages.names.iter().cloned());
            graph.workspace.extend(packages.workspace.iter().cloned());
            graph.local.extend(packages.local.iter().cloned());
            graph
                .package_roots
                .insert(lenient_canonical(&packages.workspace_root));
            graph.package_roots.extend(
                packages
                    .local_roots
                    .iter()
                    .map(|dir| lenient_canonical(dir)),
            );
        }
        graph
    }

    /// Whether a canonical local source file belongs to a package of the worktrees, judged by
    /// the nearest directory above it that holds a `Cargo.toml`. `manifests` caches lookups.
    fn owns(&self, source: &Path, manifests: &mut HashMap<PathBuf, bool>) -> bool {
        if self
            .configured
            .iter()
            .chain(&self.other_roots)
            .any(|dir| source.starts_with(dir))
        {
            return true;
        }
        for dir in source.ancestors().skip(1) {
            let has_manifest = *manifests
                .entry(dir.to_path_buf())
                .or_insert_with(|| dir.join("Cargo.toml").is_file());
            if has_manifest {
                return self.package_roots.contains(dir);
            }
        }
        false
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
        shares_blocks: false,
        selected: true,
        removed: false,
        freed: 0,
        error: None,
        worktree: Some(dir.worktree.clone()),
        root: dir.path.clone(),
        profiles: vec![profile.to_path_buf()],
        cutoff: None,
    };

    let now = SystemTime::now();
    for incremental_dir in &classification.incremental {
        let Some(profile) = incremental_dir.parent() else {
            continue;
        };
        if !free_profiles.contains(profile) {
            continue;
        }
        let profile_name = relative_profile(&dir.path, profile);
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
                        profile: profile_name.clone(),
                    };
                    let mut entry = item(Category::Incremental, detail, vec![crate_dir], profile);
                    entry.session_locks = locks;
                    entry.cutoff = cutoff;
                    sweep.items.push(entry);
                }
                Finding::Superseded { dir: session, lock } => {
                    let krate = session.parent().map(crate_name).unwrap_or_default();
                    let detail = Detail::Superseded {
                        krate,
                        profile: profile_name.clone(),
                    };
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
    let versions: BTreeMap<String, BTreeMap<UnitKey, String>> = profiles
        .iter()
        .map(|(profile, units)| (profile.clone(), versions::profile_versions(units)))
        .collect();
    if let Err(reason) = ownership(dir, graph, &profiles, &versions) {
        sweep.obsolete_skipped.push((dir.path.clone(), reason));
        return;
    }
    for (profile, units) in &profiles {
        for key in units.keys() {
            let name = key.name.replace('-', "_");
            if graph.workspace.contains(&name) {
                continue;
            }
            let Some(version) = versions.get(profile).and_then(|found| found.get(key)) else {
                sweep.unknown_versions += 1;
                continue;
            };
            if graph.live.contains(&(name, version.clone())) {
                continue;
            }
            let mut paths = classification.units.get(key).cloned().unwrap_or_default();
            paths.sort_by_key(|path| removal_rank(path));
            let detail = Detail::Obsolete {
                krate: key.name.clone(),
                version: version.clone(),
                profile: profile.clone(),
            };
            let profile = profile_dir(&dir.path, profile);
            sweep
                .items
                .push(item(Category::Obsolete, detail, paths, &profile));
        }
    }
}

/// Removal order of the paths of a legacy unit. The fingerprint goes first, so an interrupted
/// removal leaves a unit Cargo rebuilds, and dep-info files go last, so the unit keeps its
/// version and a later sweep can finish the removal.
fn removal_rank(path: &Path) -> u8 {
    if path
        .components()
        .any(|part| part.as_os_str() == ".fingerprint")
    {
        0
    } else if path.extension().is_some_and(|ext| ext == "d") {
        2
    } else {
        1
    }
}

/// Checks that a build directory only holds builds of this repository.
///
/// A directory inside a worktree, or configured as the separate build directory of one,
/// belongs to it. Any other directory needs a source file of a package of the worktrees in
/// its dep-info files. In every directory each local source file named in the dep-info files
/// must belong to a package of the worktrees, and each unit whose version cannot be read
/// must be named like a package that a `Cargo.lock` of the worktrees lists. Cargo writes the
/// sources of workspace members as relative paths, so a project that shares the directory
/// shows up through its unknown package names and the final artifacts it leaves. Standard
/// library builds of `-Zbuild-std` have names such as `core` that no `Cargo.lock` lists, so
/// their directories are left out the same way.
fn ownership(
    dir: &Scanned,
    graph: &Graph,
    profiles: &BTreeMap<String, BTreeMap<UnitKey, (String, UnitFacts)>>,
    versions: &BTreeMap<String, BTreeMap<UnitKey, String>>,
) -> Result<(), String> {
    if let Some(reason) = &graph.nested_incomplete {
        return Err(reason.clone());
    }
    let shared = !graph
        .worktrees
        .iter()
        .any(|path| dir.path.starts_with(path));
    if let (true, Some(reason)) = (shared, &graph.siblings_incomplete) {
        return Err(reason.clone());
    }
    for (profile, units) in profiles {
        for key in units.keys() {
            let name = key.name.replace('-', "_");
            let known = graph.names.contains(&name)
                || graph.workspace.contains(&name)
                || graph.local.contains(&name);
            let has_version = versions
                .get(profile)
                .is_some_and(|found| found.contains_key(key));
            if !known && !has_version {
                return Err(format!(
                    "it holds builds of `{}`, a package no Cargo.lock of the worktrees lists, so another project may use it",
                    key.name
                ));
            }
        }
    }
    let mut traced = !dir.targets.is_empty()
        || graph
            .package_roots
            .iter()
            .any(|root| dir.path.starts_with(root));
    let mut hints = Vec::new();
    for path in std::iter::once(&dir.path).chain(&dir.targets) {
        hints.extend(layout::source_hints(path).map_err(|err| {
            format!(
                "a dep-info file in {} cannot be read: {err}",
                path.display()
            )
        })?);
    }
    let unit_sources = profiles
        .values()
        .flat_map(BTreeMap::values)
        .flat_map(|(_, facts)| facts.sources.iter())
        .filter(|source| source.is_absolute() && !is_external(source))
        .cloned();
    let mut manifests = HashMap::new();
    for source in hints.into_iter().chain(unit_sources) {
        let source = lenient_canonical(&source);
        if source.starts_with(&dir.path) {
            continue;
        }
        if !graph.owns(&source, &mut manifests) {
            return Err(format!(
                "it also holds builds of {}, which belongs to no package of the worktrees",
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
        Component::Normal(part) => {
            matches!(part.to_str(), Some("registry" | "checkouts" | "rustlib"))
        }
        _ => false,
    })
}

fn profile_dir(root: &Path, profile: &str) -> PathBuf {
    profile
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

/// The profile directory relative to the build directory, with `/` between parts.
fn relative_profile(root: &Path, profile: &Path) -> String {
    let relative = profile.strip_prefix(root).unwrap_or(profile);
    let parts: Vec<String> = relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    parts.join("/")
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
/// for the item. Blocks shared with files outside the build directories are counted.
fn measure(dirs: &[Scanned], items: &mut [Item], walker: &mut Walker) {
    let planned: BTreeSet<PathBuf> = items
        .iter()
        .flat_map(|item| item.paths.iter().cloned())
        .collect();
    for dir in dirs {
        measure_except(walker, &dir.path, &planned);
    }
    for item in items {
        let before = walker.counted_shared();
        item.bytes = item.paths.iter().map(|path| walker.size(path)).sum();
        item.shares_blocks = walker.counted_shared() > before;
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
            groups
                .entry((leftover, item.profiles.clone()))
                .or_default()
                .push(index);
        }
    }
    for ((leftover, profiles), indices) in groups {
        let held = if leftover {
            lock::lock_existing(&profiles)
        } else {
            profiles
                .first()
                .map_or(Err(lock::Busy::NoLockFile), |profile| {
                    lock::lock_profile(profile)
                })
        };
        let _held = match held {
            Ok(held) => held,
            Err(busy) => {
                let reason = busy.reason();
                for index in &indices {
                    sweep.items[*index].error = Some(format!("kept, the directory is {reason}"));
                }
                if let Some(first) = profiles.first() {
                    sweep.locked.push((first.clone(), reason));
                }
                continue;
            }
        };
        for index in indices {
            let item = &mut sweep.items[index];
            let present = item.paths.iter().any(|path| remove::exists(path));
            match remove_item(item) {
                Ok(()) => {
                    item.removed = true;
                    item.freed = if present { item.bytes } else { 0 };
                }
                Err(message) => item.error = Some(message),
            }
        }
    }
}

/// Removes one item after checking once more, under the locks, that every path lies where
/// it was planned and that items chosen by age are still old enough.
fn remove_item(item: &Item) -> Result<(), String> {
    if item.category == Category::Leftover {
        let Some(path) = item.paths.first() else {
            return Ok(());
        };
        let direct_child = path
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .is_some_and(|parent| parent == item.root);
        if !direct_child || !layout::looks_like_build_dir(path) || path.join("Cargo.toml").exists()
        {
            return Err(
                "kept, it no longer looks like a leftover Cargo build directory".to_owned(),
            );
        }
    } else if !layout::looks_like_build_dir(&item.root) {
        return Err("kept, the build directory is no longer recognizable".to_owned());
    }
    for path in item.paths.iter().chain(&item.trailing) {
        if !remove::is_inside(path, &item.root) {
            return Err(format!(
                "kept, {} lies outside {}",
                path.display(),
                item.root.display()
            ));
        }
    }
    let _sessions = lock::lock_all(&item.session_locks)
        .map_err(|busy| format!("kept, a compiler session is {}", busy.reason()))?;
    if let (Some(first), Some(_)) = (item.paths.first(), item.cutoff) {
        if remove::exists(first) && !older_than(first, item.cutoff) {
            return Err("kept, it was used after the sweep looked at it".to_owned());
        }
    }
    for path in item.paths.iter().chain(&item.trailing) {
        let result = if item.category == Category::Obsolete {
            remove_unit_path(path)
        } else {
            remove::remove_tree(path)
        };
        result.map_err(|failure| removal_error(path, failure))?;
    }
    if item.category == Category::Obsolete {
        // A layout v2 unit lives in `build/<package>/<hash>`, an emptied package directory goes too.
        for parent in item.paths.iter().filter_map(|path| path.parent()) {
            if parent
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "build")
            {
                let _ = fs::remove_dir(parent);
            }
        }
    }
    Ok(())
}

/// Removes one path of a unit. In a unit directory the `fingerprint` directory goes first,
/// so an interrupted removal leaves a unit Cargo rebuilds, and the dep-info files in `out`
/// go last, so the unit keeps its version and a later sweep can finish the removal.
fn remove_unit_path(path: &Path) -> Result<(), (PathBuf, io::Error)> {
    let is_dir = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    if is_dir {
        remove::remove_tree(&path.join("fingerprint"))?;
        let entries = |dir: &Path| -> Vec<PathBuf> {
            let mut found: Vec<PathBuf> = fs::read_dir(dir)
                .map(|entries| {
                    entries
                        .filter_map(Result::ok)
                        .map(|entry| entry.path())
                        .collect()
                })
                .unwrap_or_default();
            found.sort();
            found
        };
        for child in entries(path) {
            if child.file_name().is_some_and(|name| name == "out") {
                continue;
            }
            remove::remove_tree(&child)?;
        }
        for child in entries(&path.join("out")) {
            if child.extension().is_none_or(|ext| ext != "d") {
                remove::remove_tree(&child)?;
            }
        }
    }
    remove::remove_tree(path)
}

/// Describes a failed removal by the entry that could not be removed, relative to `path`.
fn removal_error(path: &Path, (entry, err): (PathBuf, io::Error)) -> String {
    match entry.strip_prefix(path) {
        Ok(relative) if !relative.as_os_str().is_empty() => {
            format!("partly removed, {} failed: {err}", relative.display())
        }
        _ => format!("not removed: {err}"),
    }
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
