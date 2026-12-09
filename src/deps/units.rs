//! Attribution of the compiled units of a build directory to packages of the resolved graph.
//!
//! Both build directory layouts hold the same evidence of what a unit was compiled from.
//! The dep-info file of a library or build script lists the source files of the package, which
//! sit below the directory of its manifest. Workspace members are compiled from the workspace
//! root, so their sources are relative to it. Units that run a build script have no dep-info
//! file. Their fingerprint names the build script unit they ran, and for registry packages
//! without `rerun-if-changed` paths it also records the version. Units without any of this
//! evidence are attributed by name when only one resolved package has that name.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::graph::{Graph, plain_path};
use crate::disk::Walker;
use crate::layout::{self, UnitKey};

/// Unit name that Cargo gives to build scripts in fingerprints.
const BUILD_SCRIPT: &str = "build_script_build";

/// Which units count.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// Units for this target triple count, `None` keeps the units of every triple.
    pub triple: Option<String>,
    /// Whether the platform is a cross target, whose units Cargo keeps in `<triple>/<profile>`.
    pub cross: bool,
    /// Only profile directories with this name count, such as `debug` or `release`.
    pub profile: Option<String>,
    /// Packages that build scripts and proc macros need, which a cross build compiles for the host.
    pub host_packages: BTreeSet<usize>,
}

/// Disk usage of the compiled units of each package.
#[derive(Debug, Default)]
pub struct Sizes {
    /// Bytes per package, indexed like `Graph::packages`.
    pub packages: Vec<u64>,
    /// Bytes of the units that compile or run a build script, per package.
    pub build_scripts: Vec<u64>,
    /// Bytes of the library units, per package.
    pub libraries: Vec<u64>,
    /// The most library units of a package in one profile directory.
    pub library_builds: Vec<usize>,
    /// Bytes of units whose name belongs to several resolved packages and whose version could
    /// not be read, keyed by package name.
    pub by_name: BTreeMap<String, u64>,
    /// Bytes of units that belong to no resolved package, such as versions no longer locked.
    pub unattributed: u64,
    /// Scanned directories.
    pub dirs: Vec<PathBuf>,
    /// Profile directories whose units count, relative to the scanned directory.
    pub profiles: BTreeSet<String>,
    /// Every profile directory that holds units, counted or not.
    pub seen_profiles: BTreeSet<String>,
    /// Bytes of the scanned directories, including incremental caches and the uplifted
    /// copies of final artifacts, which belong to no unit.
    pub total: u64,
    /// Whether a scanned directory lies outside the workspace, where other workspaces may
    /// build into it as well.
    pub outside_workspace: bool,
    /// Entries that could not be read while measuring.
    pub unreadable: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Kind {
    Library,
    BuildScript,
    #[default]
    Other,
}

/// Evidence about the package of one unit.
#[derive(Debug, Default)]
struct Evidence {
    kind: Kind,
    /// Source files from dep-info files, relative ones joined to the workspace root.
    sources: Vec<PathBuf>,
    /// Version recorded as a precalculated fingerprint, kept only when it is a version number.
    version: Option<String>,
    /// Fingerprint hashes of the unit, as written next to its fingerprint JSON.
    fingerprints: Vec<String>,
    /// Fingerprint hash of the build script unit that a build script run depends on.
    build_script: Option<String>,
}

/// What a unit was attributed to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Owner {
    Package(usize),
    /// Several packages share the name and the version is unknown.
    Name(String),
    /// The evidence points at no resolved package, for example a version that was upgraded.
    Elsewhere,
}

struct Unit {
    key: UnitKey,
    paths: Vec<PathBuf>,
    evidence: Evidence,
}

