use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{Category, Detail, Graph, Scanned, Sweep, execute, measure, plan_directory};
use crate::context::Outcome;
use crate::disk::Walker;

const OLD: &str = "1111111111111111";
const LIVE: &str = "2222222222222222";
const APP: &str = "3333333333333333";
const GIT: &str = "4444444444444444";
const LEGACY: &str = "5555555555555555";
const FOREIGN: &str = "6666666666666666";
const NO_FINGERPRINT: &str = "7777777777777777";

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn dep_info(root: &Path, relative: &str, source: &Path) {
    write(
        root,
        relative,
        &format!("{}: {}\n", root.join(relative).display(), source.display()),
    );
}

struct Fixture {
    _temp: tempfile::TempDir,
    base: PathBuf,
    target: PathBuf,
    worktree: PathBuf,
}

impl Fixture {
    /// A worktree whose build directory holds a live and an obsolete build of `serde` in
    /// layout v2, an obsolete build of `itoa` in the legacy layout, a workspace package,
    /// a git dependency and old incremental data.
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let worktree = base.join("work");
        let target = worktree.join("target");
        let registry = base.join("home/.cargo/registry/src/index.crates.io-0000000000000000");
        write(&worktree, "Cargo.toml", "[package]\nname = \"app\"\n");
        write(&worktree, "src/lib.rs", "");
        write(&target, ".rustc_info.json", "{}");
        write(&target, "debug/.cargo-lock", "");
        write(&target, "release/.cargo-lock", "");

        dep_info(
            &target,
            &format!("debug/build/serde/{OLD}/out/serde-{OLD}.d"),
            &registry.join("serde-1.0.1/src/lib.rs"),
        );
        write(
            &target,
            &format!("debug/build/serde/{OLD}/out/libserde-{OLD}.rlib"),
            "old",
        );
        write(
            &target,
            &format!("debug/build/serde/{OLD}/fingerprint/lib-serde"),
            "0123456789abcdef",
        );
        dep_info(
            &target,
            &format!("debug/build/serde/{LIVE}/out/serde-{LIVE}.d"),
            &registry.join("serde-1.0.2/src/lib.rs"),
        );
        write(
            &target,
            &format!("debug/build/serde/{LIVE}/out/libserde-{LIVE}.rlib"),
            "live",
        );
        dep_info(
            &target,
            &format!("debug/build/app/{APP}/out/app-{APP}.d"),
            &worktree.join("src/lib.rs"),
        );
        let checkout = base.join("home/.cargo/git/checkouts/gitdep-0123/abcdef0/src/lib.rs");
        dep_info(
            &target,
            &format!("debug/build/gitdep/{GIT}/out/gitdep-{GIT}.d"),
            &checkout,
        );

        write(
            &target,
            &format!("release/.fingerprint/itoa-{LEGACY}/lib-itoa"),
            "0123456789abcdef",
        );
        write(
            &target,
            &format!("release/.fingerprint/itoa-{LEGACY}/lib-itoa.json"),
            "{}",
        );
        write(
            &target,
            &format!("release/deps/libitoa-{LEGACY}.rlib"),
            "legacy",
        );
        dep_info(
            &target,
            &format!("release/deps/itoa-{LEGACY}.d"),
            &registry.join("itoa-0.9.0/src/lib.rs"),
        );

        write(
            &target,
            "debug/incremental/app-1abc/s-a0-1-svh/dep-graph.bin",
            "graph",
        );
        write(&target, "debug/incremental/app-1abc/s-a0-1.lock", "");
        let old = SystemTime::now() - Duration::from_secs(30 * 86_400);
        for file in ["s-a0-1-svh/dep-graph.bin", "s-a0-1.lock"] {
            let path = target.join("debug/incremental/app-1abc").join(file);
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        Fixture {
            _temp: temp,
            base,
            target,
            worktree,
        }
    }

    fn scanned(&self) -> Scanned {
        Scanned {
            path: self.target.clone(),
            worktree: self.worktree.clone(),
            targets: Vec::new(),
        }
    }

