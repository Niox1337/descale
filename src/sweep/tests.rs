use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{Category, Detail, Graph, Scanned, Sweep, execute, measure, plan_directory};
use crate::disk::Walker;

const OLD: &str = "1111111111111111";
const LIVE: &str = "2222222222222222";
const APP: &str = "3333333333333333";
const GIT: &str = "4444444444444444";
const LEGACY: &str = "5555555555555555";

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn dep_info(root: &Path, relative: &str, source: &Path) {
    write(root, relative, &format!("{}: {}\n", root.join(relative).display(), source.display()));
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
        write(&worktree, "src/lib.rs", "");
        write(&target, ".rustc_info.json", "{}");
        write(&target, "debug/.cargo-lock", "");
        write(&target, "release/.cargo-lock", "");

        dep_info(&target, &format!("debug/build/serde/{OLD}/out/serde-{OLD}.d"), &registry.join("serde-1.0.1/src/lib.rs"));
        write(&target, &format!("debug/build/serde/{OLD}/out/libserde-{OLD}.rlib"), "old");
        dep_info(&target, &format!("debug/build/serde/{LIVE}/out/serde-{LIVE}.d"), &registry.join("serde-1.0.2/src/lib.rs"));
        write(&target, &format!("debug/build/serde/{LIVE}/out/libserde-{LIVE}.rlib"), "live");
        dep_info(&target, &format!("debug/build/app/{APP}/out/app-{APP}.d"), &worktree.join("src/lib.rs"));
        let checkout = base.join("home/.cargo/git/checkouts/gitdep-0123/abcdef0/src/lib.rs");
        dep_info(&target, &format!("debug/build/gitdep/{GIT}/out/gitdep-{GIT}.d"), &checkout);

        write(&target, &format!("release/.fingerprint/itoa-{LEGACY}/lib-itoa"), "0123456789abcdef");
        write(&target, &format!("release/.fingerprint/itoa-{LEGACY}/lib-itoa.json"), "{}");
        write(&target, &format!("release/deps/libitoa-{LEGACY}.rlib"), "legacy");
        dep_info(&target, &format!("release/deps/itoa-{LEGACY}.d"), &registry.join("itoa-0.9.0/src/lib.rs"));

        write(&target, "debug/incremental/app-1abc/s-a0-1-svh/dep-graph.bin", "graph");
        write(&target, "debug/incremental/app-1abc/s-a0-1.lock", "");
        let old = SystemTime::now() - Duration::from_secs(30 * 86_400);
        for file in ["s-a0-1-svh/dep-graph.bin", "s-a0-1.lock"] {
            let path = target.join("debug/incremental/app-1abc").join(file);
            File::options().write(true).open(path).unwrap().set_modified(old).unwrap();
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
            canonical: self.target.clone(),
            worktree: self.worktree.clone(),
        }
    }

    fn graph(&self) -> Graph {
        Graph {
            live: BTreeSet::from([
                ("serde".to_owned(), "1.0.2".to_owned()),
                ("app".to_owned(), "0.1.0".to_owned()),
            ]),
            workspace: BTreeSet::from(["app".to_owned()]),
            worktrees: vec![self.base.join("elsewhere")],
            known_roots: vec![self.worktree.clone()],
        }
    }

    fn plan(&self, graph: Option<&Graph>) -> Sweep {
        let mut sweep = Sweep::default();
        let mut walker = Walker::new();
        let cutoff = SystemTime::now().checked_sub(Duration::from_secs(14 * 86_400));
        let dir = self.scanned();
        plan_directory(&dir, graph, cutoff, &mut walker, &mut sweep);
        measure(&[dir], &mut sweep.items, &mut walker);
        sweep
    }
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
    assert!(matches!(&legacy.detail, Detail::Obsolete { version, profile, .. } if version == "0.9.0" && profile == "release"));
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

    assert!(sweep.items.iter().all(|item| item.removed), "{:?}", sweep.items);
    assert!(!target.join(format!("debug/build/serde/{OLD}")).exists());
    assert!(!target.join(format!("release/deps/libitoa-{LEGACY}.rlib")).exists());
    assert!(!target.join(format!("release/deps/itoa-{LEGACY}.d")).exists());
    assert!(!target.join(format!("release/.fingerprint/itoa-{LEGACY}")).exists());
    assert!(!target.join("debug/incremental/app-1abc").exists());
    assert!(target.join(format!("debug/build/serde/{LIVE}/out/libserde-{LIVE}.rlib")).is_file());
    assert!(target.join(format!("debug/build/app/{APP}")).is_dir());
    assert!(target.join(format!("debug/build/gitdep/{GIT}")).is_dir());
    assert!(target.join("debug/incremental").is_dir());
    assert!(target.join("release/deps").is_dir());
}

#[test]
fn without_a_dependency_graph_only_incremental_data_is_planned() {
    let fixture = Fixture::new();
    let sweep = fixture.plan(None);
    assert!(sweep.items.iter().all(|item| item.category == Category::Incremental));
    assert_eq!(sweep.items.len(), 1);
}

#[test]
fn a_build_directory_shared_with_another_project_keeps_its_dependencies() {
    let fixture = Fixture::new();
    let foreign = fixture.base.join("other-project/src/lib.rs");
    write(&fixture.base, "other-project/src/lib.rs", "");
    dep_info(&fixture.target, "debug/build/other/6666666666666666/out/other-6666666666666666.d", &foreign);

    let sweep = fixture.plan(Some(&fixture.graph()));

    assert!(first_paths(&sweep, Category::Obsolete).is_empty());
    assert_eq!(sweep.obsolete_skipped.len(), 1);
    assert!(sweep.obsolete_skipped[0].1.contains("other-project"), "{:?}", sweep.obsolete_skipped);
}

#[test]
fn a_build_directory_without_lock_files_is_left_alone() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.target.join("debug/.cargo-lock")).unwrap();

    let sweep = fixture.plan(Some(&fixture.graph()));

    assert!(sweep.items.iter().all(|item| item.paths[0].starts_with(fixture.target.join("release"))));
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
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) }, 0);

    let sweep = fixture.plan(Some(&fixture.graph()));
    assert!(sweep.items.iter().all(|item| item.paths[0].starts_with(fixture.target.join("release"))));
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
    assert!(sweep.items[0].error.as_deref().unwrap_or_default().contains("outside"));
}