/// Measures the units below the existing directories of `dirs` and attributes them to packages.
/// Relative dep-info paths are read against `workspace_root`. Returns `None` when no directory exists.
pub fn measure(
    graph: &Graph,
    dirs: &[PathBuf],
    workspace_root: &Path,
    selection: &Selection,
) -> Option<Sizes> {
    let scanned = distinct_existing(dirs);
    if scanned.is_empty() {
        return None;
    }
    let mut walker = Walker::new();
    let mut units: Vec<Unit> = Vec::new();
    let mut rest: Vec<PathBuf> = Vec::new();
    let mut directories: Vec<PathBuf> = Vec::new();
    for dir in &scanned {
        let classification = layout::classify(dir, &mut walker);
        for (key, paths) in classification.units {
            let evidence = inspect(&paths, workspace_root);
            units.push(Unit {
                key,
                paths,
                evidence,
            });
        }
        rest.extend(classification.incremental);
        rest.extend(classification.other);
        directories.extend(classification.directories);
    }
    let root = workspace_root
        .canonicalize()
        .map_or_else(|_| workspace_root.to_path_buf(), |root| plain_path(&root));
    let outside_workspace = scanned.iter().any(|dir| !dir.starts_with(&root));
    let matcher = Matcher::new(graph, &scanned);
    let owners = attribute(&matcher, &units);

    let cross_dirs = selection.cross
        && selection.triple.as_ref().is_some_and(|triple| {
            let prefix = format!("{triple}/");
            units
                .iter()
                .any(|unit| unit.key.profile.starts_with(&prefix))
        });
    let count = graph.packages.len();
    let mut sizes = Sizes {
        packages: vec![0; count],
        build_scripts: vec![0; count],
        libraries: vec![0; count],
        library_builds: vec![0; count],
        dirs: scanned.clone(),
        outside_workspace,
        ..Sizes::default()
    };
    let mut libraries_per_profile: HashMap<(usize, &str), usize> = HashMap::new();
    for (unit, owner) in units.iter().zip(owners) {
        let package = match &owner {
            Owner::Package(package) => Some(*package),
            _ => None,
        };
        sizes.seen_profiles.insert(unit.key.profile.clone());
        // Measured for every unit, so that the total counts files shared by hard links once.
        let bytes: u64 = unit.paths.iter().map(|path| walker.size(path)).sum();
        sizes.total += bytes;
        let host_side = unit.evidence.kind == Kind::BuildScript
            || package.is_some_and(|p| {
                graph.packages[p].proc_macro || selection.host_packages.contains(&p)
            });
        if !selection.keeps(&unit.key.profile, cross_dirs, host_side) {
            continue;
        }
        sizes.profiles.insert(unit.key.profile.clone());
        match owner {
            Owner::Package(package) => {
                sizes.packages[package] += bytes;
                match unit.evidence.kind {
                    Kind::BuildScript => sizes.build_scripts[package] += bytes,
                    Kind::Library => {
                        sizes.libraries[package] += bytes;
                        *libraries_per_profile
                            .entry((package, unit.key.profile.as_str()))
                            .or_default() += 1;
                    }
                    Kind::Other => {}
                }
            }
            Owner::Name(name) => *sizes.by_name.entry(name).or_default() += bytes,
            Owner::Elsewhere => sizes.unattributed += bytes,
        }
    }
    for ((package, _), builds) in libraries_per_profile {
        sizes.library_builds[package] = sizes.library_builds[package].max(builds);
    }
    sizes.total += rest.iter().map(|path| walker.size(path)).sum::<u64>();
    sizes.total += directories.iter().map(|dir| walker.own(dir)).sum::<u64>();
    sizes.unreadable = walker.unreadable();
    Some(sizes)
}