    fn graph(&self) -> Graph {
        let names = ["serde", "app", "gitdep", "itoa"];
        Graph {
            live: BTreeSet::from([
                ("serde".to_owned(), "1.0.2".to_owned()),
                ("app".to_owned(), "0.1.0".to_owned()),
                ("gitdep".to_owned(), "0.3.0".to_owned()),
            ]),
            names: names.iter().map(|name| (*name).to_owned()).collect(),
            workspace: BTreeSet::from(["app".to_owned()]),
            local: BTreeSet::from(["app".to_owned()]),
            package_roots: BTreeSet::from([self.worktree.clone()]),
            configured: vec![self.target.clone()],
            worktrees: vec![self.worktree.clone()],
            other_roots: BTreeSet::new(),
            nested_incomplete: None,
            siblings_incomplete: None,
        }
    }

    fn plan(&self, graph: Option<&Graph>) -> Sweep {
        self.plan_dir(&self.scanned(), graph)
    }

    fn plan_dir(&self, dir: &Scanned, graph: Option<&Graph>) -> Sweep {
        let mut sweep = Sweep::default();
        let mut walker = Walker::new();
        plan_directory(dir, graph, cutoff(), &mut walker, &mut sweep);
        measure(std::slice::from_ref(dir), &mut sweep.items, &mut walker);
        sweep
    }

    fn registry(&self, package: &str) -> PathBuf {
        self.base
            .join("home/.cargo/registry/src/index.crates.io-0000000000000000")
            .join(package)
            .join("src/lib.rs")
    }
}

fn cutoff() -> Option<SystemTime> {
    SystemTime::now().checked_sub(Duration::from_secs(14 * 86_400))
}

fn obsolete_crates(sweep: &Sweep) -> Vec<String> {
    let mut crates: Vec<String> = sweep
        .items
        .iter()
        .filter_map(|item| match &item.detail {
            Detail::Obsolete { krate, version, .. } => Some(format!("{krate} {version}")),
            _ => None,
        })
        .collect();
    crates.sort();
    crates
}

fn first_paths(sweep: &Sweep, category: Category) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = sweep
        .items
        .iter()
        .filter(|item| item.category == category)
        .map(|item| item.paths[0].clone())
        .collect();
    paths.sort();
    paths
}

#[test]
fn plans_stale_incremental_data_and_obsolete_dependency_builds() {
    let fixture = Fixture::new();
    let target = &fixture.target;
    let sweep = fixture.plan(Some(&fixture.graph()));

    assert_eq!(
        first_paths(&sweep, Category::Incremental),
        [target.join("debug/incremental/app-1abc")]
    );
    assert_eq!(
        first_paths(&sweep, Category::Obsolete),
        [
            target.join(format!("debug/build/serde/{OLD}")),
            target.join(format!("release/.fingerprint/itoa-{LEGACY}")),
        ]
    );
    let legacy = sweep
        .items
        .iter()
        .find(|item| matches!(&item.detail, Detail::Obsolete { krate, .. } if krate == "itoa"))
        .unwrap();
    assert_eq!(legacy.paths.len(), 3);
    assert!(
        matches!(&legacy.detail, Detail::Obsolete { version, profile, .. } if version == "0.9.0" && profile == "release")
    );
    assert_eq!(sweep.unknown_versions, 1);
    assert!(sweep.locked.is_empty() && sweep.obsolete_skipped.is_empty());
    assert!(sweep.items.iter().all(|item| item.bytes > 0));
}

#[test]
fn removes_planned_items_and_keeps_everything_else() {
    let fixture = Fixture::new();
    let target = &fixture.target;
    let mut sweep = fixture.plan(Some(&fixture.graph()));
    for item in &mut sweep.items {
        item.selected = true;
    }

    execute(&mut sweep);

    assert!(
        sweep.items.iter().all(|item| item.removed),
        "{:?}",
        sweep.items
    );
    assert!(!target.join(format!("debug/build/serde/{OLD}")).exists());
    assert!(
        !target
            .join(format!("release/deps/libitoa-{LEGACY}.rlib"))
            .exists()
    );
    assert!(
        !target
            .join(format!("release/deps/itoa-{LEGACY}.d"))
            .exists()
    );
    assert!(
        !target
            .join(format!("release/.fingerprint/itoa-{LEGACY}"))
            .exists()
    );
    assert!(!target.join("debug/incremental/app-1abc").exists());
    assert!(
        target
            .join(format!("debug/build/serde/{LIVE}/out/libserde-{LIVE}.rlib"))
            .is_file()
    );
    assert!(target.join(format!("debug/build/app/{APP}")).is_dir());
    assert!(target.join(format!("debug/build/gitdep/{GIT}")).is_dir());
    assert!(target.join("debug/incremental").is_dir());
    assert!(target.join("release/deps").is_dir());
}

