//! Attribution of the compiled units of a build directory to packages of the resolved graph.
//!
//! Both build directory layouts hold the same evidence of what a unit was compiled from.
//! The dep-info file of a library or build script lists the source files of the package, which
//! sit below the directory of its manifest. Units that run a build script have no dep-info file.
//! Their fingerprint names the build script unit they ran, and for registry packages without
//! `rerun-if-changed` paths it also records the version. Units without any of this evidence
//! are attributed by name when only one resolved package has that name.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::graph::Graph;
use crate::disk::Walker;
use crate::layout::{self, UnitKey};

/// Unit name that Cargo gives to build scripts in fingerprints.
const BUILD_SCRIPT: &str = "build_script_build";

/// Disk usage of the compiled units of each package.
#[derive(Debug, Default)]
pub struct Sizes {
    /// Bytes per package, indexed like `Graph::packages`.
    pub packages: Vec<u64>,
    /// Bytes of units whose name belongs to several resolved packages and whose version could
    /// not be read, keyed by package name.
    pub by_name: BTreeMap<String, u64>,
    /// Entries that could not be read while measuring.
    pub unreadable: u64,
}

/// Evidence about the package of one unit.
#[derive(Debug, Default)]
struct Evidence {
    /// Source files from dep-info files.
    sources: Vec<PathBuf>,
    /// Version recorded as a precalculated fingerprint.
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

/// Measures the units below the existing directories of `dirs` and attributes them to packages.
/// Returns `None` when no directory exists.
pub fn measure(graph: &Graph, dirs: &[PathBuf]) -> Option<Sizes> {
    let scanned = distinct_existing(dirs);
    if scanned.is_empty() {
        return None;
    }
    let mut walker = Walker::new();
    let mut units: Vec<(UnitKey, Vec<PathBuf>, Evidence)> = Vec::new();
    for dir in &scanned {
        for (key, paths) in layout::classify(dir, &mut walker).units {
            let evidence = inspect(&paths);
            units.push((key, paths, evidence));
        }
    }
    let matcher = Matcher::new(graph, &scanned);
    let owners = attribute(&matcher, &units);

    let mut sizes = Sizes {
        packages: vec![0; graph.packages.len()],
        ..Sizes::default()
    };
    for ((_, paths, _), owner) in units.iter().zip(owners) {
        let mut bytes = || paths.iter().map(|path| walker.size(path)).sum::<u64>();
        match owner {
            Owner::Package(package) => sizes.packages[package] += bytes(),
            Owner::Name(name) => *sizes.by_name.entry(name).or_default() += bytes(),
            Owner::Elsewhere => {}
        }
    }
    sizes.unreadable = walker.unreadable();
    Some(sizes)
}

/// The existing directories of `dirs`, leaving out those inside another one.
fn distinct_existing(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut canonical: Vec<PathBuf> = dirs.iter().filter_map(|dir| dir.canonicalize().ok()).collect();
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
fn inspect(paths: &[PathBuf]) -> Evidence {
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
        for (dir, wanted) in [(path.clone(), "dj"), (path.join("fingerprint"), "j"), (path.join("out"), "d")] {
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
    let runs_build_script = fingerprints.iter().any(|file| {
        file.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("run-"))
    });
    for file in &fingerprints {
        if let Ok(hash) = fs::read_to_string(file.with_extension("")) {
            evidence.fingerprints.push(hash.trim().to_owned());
        }
        let Some(json) = fs::read(file).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) else {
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
        evidence.sources = dep_infos.iter().flat_map(|file| layout::dep_info_paths(file)).collect();
    }
    evidence
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|ext| ext == extension)
}

/// The version stored as `{"local": [{"Precalculated": "1.0.109"}]}`.
fn precalculated_version(fingerprint: &Value) -> Option<String> {
    fingerprint
        .get("local")?
        .as_array()?
        .iter()
        .find_map(|local| local.get("Precalculated")?.as_str())
        .map(str::to_owned)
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

impl<'a> Matcher<'a> {
    fn new(graph: &'a Graph, scanned: &[PathBuf]) -> Self {
        let mut roots = HashMap::new();
        let mut names: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, package) in graph.packages.iter().enumerate() {
            roots.insert(package.root.clone(), index);
            if let Ok(canonical) = package.root.canonicalize() {
                roots.entry(canonical).or_insert(index);
            }
            names.entry(normalize(&package.name)).or_default().push(index);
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
            if self.scanned.iter().any(|dir| source.starts_with(dir)) {
                continue;
            }
            if let Some(package) = source.ancestors().skip(1).find_map(|dir| self.roots.get(dir)) {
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
        let mut found: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|&index| {
                let package = &self.graph.packages[index];
                let wanted = format!("{}-{}", package.name, package.version);
                sources
                    .iter()
                    .take(1)
                    .any(|source| source.components().any(|part| part.as_os_str() == wanted.as_str()))
            })
            .collect();
        found.dedup();
        (found.len() == 1).then(|| found[0])
    }

    /// The package named `unit` at `version`, when exactly one package matches.
    fn by_version(&self, unit: &str, version: &str) -> Option<usize> {
        let candidates = self.names.get(&normalize(unit))?;
        let mut found = candidates
            .iter()
            .copied()
            .filter(|&index| self.graph.packages[index].version == version);
        match (found.next(), found.next()) {
            (Some(package), None) => Some(package),
            _ => None,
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

/// Decides the owner of every unit.
fn attribute(matcher: &Matcher<'_>, units: &[(UnitKey, Vec<PathBuf>, Evidence)]) -> Vec<Owner> {
    let mut owners: Vec<Option<Owner>> = units
        .iter()
        .map(|(key, _, evidence)| {
            if !evidence.sources.is_empty() {
                let found = matcher
                    .by_sources(&evidence.sources)
                    .or_else(|| matcher.by_directory_name(&key.name, &evidence.sources));
                return Some(found.map_or(Owner::Elsewhere, Owner::Package));
            }
            if let Some(version) = &evidence.version {
                return Some(matcher.by_version(&key.name, version).map_or(Owner::Elsewhere, Owner::Package));
            }
            None
        })
        .collect();

    let mut by_fingerprint: HashMap<&str, Owner> = HashMap::new();
    for ((_, _, evidence), owner) in units.iter().zip(&owners) {
        if let Some(owner) = owner {
            for hash in &evidence.fingerprints {
                by_fingerprint.insert(hash.as_str(), owner.clone());
            }
        }
    }
    for ((key, _, evidence), owner) in units.iter().zip(owners.iter_mut()) {
        if owner.is_some() {
            continue;
        }
        let linked = evidence
            .build_script
            .as_deref()
            .and_then(|hash| by_fingerprint.get(hash))
            .cloned();
        *owner = Some(linked.unwrap_or_else(|| matcher.by_name(&key.name)));
    }
    owners.into_iter().map(|owner| owner.unwrap_or(Owner::Elsewhere)).collect()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::measure;
    use crate::deps::graph::Graph;
    use crate::deps::graph::tests::metadata;

    const CRATES: Option<&str> = Some("registry+https://github.com/rust-lang/crates.io-index");
    const LIB_V1: &str = "1111111111111111";
    const LIB_V2: &str = "2222222222222222";
    const SCRIPT_V1: &str = "3333333333333333";
    const RUN_V1: &str = "4444444444444444";
    const STALE: &str = "5555555555555555";
    /// Fingerprint hash 0x0102030405060708 as Cargo writes it to a fingerprint file.
    const SCRIPT_FINGERPRINT: &str = "0807060504030201";
    const SCRIPT_FINGERPRINT_DECIMAL: u64 = 0x0102_0304_0506_0708;

    fn write(path: &Path, bytes: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![1u8; bytes]).unwrap();
    }

    fn dep_info(path: &Path, sources: &[&Path]) {
        let list: Vec<String> = sources.iter().map(|source| source.display().to_string()).collect();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("{}: {}\n", path.display(), list.join(" "))).unwrap();
    }

    /// Two versions of `dup` with a build script for version 1, plus a stale unit of a version
    /// that is no longer resolved. Package directories live below `src`.
    fn graph(src: &Path) -> Graph {
        let mut value = metadata(
            &[("app", "0.1.0", None), ("dup", "1.0.0", CRATES), ("dup", "2.0.0", CRATES)],
            &["app"],
            &[("app", "dup@1.0.0", "normal"), ("app", "dup@2.0.0", "normal")],
        );
        for package in value["packages"].as_array_mut().unwrap() {
            let dir = format!("{}-{}", package["name"].as_str().unwrap(), package["version"].as_str().unwrap());
            package["manifest_path"] = src.join(dir).join("Cargo.toml").display().to_string().into();
        }
        Graph::parse(&value, None).unwrap()
    }

    fn sizes_by_version(graph: &Graph, build: &Path) -> (u64, u64, u64) {
        let sizes = measure(graph, &[build.to_path_buf()]).unwrap();
        let of = |version: &str| {
            let index = graph.packages.iter().position(|p| p.name == "dup" && p.version == version).unwrap();
            sizes.packages[index]
        };
        (of("1.0.0"), of("2.0.0"), sizes.by_name.values().sum())
    }

    #[test]
    fn attributes_layout_v2_units_by_version() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let build = temp.path().join("target");
        let graph = graph(&src);
        write(&build.join("debug/.cargo-lock"), 0);
        let unit = |hash: &str| build.join("debug/build/dup").join(hash);

        dep_info(&unit(LIB_V1).join("out/dup-x.d"), &[&src.join("dup-1.0.0/src/lib.rs")]);
        write(&unit(LIB_V1).join("out/libdup.rlib"), 100_000);
        dep_info(&unit(LIB_V2).join("out/dup-x.d"), &[&src.join("dup-2.0.0/src/lib.rs")]);
        write(&unit(LIB_V2).join("out/libdup.rlib"), 300_000);
        dep_info(&unit(SCRIPT_V1).join("out/build_script_build.d"), &[&src.join("dup-1.0.0/build.rs")]);
        write(&unit(SCRIPT_V1).join("fingerprint/build-script-build-script-build.json"), 10);
        fs::write(unit(SCRIPT_V1).join("fingerprint/build-script-build-script-build"), SCRIPT_FINGERPRINT).unwrap();
        fs::write(
            unit(RUN_V1).join("fingerprint/run-build-script-build-script-build.json").tap_parent(),
            format!(r#"{{"local":[{{"RerunIfChanged":{{"paths":["build.rs"]}}}}],"deps":[[1,"build_script_build",false,{SCRIPT_FINGERPRINT_DECIMAL}]]}}"#),
        )
        .unwrap();
        write(&unit(RUN_V1).join("out/generated.a"), 500_000);
        dep_info(&unit(STALE).join("out/dup-x.d"), &[&src.join("dup-0.9.0/src/lib.rs")]);
        write(&unit(STALE).join("out/libdup.rlib"), 700_000);

        let (v1, v2, by_name) = sizes_by_version(&graph, &build);
        assert!((600_000..700_000).contains(&v1), "version 1 had {v1}");
        assert!((300_000..400_000).contains(&v2), "version 2 had {v2}");
        assert_eq!(by_name, 0);
    }

    #[test]
    fn attributes_legacy_units_and_falls_back_to_the_name() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        let build = temp.path().join("target");
        let graph = graph(&src);
        let profile = build.join("debug");

        dep_info(&profile.join(format!("deps/dup-{LIB_V1}.d")), &[&src.join("dup-1.0.0/src/lib.rs")]);
        write(&profile.join(format!("deps/libdup-{LIB_V1}.rlib")), 100_000);
        write(&profile.join(format!(".fingerprint/dup-{LIB_V1}/lib-dup.json")), 10);
        dep_info(&profile.join(format!("deps/dup-{LIB_V2}.d")), &[&src.join("dup-2.0.0/src/lib.rs")]);
        write(&profile.join(format!("deps/libdup-{LIB_V2}.rlib")), 300_000);
        write(&profile.join(format!(".fingerprint/dup-{LIB_V2}/lib-dup.json")), 10);
        fs::write(
            profile.join(format!(".fingerprint/dup-{RUN_V1}/run-build-script-build-script-build.json")).tap_parent(),
            r#"{"local":[{"Precalculated":"1.0.0"}],"deps":[]}"#,
        )
        .unwrap();
        write(&profile.join(format!("build/dup-{RUN_V1}/out/generated.a")), 500_000);
        write(&profile.join(format!("build/dup-{STALE}/out/unknown.bin")), 200_000);

        let (v1, v2, by_name) = sizes_by_version(&graph, &build);
        assert!((600_000..700_000).contains(&v1), "version 1 had {v1}");
        assert!((300_000..400_000).contains(&v2), "version 2 had {v2}");
        assert!((200_000..300_000).contains(&by_name), "by name had {by_name}");
    }

    trait TapParent {
        fn tap_parent(self) -> Self;
    }

    impl TapParent for std::path::PathBuf {
        /// Creates the parent directory of the path and returns the path.
        fn tap_parent(self) -> Self {
            fs::create_dir_all(self.parent().unwrap()).unwrap();
            self
        }
    }
}