impl Selection {
    /// Whether a unit in `profile` counts. `cross_dirs` tells that units of the cross target
    /// exist, which leaves the profile directories directly below the root to host builds.
    fn keeps(&self, profile: &str, cross_dirs: bool, host_side: bool) -> bool {
        let name = profile.rsplit('/').next().unwrap_or(profile);
        if self.profile.as_deref().is_some_and(|wanted| wanted != name) {
            return false;
        }
        let Some(triple) = &self.triple else {
            return true;
        };
        if profile
            .strip_prefix(triple.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
        {
            return true;
        }
        if profile.contains('/') {
            return false;
        }
        !cross_dirs || host_side
    }
}

/// The existing directories of `dirs`, leaving out those inside another one.
fn distinct_existing(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut canonical: Vec<PathBuf> = dirs
        .iter()
        .filter_map(|dir| dir.canonicalize().ok())
        .map(|dir| plain_path(&dir))
        .collect();
    canonical.sort_by_key(|dir| dir.components().count());
    let mut kept: Vec<PathBuf> = Vec::new();
    for dir in canonical {
        if !kept.iter().any(|outer| dir.starts_with(outer)) {
            kept.push(dir);
        }
    }
    kept
}

/// Reads the dep-info and fingerprint files of a unit.
fn inspect(paths: &[PathBuf], workspace_root: &Path) -> Evidence {
    let mut dep_infos = Vec::new();
    let mut fingerprints = Vec::new();
    for path in paths {
        if has_extension(path, "d") {
            dep_infos.push(path.clone());
            continue;
        }
        if !path.is_dir() {
            continue;
        }
        for (dir, wanted) in [
            (path.clone(), "dj"),
            (path.join("fingerprint"), "j"),
            (path.join("out"), "d"),
        ] {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let file = entry.path();
                if wanted.contains('d') && has_extension(&file, "d") {
                    dep_infos.push(file);
                } else if wanted.contains('j') && has_extension(&file, "json") {
                    fingerprints.push(file);
                }
            }
        }
    }
    dep_infos.sort();
    fingerprints.sort();

    let mut evidence = Evidence::default();
    let file_name = |file: &PathBuf| {
        file.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned()
    };
    let runs_build_script = fingerprints
        .iter()
        .any(|file| file_name(file).starts_with("run-"));
    for file in &fingerprints {
        let name = file_name(file);
        if name.starts_with("run-build-script") || name.starts_with("build-script") {
            evidence.kind = Kind::BuildScript;
        } else if name.starts_with("lib-") && evidence.kind == Kind::Other {
            evidence.kind = Kind::Library;
        }
        if let Ok(hash) = fs::read_to_string(file.with_extension("")) {
            evidence.fingerprints.push(hash.trim().to_owned());
        }
        let Some(json) = fs::read(file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        else {
            continue;
        };
        if evidence.version.is_none() {
            evidence.version = precalculated_version(&json);
        }
        if runs_build_script && evidence.build_script.is_none() {
            evidence.build_script = build_script_dependency(&json);
        }
    }
    // The output directory of a build script run can hold dep-info files of other tools.
    if !runs_build_script {
        evidence.sources = dep_infos
            .iter()
            .flat_map(|file| layout::dep_info_entries(file))
            .map(|source| {
                if source.is_absolute() {
                    source
                } else {
                    workspace_root.join(source)
                }
            })
            .collect();
    }
    evidence
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|ext| ext == extension)
}

/// The version stored as `{"local": [{"Precalculated": "1.0.109"}]}`. Path and git packages
/// store a modification time or a commit there, which are left out.
fn precalculated_version(fingerprint: &Value) -> Option<String> {
    fingerprint
        .get("local")?
        .as_array()?
        .iter()
        .find_map(|local| local.get("Precalculated")?.as_str())
        .filter(|text| is_version(text))
        .map(str::to_owned)
}