#[test]
fn without_a_dependency_graph_only_incremental_data_is_planned() {
    let fixture = Fixture::new();
    let sweep = fixture.plan(None);
    assert!(
        sweep
            .items
            .iter()
            .all(|item| item.category == Category::Incremental)
    );
    assert_eq!(sweep.items.len(), 1);
}

#[test]
fn a_build_directory_shared_with_another_project_keeps_its_dependencies() {
    let fixture = Fixture::new();
    // Cargo names the sources of workspace members relative to their workspace, so the other
    // project only shows up through its package name.
    let target = &fixture.target;
    dep_info(
        target,
        &format!("debug/build/other/{FOREIGN}/out/other-{FOREIGN}.d"),
        Path::new("src/main.rs"),
    );
    let memchr = fixture.registry("memchr-2.7.0");
    dep_info(
        target,
        "debug/build/memchr/8888888888888888/out/memchr-8888888888888888.d",
        &memchr,
    );

    let sweep = fixture.plan(Some(&fixture.graph()));

    assert!(first_paths(&sweep, Category::Obsolete).is_empty());
    assert_eq!(sweep.obsolete_skipped.len(), 1);
    assert!(
        sweep.obsolete_skipped[0].1.contains("`other`"),
        "{:?}",
        sweep.obsolete_skipped
    );
}

#[test]
fn a_build_directory_shared_with_a_nested_workspace_keeps_its_dependencies() {
    let fixture = Fixture::new();
    let tool = fixture.worktree.join("tools/gen");
    write(&tool, "Cargo.toml", "[workspace]\n");
    write(&tool, "src/main.rs", "");
    // A final artifact of the nested workspace names its source by its absolute path.
    write(
        &fixture.target,
        "debug/gen.d",
        &format!(
            "{}: {}\n",
            fixture.target.join("debug/gen").display(),
            tool.join("src/main.rs").display()
        ),
    );

    let sweep = fixture.plan(Some(&fixture.graph()));

    assert!(first_paths(&sweep, Category::Obsolete).is_empty());
    assert!(
        sweep.obsolete_skipped[0]
            .1
            .contains(&format!("tools{MAIN_SEPARATOR}gen")),
        "{:?}",
        sweep.obsolete_skipped
    );
}

#[test]
fn a_search_for_other_workspaces_that_gave_up_keeps_what_it_could_not_rule_out() {
    let fixture = Fixture::new();
    let mut graph = fixture.graph();
    graph.siblings_incomplete = Some("too many directories beside the worktrees".to_owned());

    // The build directory of the worktree itself cannot be shared with a checkout beside it.
    let private = fixture.plan(Some(&graph));
    assert_eq!(obsolete_crates(&private), ["itoa 0.9.0", "serde 1.0.1"]);

    // A workspace below the worktree can use any directory.
    graph.nested_incomplete = Some("the worktree holds too many directories".to_owned());
    let sweep = fixture.plan(Some(&graph));
    assert!(first_paths(&sweep, Category::Obsolete).is_empty());
    assert_eq!(sweep.obsolete_skipped.len(), 1);

    // A directory outside the worktrees can be shared with a checkout beside them.
    graph.nested_incomplete = None;
    let shared = fixture.base.join("shared");
    fs::rename(&fixture.target, &shared).unwrap();
    let dir = Scanned {
        path: shared,
        worktree: fixture.worktree.clone(),
        targets: Vec::new(),
    };
    let sweep = fixture.plan_dir(&dir, Some(&graph));
    assert!(first_paths(&sweep, Category::Obsolete).is_empty());
    assert_eq!(sweep.obsolete_skipped.len(), 1);
}

#[test]
fn a_version_any_cargo_lock_lists_is_never_obsolete() {
    let fixture = Fixture::new();
    let mut graph = fixture.graph();
    graph.live.insert(("itoa".to_owned(), "0.9.0".to_owned()));

    let sweep = fixture.plan(Some(&graph));

    assert_eq!(obsolete_crates(&sweep), ["serde 1.0.1"]);
}

#[test]
fn a_legacy_unit_without_a_fingerprint_is_named_by_its_crate() {
    let fixture = Fixture::new();
    let target = &fixture.target;
    write(
        target,
        &format!("release/deps/libsyn-{NO_FINGERPRINT}.rlib"),
        "syn",
    );
    write(
        target,
        &format!("release/deps/libsyn-{NO_FINGERPRINT}.rmeta"),
        "syn",
    );
    dep_info(
        target,
        &format!("release/deps/syn-{NO_FINGERPRINT}.d"),
        &fixture.registry("syn-1.0.0"),
    );

    let sweep = fixture.plan(Some(&fixture.graph()));

    assert_eq!(
        obsolete_crates(&sweep),
        ["itoa 0.9.0", "serde 1.0.1", "syn 1.0.0"]
    );
    let syn = sweep
        .items
        .iter()
        .find(|item| item.paths[0].to_string_lossy().contains("syn"))
        .unwrap();
    assert!(
        syn.paths
            .last()
            .unwrap()
            .extension()
            .is_some_and(|ext| ext == "d"),
        "{:?}",
        syn.paths
    );
}

#[test]
fn a_separate_build_directory_is_traced_through_its_target_directory() {
    let fixture = Fixture::new();
    let build = fixture.base.join("build-dir/8c/ee05974405c120");
    let target = fixture.base.join("target-dir");
    write(&build, "debug/.cargo-build-lock", "");
    dep_info(
        &build,
        &format!("debug/build/serde/{OLD}/out/serde-{OLD}.d"),
        &fixture.registry("serde-1.0.1"),
    );
    dep_info(
        &build,
        &format!("debug/build/app/{APP}/out/app-{APP}.d"),
        Path::new("src/lib.rs"),
    );
    write(
        &target,
        "debug/libapp.d",
        &format!(
            "{}: {}\n",
            target.join("debug/libapp.rlib").display(),
            fixture.worktree.join("src/lib.rs").display()
        ),
    );
    let mut graph = fixture.graph();
    graph.configured = vec![build.clone(), target.clone()];
    let mut dir = Scanned {
        path: build,
        worktree: fixture.worktree.clone(),
        targets: Vec::new(),
    };

    let untraced = fixture.plan_dir(&dir, Some(&graph));
    dir.targets.push(target);
    let traced = fixture.plan_dir(&dir, Some(&graph));

    assert!(obsolete_crates(&untraced).is_empty());
    assert_eq!(untraced.obsolete_skipped.len(), 1);
    assert_eq!(obsolete_crates(&traced), ["serde 1.0.1"]);
    assert!(
        traced.obsolete_skipped.is_empty(),
        "{:?}",
        traced.obsolete_skipped
    );
}

#[test]
fn incremental_data_used_after_planning_is_kept() {
    let fixture = Fixture::new();
    let mut sweep = fixture.plan(Some(&fixture.graph()));
    let stale = fixture.target.join("debug/incremental/app-1abc");
    write(&stale, "s-a0-1-svh/query-cache.bin", "fresh");
    fs::remove_dir_all(fixture.target.join(format!("debug/build/serde/{OLD}"))).unwrap();

    execute(&mut sweep);

    assert!(stale.is_dir());
    let item = sweep
        .items
        .iter()
        .find(|item| item.category == Category::Incremental)
        .unwrap();
    assert!(!item.removed);
    assert!(
        item.error
            .as_deref()
            .unwrap_or_default()
            .contains("used after"),
        "{item:?}"
    );
    let gone = sweep
        .items
        .iter()
        .find(|item| matches!(&item.detail, Detail::Obsolete { krate, .. } if krate == "serde"))
        .unwrap();
    assert!(gone.removed && gone.bytes > 0);
    assert_eq!(gone.freed, 0);
}