/// Whether `text` reads as `MAJOR.MINOR.PATCH` with optional pre-release and build parts.
fn is_version(text: &str) -> bool {
    let core = text.split(['-', '+']).next().unwrap_or_default();
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// The fingerprint hash of the build script unit, from a `deps` entry such as
/// `[2713742371683562785, "build_script_build", false, 13704521318843130195]`, written the
/// way Cargo writes it to the fingerprint file: the little endian bytes in hexadecimal.
fn build_script_dependency(fingerprint: &Value) -> Option<String> {
    fingerprint
        .get("deps")?
        .as_array()?
        .iter()
        .filter_map(Value::as_array)
        .find(|dep| dep.get(1).and_then(Value::as_str) == Some(BUILD_SCRIPT))
        .and_then(|dep| dep.last()?.as_u64())
        .map(|hash| format!("{:016x}", hash.swap_bytes()))
}

/// Lookup tables from paths and names to packages.
struct Matcher<'a> {
    graph: &'a Graph,
    /// Package directories, both as Cargo reports them and canonical.
    roots: HashMap<PathBuf, usize>,
    /// Packages by name with `-` replaced by `_`.
    names: HashMap<String, Vec<usize>>,
    /// Build directories, whose generated files belong to no package directory.
    scanned: Vec<PathBuf>,
}

/// The result of looking a unit up by its version.
enum ByVersion {
    One(usize),
    None,
    Several,
}

impl<'a> Matcher<'a> {
    fn new(graph: &'a Graph, scanned: &[PathBuf]) -> Self {
        let mut roots = HashMap::new();
        let mut names: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, package) in graph.packages.iter().enumerate() {
            if !package.root.as_os_str().is_empty() {
                roots.insert(plain_path(&package.root), index);
                if let Ok(canonical) = package.root.canonicalize() {
                    roots.entry(plain_path(&canonical)).or_insert(index);
                }
            }
            names
                .entry(normalize(&package.name))
                .or_default()
                .push(index);
        }
        Self {
            graph,
            roots,
            names,
            scanned: scanned.to_vec(),
        }
    }

    /// The package whose directory holds most of `sources`.
    fn by_sources(&self, sources: &[PathBuf]) -> Option<usize> {
        let mut votes: BTreeMap<usize, usize> = BTreeMap::new();
        for source in sources {
            let source = plain_path(source);
            if self.scanned.iter().any(|dir| source.starts_with(dir)) {
                continue;
            }
            if let Some(package) = source
                .ancestors()
                .skip(1)
                .find_map(|dir| self.roots.get(dir))
            {
                *votes.entry(*package).or_default() += 1;
            }
        }
        votes
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            .map(|(package, _)| package)
    }

    /// The package named `unit` whose `<name>-<version>` directory appears in `sources`, for
    /// sources read from another location than the one Cargo reports now.
    fn by_directory_name(&self, unit: &str, sources: &[PathBuf]) -> Option<usize> {
        let candidates = self.names.get(&normalize(unit))?;
        let found: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|&index| {
                let package = &self.graph.packages[index];
                let wanted = format!("{}-{}", package.name, package.version);
                sources.iter().take(1).any(|source| {
                    source
                        .components()
                        .any(|part| part.as_os_str() == wanted.as_str())
                })
            })
            .collect();
        match found.as_slice() {
            [package] => Some(*package),
            _ => None,
        }
    }

    /// Whether `unit` is the name of `package` or of one of its targets.
    fn names_unit(&self, package: usize, unit: &str) -> bool {
        let unit = normalize(unit);
        let package = &self.graph.packages[package];
        normalize(&package.name) == unit
            || package
                .targets
                .iter()
                .any(|target| normalize(target) == unit)
    }

    fn by_version(&self, unit: &str, version: &str) -> ByVersion {
        let Some(candidates) = self.names.get(&normalize(unit)) else {
            return ByVersion::None;
        };
        let mut found = candidates
            .iter()
            .copied()
            .filter(|&index| self.graph.packages[index].version == version);
        match (found.next(), found.next()) {
            (Some(package), None) => ByVersion::One(package),
            (None, _) => ByVersion::None,
            _ => ByVersion::Several,
        }
    }

    fn by_name(&self, unit: &str) -> Owner {
        match self.names.get(&normalize(unit)).map(Vec::as_slice) {
            Some([package]) => Owner::Package(*package),
            Some([first, ..]) => Owner::Name(self.graph.packages[*first].name.clone()),
            _ => Owner::Elsewhere,
        }
    }
}