#[cfg(unix)]
#[test]
fn an_interrupted_unit_removal_takes_the_fingerprint_first_and_names_the_failing_entry() {
    use std::os::unix::fs::PermissionsExt;

    // The superuser removes entries of a read-only directory.
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let fixture = Fixture::new();
    let mut sweep = fixture.plan(Some(&fixture.graph()));
    let unit = fixture.target.join(format!("debug/build/serde/{OLD}"));
    fs::set_permissions(unit.join("out"), fs::Permissions::from_mode(0o555)).unwrap();

    execute(&mut sweep);
    fs::set_permissions(unit.join("out"), fs::Permissions::from_mode(0o755)).unwrap();

    let item = sweep
        .items
        .iter()
        .find(|item| item.paths[0] == unit)
        .unwrap();
    assert!(!item.removed);
    assert!(!unit.join("fingerprint").exists());
    assert!(unit.join(format!("out/serde-{OLD}.d")).is_file());
    let error = item.error.as_deref().unwrap_or_default();
    assert!(error.starts_with("partly removed, out/"), "{error}");
}

#[test]
fn strict_reports_findings_while_found_items_remain() {
    let fixture = Fixture::new();
    let mut sweep = fixture.plan(Some(&fixture.graph()));
    sweep.dry_run = true;
    assert_eq!(sweep.outcome(), Outcome::Findings);

    sweep.dry_run = false;
    assert_eq!(sweep.outcome(), Outcome::Findings);
    execute(&mut sweep);
    assert_eq!(sweep.outcome(), Outcome::Clean);

    sweep.items[0].removed = false;
    assert_eq!(sweep.outcome(), Outcome::Findings);
    assert_eq!(Sweep::default().outcome(), Outcome::Clean);
    // Items kept on purpose are no finding, in a dry run and after a real one.
    for item in &mut sweep.items {
        item.selected = false;
        item.removed = false;
    }
    assert_eq!(sweep.outcome(), Outcome::Clean);
    sweep.dry_run = true;
    assert_eq!(sweep.outcome(), Outcome::Clean);
}

#[test]
fn a_build_directory_without_lock_files_is_left_alone() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.target.join("debug/.cargo-lock")).unwrap();

    let sweep = fixture.plan(Some(&fixture.graph()));

    assert!(
        sweep
            .items
            .iter()
            .all(|item| item.paths[0].starts_with(fixture.target.join("release")))
    );
    assert_eq!(sweep.locked.len(), 1);
    assert_eq!(sweep.locked[0].0, fixture.target.join("debug"));
}

#[cfg(unix)]
#[test]
fn a_profile_cargo_is_using_is_left_alone() {
    use std::os::fd::AsRawFd;

    let fixture = Fixture::new();
    let mut planned_before = fixture.plan(Some(&fixture.graph()));
    let lock = File::open(fixture.target.join("debug/.cargo-lock")).unwrap();
    // SAFETY: the descriptor is open for the whole call.
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) },
        0
    );

    let sweep = fixture.plan(Some(&fixture.graph()));
    assert!(
        sweep
            .items
            .iter()
            .all(|item| item.paths[0].starts_with(fixture.target.join("release")))
    );
    assert_eq!(sweep.locked.len(), 1);

    execute(&mut planned_before);
    for item in &planned_before.items {
        let in_debug = item.paths[0].starts_with(fixture.target.join("debug"));
        assert_eq!(item.removed, !in_debug, "{item:?}");
        assert!(item.paths[0].exists() == in_debug);
    }
    drop(lock);
}

#[test]
fn refuses_paths_that_left_the_build_directory() {
    let fixture = Fixture::new();
    let mut sweep = fixture.plan(Some(&fixture.graph()));
    let outside = fixture.base.join("precious");
    fs::create_dir_all(&outside).unwrap();
    sweep.items.truncate(1);
    sweep.items[0].paths = vec![fixture.target.join("debug/../../../precious")];

    execute(&mut sweep);

    assert!(outside.is_dir());
    assert!(
        sweep.items[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("outside")
    );
}

#[cfg(unix)]
#[test]
fn finds_symlinked_profile_directories() {
    let fixture = Fixture::new();
    let elsewhere = fixture.base.join("elsewhere/profile");
    write(&elsewhere, ".cargo-lock", "");
    std::os::unix::fs::symlink(&elsewhere, fixture.target.join("x86_64-unknown-linux-gnu"))
        .unwrap();
    std::os::unix::fs::symlink(&elsewhere, fixture.target.join("fast")).unwrap();

    assert_eq!(
        super::symlinked_profiles(&fixture.target, 0),
        [
            fixture.target.join("fast"),
            fixture.target.join("x86_64-unknown-linux-gnu")
        ]
    );
}