fn normalize(name: &str) -> String {
    name.replace('-', "_")
}

/// Decides the owner of every unit. Dep-info sources decide first, then a version number
/// recorded in the fingerprint, then the build script unit that a run depends on, then the name.
fn attribute(matcher: &Matcher<'_>, units: &[Unit]) -> Vec<Owner> {
    let mut owners: Vec<Option<Owner>> = units
        .iter()
        .map(|unit| {
            let evidence = &unit.evidence;
            if !evidence.sources.is_empty() {
                // Sources of another workspace or of a removed member can lie below a package
                // of this graph, so the package also has to carry the name of the unit.
                let found = matcher
                    .by_sources(&evidence.sources)
                    .filter(|&package| matcher.names_unit(package, &unit.key.name))
                    .or_else(|| matcher.by_directory_name(&unit.key.name, &evidence.sources));
                return Some(found.map_or(Owner::Elsewhere, Owner::Package));
            }
            match evidence
                .version
                .as_deref()
                .map(|version| matcher.by_version(&unit.key.name, version))
            {
                Some(ByVersion::One(package)) => Some(Owner::Package(package)),
                Some(ByVersion::None) => Some(Owner::Elsewhere),
                Some(ByVersion::Several) | None => None,
            }
        })
        .collect();

    let mut by_fingerprint: HashMap<&str, Owner> = HashMap::new();
    for (unit, owner) in units.iter().zip(&owners) {
        if let Some(owner) = owner {
            for hash in &unit.evidence.fingerprints {
                by_fingerprint.insert(hash.as_str(), owner.clone());
            }
        }
    }
    for (unit, owner) in units.iter().zip(owners.iter_mut()) {
        if owner.is_some() {
            continue;
        }
        let linked = unit
            .evidence
            .build_script
            .as_deref()
            .and_then(|hash| by_fingerprint.get(hash))
            .cloned();
        *owner = Some(linked.unwrap_or_else(|| matcher.by_name(&unit.key.name)));
    }
    owners
        .into_iter()
        .map(|owner| owner.unwrap_or(Owner::Elsewhere))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use serde_json::json;

    use super::{Selection, Sizes, is_version, measure};
    use crate::deps::graph::Graph;
    use crate::deps::graph::tests::metadata;

    const CRATES: Option<&str> = Some("registry+https://github.com/rust-lang/crates.io-index");
    const GIT: Option<&str> = Some("git+https://example.com/dup?branch=main#0123abcd");
    const LIB_V1: &str = "1111111111111111";
    const LIB_V2: &str = "2222222222222222";
    const SCRIPT_V1: &str = "3333333333333333";
    const RUN_V1: &str = "4444444444444444";
    const STALE: &str = "5555555555555555";
    const MEMBER: &str = "6666666666666666";
    /// Fingerprint hash 0x0102030405060708 as Cargo writes it to a fingerprint file.
    const SCRIPT_FINGERPRINT: &str = "0807060504030201";
    const SCRIPT_FINGERPRINT_DECIMAL: u64 = 0x0102_0304_0506_0708;

    fn write(path: &Path, bytes: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![1u8; bytes]).unwrap();
    }

    fn text(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn dep_info(path: &Path, sources: &[&Path]) {
        let list: Vec<String> = sources
            .iter()
            .map(|source| source.display().to_string())
            .collect();
        text(path, &format!("{}: {}\n", path.display(), list.join(" ")));
    }

    /// The member `app` with two versions of `dup`. Version 1 comes from git, version 2 from
    /// crates.io. Package directories live below `src`, the workspace root is `src/app-0.1.0`.
    fn graph(src: &Path) -> Graph {
        let mut value = metadata(
            &[
                ("app", "0.1.0", None),
                ("dup", "1.0.0", GIT),
                ("dup", "2.0.0", CRATES),
            ],
            &["app"],
            &[
                ("app", "dup@1.0.0", "normal"),
                ("app", "dup@2.0.0", "normal"),
            ],
        );
        for package in value["packages"].as_array_mut().unwrap() {
            let dir = format!(
                "{}-{}",
                package["name"].as_str().unwrap(),
                package["version"].as_str().unwrap()
            );
            package["manifest_path"] = src
                .join(dir)
                .join("Cargo.toml")
                .display()
                .to_string()
                .into();
        }
        Graph::parse(&value, None).unwrap()
    }

    fn measured(graph: &Graph, build: &Path, root: &Path) -> Sizes {
        measure(graph, &[build.to_path_buf()], root, &Selection::default()).unwrap()
    }

    fn of(graph: &Graph, sizes: &Sizes, name: &str, version: &str) -> u64 {
        let index = graph
            .packages
            .iter()
            .position(|p| p.name == name && p.version == version)
            .unwrap();
        sizes.packages[index]
    }

    #[test]
    fn attributes_layout_v2_units_by_version_and_link() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let root = src.join("app-0.1.0");
        let build = temp.path().join("target");
        let graph = graph(&src);
        write(&build.join("debug/.cargo-lock"), 0);
        let unit = |name: &str, hash: &str| build.join("debug/build").join(name).join(hash);

        dep_info(
            &unit("dup", LIB_V1).join("out/dup-x.d"),
            &[&src.join("dup-1.0.0/src/lib.rs")],
        );
        write(&unit("dup", LIB_V1).join("out/libdup.rlib"), 100_000);
        text(&unit("dup", LIB_V1).join("fingerprint/lib-dup.json"), "{}");
        dep_info(
            &unit("dup", LIB_V2).join("out/dup-x.d"),
            &[&src.join("dup-2.0.0/src/lib.rs")],
        );
        write(&unit("dup", LIB_V2).join("out/libdup.rlib"), 300_000);
        dep_info(
            &unit("dup", SCRIPT_V1).join("out/build_script_build.d"),
            &[&src.join("dup-1.0.0/build.rs")],
        );
        text(
            &unit("dup", SCRIPT_V1).join("fingerprint/build-script-build-script-build.json"),
            "{}",
        );
        text(
            &unit("dup", SCRIPT_V1).join("fingerprint/build-script-build-script-build"),
            SCRIPT_FINGERPRINT,
        );
        // A git package records its commit, which is not a version and must not stop the link.
        let run = json!({
            "local": [{"Precalculated": "0123abcd"}],
            "deps": [[1, "build_script_build", false, SCRIPT_FINGERPRINT_DECIMAL]],
        });
        text(
            &unit("dup", RUN_V1).join("fingerprint/run-build-script-build-script-build.json"),
            &run.to_string(),
        );
        write(&unit("dup", RUN_V1).join("out/generated.a"), 500_000);
        dep_info(
            &unit("dup", STALE).join("out/dup-x.d"),
            &[&src.join("dup-0.9.0/src/lib.rs")],
        );
        write(&unit("dup", STALE).join("out/libdup.rlib"), 700_000);
        dep_info(
            &unit("app", MEMBER).join("out/app-x.d"),
            &[Path::new("src/lib.rs")],
        );
        write(&unit("app", MEMBER).join("out/libapp.rlib"), 200_000);
        // A removed member, or a member of another workspace, compiled from the same relative path.
        dep_info(
            &unit("gone", MEMBER).join("out/gone-x.d"),
            &[Path::new("src/lib.rs")],
        );
        write(&unit("gone", MEMBER).join("out/libgone.rlib"), 50_000);

        let sizes = measured(&graph, &build, &root);
        let v1 = of(&graph, &sizes, "dup", "1.0.0");
        assert!((600_000..700_000).contains(&v1), "version 1 had {v1}");
        let v2 = of(&graph, &sizes, "dup", "2.0.0");
        assert!((300_000..400_000).contains(&v2), "version 2 had {v2}");
        let app = of(&graph, &sizes, "app", "0.1.0");
        assert!((200_000..300_000).contains(&app), "member had {app}");
        let dup1 = graph
            .packages
            .iter()
            .position(|p| p.version == "1.0.0")
            .unwrap();
        assert!(
            sizes.build_scripts[dup1] >= 500_000,
            "build script had {}",
            sizes.build_scripts[dup1]
        );
        assert_eq!(sizes.library_builds[dup1], 1);
        assert!(sizes.by_name.is_empty());
        assert!(
            (750_000..850_000).contains(&sizes.unattributed),
            "unattributed {}",
            sizes.unattributed
        );
        assert!(sizes.total >= sizes.packages.iter().sum::<u64>() + sizes.unattributed);
    }

    #[test]
    fn attributes_legacy_units_and_falls_back_to_the_name() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let build = temp.path().join("target");
        let graph = graph(&src);
        let profile = build.join("debug");

        dep_info(
            &profile.join(format!("deps/dup-{LIB_V1}.d")),
            &[&src.join("dup-1.0.0/src/lib.rs")],
        );
        write(&profile.join(format!("deps/libdup-{LIB_V1}.rlib")), 100_000);
        write(
            &profile.join(format!(".fingerprint/dup-{LIB_V1}/lib-dup.json")),
            10,
        );
        dep_info(
            &profile.join(format!("deps/dup-{LIB_V2}.d")),
            &[&src.join("dup-2.0.0/src/lib.rs")],
        );
        write(&profile.join(format!("deps/libdup-{LIB_V2}.rlib")), 300_000);
        write(
            &profile.join(format!(".fingerprint/dup-{LIB_V2}/lib-dup.json")),
            10,
        );
        text(
            &profile.join(format!(
                ".fingerprint/dup-{RUN_V1}/run-build-script-build-script-build.json"
            )),
            r#"{"local":[{"Precalculated":"2.0.0"}],"deps":[]}"#,
        );
        write(
            &profile.join(format!("build/dup-{RUN_V1}/out/generated.a")),
            500_000,
        );
        write(
            &profile.join(format!("build/dup-{STALE}/out/unknown.bin")),
            200_000,
        );

        let sizes = measured(&graph, &build, &src);
        let v2 = of(&graph, &sizes, "dup", "2.0.0");
        assert!((800_000..900_000).contains(&v2), "version 2 had {v2}");
        let by_name: u64 = sizes.by_name.values().sum();
        assert!(
            (200_000..300_000).contains(&by_name),
            "by name had {by_name}"
        );
    }

    #[test]
    fn keeps_the_units_of_the_chosen_triple_and_profile() {
        let selection = Selection {
            triple: Some("x86_64-pc-windows-msvc".to_owned()),
            cross: true,
            profile: Some("release".to_owned()),
            host_packages: Default::default(),
        };
        assert!(selection.keeps("x86_64-pc-windows-msvc/release", true, false));
        assert!(!selection.keeps("x86_64-pc-windows-msvc/debug", true, false));
        assert!(!selection.keeps("wasm32-unknown-unknown/release", true, false));
        assert!(
            !selection.keeps("release", true, false),
            "a host build of a target crate"
        );
        assert!(
            selection.keeps("release", true, true),
            "a host build that a build script needs"
        );
        assert!(
            selection.keeps("release", false, false),
            "no cross builds exist"
        );
    }

    #[test]
    fn reads_only_version_numbers_from_precalculated_fingerprints() {
        assert!(is_version("1.0.109"));
        assert!(is_version("0.9.34+deprecated"));
        assert!(!is_version("0123abcd"));
        assert!(!is_version("1700000000.123456789s"));
    }
}
