//! Classification of the contents of a Cargo build directory.
//!
//! Cargo has two on-disk layouts. The legacy layout keeps compiled units in
//! `<profile>/deps`, `<profile>/.fingerprint` and `<profile>/build/<name>-<hash>`.
//! Layout v2 keeps one directory per unit at `<profile>/build/<name>/<hash>`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use crate::disk::{Child, Walker};

/// Number of hexadecimal digits in the metadata hash Cargo appends to unit names.
const HASH_LEN: usize = 16;

/// Greatest number of directory levels between the scanned root and a profile directory,
/// as in `<root>/<target-dir>/<triple>/<profile>`.
const MAX_PROFILE_DEPTH: usize = 3;

/// Marker entries that identify a profile directory such as `target/debug`.
const PROFILE_MARKERS: [&str; 5] = [
    ".cargo-lock",
    ".fingerprint",
    "build",
    "deps",
    "incremental",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layout {
    Legacy,
    V2,
}

/// Identity of a compiled unit. Units of registry crates have the same key in every worktree.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnitKey {
    /// Profile directory relative to the scanned root, for example `debug` or `x86_64-unknown-linux-gnu/release`.
    pub profile: String,
    pub name: String,
    pub hash: String,
}

/// Disk usage of one scanned directory.
#[derive(Debug, Default)]
pub struct DirUsage {
    pub total: u64,
    pub units: BTreeMap<UnitKey, u64>,
    pub incremental: u64,
    pub layouts: BTreeSet<Layout>,
}

impl DirUsage {
    /// Adds the usage of another directory that belongs to the same workspace.
    pub fn merge(&mut self, other: DirUsage) {
        self.total += other.total;
        self.incremental += other.incremental;
        for (key, bytes) in other.units {
            *self.units.entry(key).or_default() += bytes;
        }
        self.layouts.extend(other.layouts);
    }
}

/// The paths below a build directory sorted by what they are.
#[derive(Debug, Default)]
pub struct Classification {
    pub units: BTreeMap<UnitKey, Vec<PathBuf>>,
    pub incremental: Vec<PathBuf>,
    /// Directories that only hold other classified entries, listed for their own allocation.
    pub directories: Vec<PathBuf>,
    /// Entries that belong to no unit, such as final artifacts and lock files.
    pub other: Vec<PathBuf>,
    pub layouts: BTreeSet<Layout>,
}

/// Measures everything below `root` and attributes it to units where possible.
pub fn scan(root: &Path, walker: &mut Walker) -> DirUsage {
    let classification = classify(root, walker);
    let mut usage = DirUsage {
        layouts: classification.layouts,
        ..DirUsage::default()
    };
    for dir in &classification.directories {
        usage.total += walker.own(dir);
    }
    for (key, paths) in classification.units {
        let bytes = walker.size_unit(&paths);
        usage.total += bytes;
        usage.units.insert(key, bytes);
    }
    for path in &classification.incremental {
        let bytes = walker.size(path);
        usage.incremental += bytes;
        usage.total += bytes;
    }
    for path in &classification.other {
        usage.total += walker.size(path);
    }
    usage
}

/// Sorts the entries below `root` into units, incremental data and everything else.
/// Only directory listings are read, no sizes are measured.
pub fn classify(root: &Path, walker: &mut Walker) -> Classification {
    let mut scanner = Scanner {
        walker,
        found: Classification::default(),
    };
    scanner.directory(root, "", 0);
    scanner.found
}

struct Scanner<'a> {
    walker: &'a mut Walker,
    found: Classification,
}

#[derive(Default)]
struct LegacyUnit {
    name: Option<String>,
    named_by_directory: bool,
    paths: Vec<PathBuf>,
}

impl Scanner<'_> {
    /// Looks for profile directories below `dir`, which sits `depth` levels below the root.
    fn directory(&mut self, dir: &Path, relative: &str, depth: usize) {
        self.found.directories.push(dir.to_path_buf());
        for child in self.walker.children(dir) {
            let name = if relative.is_empty() {
                child.name.clone()
            } else {
                format!("{relative}/{}", child.name)
            };
            if !child.is_dir {
                self.found.other.push(child.path);
            } else if is_profile_root(&child.path) {
                self.profile(&name, &child.path);
            } else if depth + 1 < MAX_PROFILE_DEPTH {
                self.directory(&child.path, &name, depth + 1);
            } else {
                self.found.other.push(child.path);
            }
        }
    }

    fn profile(&mut self, profile: &str, dir: &Path) {
        self.found.directories.push(dir.to_path_buf());
        let mut legacy: BTreeMap<String, LegacyUnit> = BTreeMap::new();
        for child in self.walker.children(dir) {
            match (child.name.as_str(), child.is_dir) {
                ("incremental", true) => self.found.incremental.push(child.path),
                (".fingerprint", true) => {
                    self.found.directories.push(child.path.clone());
                    self.found.layouts.insert(Layout::Legacy);
                    for entry in self.walker.children(&child.path) {
                        self.legacy_directory(&mut legacy, entry);
                    }
                }
                ("deps", true) => {
                    self.found.directories.push(child.path.clone());
                    self.found.layouts.insert(Layout::Legacy);
                    for entry in self.walker.children(&child.path) {
                        match split_hash(&entry.name) {
                            Some(parts) => {
                                let unit = legacy.entry(parts.hash.to_owned()).or_default();
                                let dep_info = parts.rest == ".d";
                                if !unit.named_by_directory && (dep_info || unit.name.is_none()) {
                                    unit.name = Some(artifact_crate_name(&parts).to_owned());
                                }
                                unit.paths.push(entry.path);
                            }
                            None => self.found.other.push(entry.path),
                        }
                    }
                }
                ("build", true) => {
                    self.found.directories.push(child.path.clone());
                    for entry in self.walker.children(&child.path) {
                        self.build_entry(profile, &mut legacy, entry);
                    }
                }
                ("examples", true) => {
                    // Entries sort after `.fingerprint`, so every legacy unit is known here.
                    // Files named after a known unit hash belong to that unit, uplifted copies
                    // without a hash stay unattributed.
                    self.found.directories.push(child.path.clone());
                    for entry in self.walker.children(&child.path) {
                        match split_hash(&entry.name).and_then(|parts| legacy.get_mut(parts.hash)) {
                            Some(unit) => unit.paths.push(entry.path),
                            None => self.found.other.push(entry.path),
                        }
                    }
                }
                _ => self.found.other.push(child.path),
            }
        }
        for (hash, unit) in legacy {
            let key = UnitKey {
                profile: profile.to_owned(),
                name: unit.name.unwrap_or_else(|| "unknown".to_owned()),
                hash,
            };
            self.found.units.entry(key).or_default().extend(unit.paths);
        }
    }

    /// Handles an entry of `.fingerprint` or a legacy build script directory, named `<name>-<hash>`.
    fn legacy_directory(&mut self, legacy: &mut BTreeMap<String, LegacyUnit>, entry: Child) {
        match split_hash(&entry.name) {
            Some(parts) if entry.is_dir && parts.rest.is_empty() => {
                let unit = legacy.entry(parts.hash.to_owned()).or_default();
                unit.name = Some(parts.name.to_owned());
                unit.named_by_directory = true;
                unit.paths.push(entry.path);
            }
            _ => self.found.other.push(entry.path),
        }
    }

    /// Handles an entry of `build`, either `<name>-<hash>` (legacy) or `<name>/<hash>` (v2).
    fn build_entry(
        &mut self,
        profile: &str,
        legacy: &mut BTreeMap<String, LegacyUnit>,
        entry: Child,
    ) {
        if !entry.is_dir {
            self.found.other.push(entry.path);
            return;
        }
        if let Some(parts) = split_hash(&entry.name) {
            if parts.rest.is_empty() {
                self.found.layouts.insert(Layout::Legacy);
                self.legacy_directory(legacy, entry);
                return;
            }
        }
        self.found.directories.push(entry.path.clone());
        for unit_dir in self.walker.children(&entry.path) {
            if unit_dir.is_dir && is_hash(&unit_dir.name) {
                self.found.layouts.insert(Layout::V2);
                let key = UnitKey {
                    profile: profile.to_owned(),
                    name: entry.name.clone(),
                    hash: unit_dir.name.clone(),
                };
                self.found.units.entry(key).or_default().push(unit_dir.path);
            } else {
                self.found.other.push(unit_dir.path);
            }
        }
    }
}

/// Whether `dir` looks like the root of a Cargo target or build directory.
pub fn looks_like_build_dir(dir: &Path) -> bool {
    if dir.join(".rustc_info.json").is_file() {
        return true;
    }
    if !dir.join("CACHEDIR.TAG").is_file() {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.filter_map(Result::ok).any(|entry| {
        entry.file_type().is_ok_and(|kind| kind.is_dir()) && is_profile_root(&entry.path())
    })
}

/// Reads the source files listed in the dep-info files that sit next to the final artifacts
/// of each profile. Build directories that hold only intermediate artifacts
/// have no such files and yield nothing. Every file is read in full, and one that cannot be
/// read is an error, because a partial list can miss a project that uses the directory.
pub fn source_hints(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut hints = BTreeSet::new();
    let inside = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    for profile in profile_roots(root) {
        for entry in fs::read_dir(&profile)? {
            let entry = entry?;
            let file = entry.path();
            if !entry.file_type()?.is_file() || file.extension().is_none_or(|ext| ext != "d") {
                continue;
            }
            // Files that a build script generated into the build directory itself say nothing
            // about where the sources are, and exist as long as the directory does.
            hints.extend(
                dep_info_sources(&file)?
                    .into_iter()
                    .filter(|source| !source.starts_with(root) && !source.starts_with(&inside)),
            );
        }
    }
    Ok(hints.into_iter().collect())
}

fn collect_profile_roots(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect();
    children.sort();
    for child in children {
        if is_profile_root(&child) {
            found.push(child);
        } else if depth + 1 < MAX_PROFILE_DEPTH {
            collect_profile_roots(&child, depth + 1, found);
        }
    }
}

/// The crate name of a file in `deps`. Libraries carry a `lib` prefix that the crate name
/// does not have, dep-info files and other artifacts carry the crate name as it is.
fn artifact_crate_name<'a>(parts: &NameParts<'a>) -> &'a str {
    const LIBRARY_EXTENSIONS: [&str; 5] = [".rlib", ".rmeta", ".so", ".dylib", ".a"];
    let library = LIBRARY_EXTENSIONS.contains(&parts.rest);
    match parts.name.strip_prefix("lib") {
        Some(name) if library && !name.is_empty() => name,
        _ => parts.name,
    }
}

/// Whether `dir`, followed if it is a symlink, looks like a profile directory such as
/// `target/debug`.
pub fn is_profile_dir(dir: &Path) -> bool {
    fs::metadata(dir).is_ok_and(|meta| meta.is_dir()) && is_profile_root(dir)
}

fn is_profile_root(dir: &Path) -> bool {
    PROFILE_MARKERS
        .iter()
        .any(|marker| fs::symlink_metadata(dir.join(marker)).is_ok())
}

fn is_hash(text: &str) -> bool {
    text.len() == HASH_LEN
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A file or directory name split around a unit hash.
#[derive(Debug, PartialEq, Eq)]
struct NameParts<'a> {
    name: &'a str,
    hash: &'a str,
    /// Everything after the hash, empty or starting with a dot.
    rest: &'a str,
}

/// Splits names such as `libserde-0123456789abcdef.rlib` into name, hash and extension.
fn split_hash(file_name: &str) -> Option<NameParts<'_>> {
    let bytes = file_name.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'-' {
            continue;
        }
        let hash_end = index + 1 + HASH_LEN;
        let Some(hash) = file_name
            .get(index + 1..hash_end)
            .filter(|text| is_hash(text))
        else {
            continue;
        };
        if hash_end == bytes.len() || bytes[hash_end] == b'.' {
            return Some(NameParts {
                name: &file_name[..index],
                hash,
                rest: &file_name[hash_end..],
            });
        }
    }
    None
}

/// Profile directories below `root`, such as `debug` or `x86_64-unknown-linux-gnu/release`.
pub fn profile_roots(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    collect_profile_roots(root, 0, &mut found);
    found
}

/// The unit hash in a file name such as `serde-0123456789abcdef.d`.
pub fn unit_hash(file_name: &str) -> Option<&str> {
    split_hash(file_name).map(|parts| parts.hash)
}

/// Returns the source files listed on the first line of a dep-info file, without those that
/// belong to a registry, a git checkout or the Rust toolchain.
fn dep_info_sources(path: &Path) -> io::Result<Vec<PathBuf>> {
    Ok(read_dep_info(path)?
        .into_iter()
        .filter(|source| source.is_absolute() && !is_external_source(source))
        .collect())
}

/// Returns every absolute source path listed on the first line of a dep-info file.
pub fn dep_info_paths(path: &Path) -> Vec<PathBuf> {
    dep_info_entries(path)
        .into_iter()
        .filter(|source| source.is_absolute())
        .collect()
}

/// Returns every path listed on the first line of a dep-info file. Cargo compiles workspace
/// members from the workspace root, so their sources are relative to it. A file that cannot
/// be read lists nothing.
pub fn dep_info_entries(path: &Path) -> Vec<PathBuf> {
    read_dep_info(path).unwrap_or_default()
}

fn read_dep_info(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut line = String::new();
    BufReader::new(fs::File::open(path)?).read_line(&mut line)?;
    let Some((_, sources)) = line.split_once(": ") else {
        return Ok(Vec::new());
    };
    let mut paths = Vec::new();
    let mut current = String::new();
    let mut chars = sources.trim_end().chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&' ') => {
                current.push(' ');
                chars.next();
            }
            ' ' => paths.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    paths.push(current);
    Ok(paths
        .into_iter()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .collect())
}

/// Whether `source` lies in a registry, a git checkout or the Rust toolchain, judged by the
/// directories Cargo and rustup create: `registry/src/<index>-<hash>`, `git/checkouts` and
/// `lib/rustlib`.
pub fn is_external_source(source: &Path) -> bool {
    let parts: Vec<&str> = source
        .components()
        .map(|part| part.as_os_str().to_str().unwrap_or_default())
        .collect();
    parts
        .windows(2)
        .any(|pair| matches!(pair, ["git", "checkouts"] | ["lib", "rustlib"]))
        || parts
            .windows(3)
            .any(|part| matches!(part, ["registry", "src", index] if unit_hash(index).is_some()))
}

/// Distinct (profile, name) pairs of the units in `usage`.
#[cfg(test)]
fn unit_names(usage: &DirUsage) -> Vec<(String, String)> {
    let names: BTreeSet<_> = usage
        .units
        .keys()
        .map(|key| (key.profile.clone(), key.name.clone()))
        .collect();
    names.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{
        Layout, NameParts, dep_info_sources, is_external_source, scan, split_hash, unit_names,
    };
    use crate::disk::Walker;

    const HASH_A: &str = "06a19cdac396b6d9";
    const HASH_B: &str = "827f2bc63d18a115";
    /// Room for the directory blocks that some file systems allocate.
    const SLACK: u64 = 64 * 1024;

    fn write(root: &Path, relative: &str, bytes: usize) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![9u8; bytes]).unwrap();
    }

    #[test]
    fn splits_names_around_the_hash() {
        assert_eq!(
            split_hash("libproc-macro2-06a19cdac396b6d9.rlib"),
            Some(NameParts {
                name: "libproc-macro2",
                hash: HASH_A,
                rest: ".rlib",
            })
        );
        assert_eq!(
            split_hash("itoa-06a19cdac396b6d9.itoa.89660c9935304b11-cgu.0.rcgu.o").map(|p| p.hash),
            Some(HASH_A)
        );
        assert_eq!(
            split_hash("itoa-06a19cdac396b6d9").map(|p| p.rest),
            Some("")
        );
        assert_eq!(split_hash("libitoa.rlib"), None);
        assert_eq!(split_hash("itoa-06a19cdac396b6dX.rlib"), None);
        assert_eq!(split_hash("itoa-06a19cdac396b6d9x"), None);
        assert_eq!(split_hash("a-0123456789abcde\u{e9}x"), None);
    }

    #[test]
    fn scans_layout_v2_units_and_incremental_data() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "debug/.cargo-lock", 0);
        write(
            root,
            &format!("debug/build/itoa/{HASH_A}/out/libitoa.rlib"),
            40_000,
        );
        write(
            root,
            &format!("debug/build/itoa/{HASH_A}/fingerprint/lib-itoa"),
            10_000,
        );
        write(
            root,
            &format!("debug/build/app/{HASH_B}/out/libapp.rlib"),
            20_000,
        );
        write(root, "debug/incremental/app-1abc/query-cache.bin", 100_000);
        write(root, "debug/app", 80_000);
        write(root, "doc/app/index.html", 30_000);

        let usage = scan(root, &mut Walker::new());

        assert_eq!(
            usage.layouts.iter().copied().collect::<Vec<_>>(),
            [Layout::V2]
        );
        assert_eq!(
            unit_names(&usage),
            [
                ("debug".to_owned(), "app".to_owned()),
                ("debug".to_owned(), "itoa".to_owned())
            ]
        );
        let itoa = usage
            .units
            .iter()
            .find(|(key, _)| key.name == "itoa")
            .map(|(_, bytes)| *bytes)
            .unwrap();
        assert!((50_000..50_000 + SLACK).contains(&itoa), "itoa was {itoa}");
        assert!(usage.incremental >= 100_000 && usage.incremental < 100_000 + SLACK);
        assert!(usage.total >= 280_000, "total was {}", usage.total);
    }

    #[test]
    fn scans_legacy_units_across_deps_fingerprint_and_build() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            &format!("release/.fingerprint/proc-macro2-{HASH_A}/lib-proc_macro2"),
            5_000,
        );
        write(
            root,
            &format!("release/deps/libproc_macro2-{HASH_A}.rlib"),
            60_000,
        );
        write(root, &format!("release/deps/proc_macro2-{HASH_A}.d"), 1_000);
        write(
            root,
            &format!("release/build/proc-macro2-{HASH_B}/out/generated.rs"),
            7_000,
        );
        write(root, "release/deps/not-a-unit.txt", 3_000);

        let usage = scan(root, &mut Walker::new());

        assert_eq!(
            usage.layouts.iter().copied().collect::<Vec<_>>(),
            [Layout::Legacy]
        );
        assert_eq!(usage.units.len(), 2);
        let compiled = usage
            .units
            .iter()
            .find(|(key, _)| key.hash == HASH_A)
            .map(|(key, bytes)| (key.name.clone(), *bytes))
            .unwrap();
        assert_eq!(compiled.0, "proc-macro2");
        assert!(
            compiled.1 >= 66_000 && compiled.1 < 66_000 + SLACK,
            "bytes were {}",
            compiled.1
        );
        assert!(usage.total >= 76_000);
    }

    #[test]
    fn names_legacy_units_without_a_fingerprint_by_their_crate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            &format!("debug/deps/libproc_macro2-{HASH_A}.rlib"),
            6_000,
        );
        write(
            root,
            &format!("debug/deps/libproc_macro2-{HASH_A}.rmeta"),
            1_000,
        );
        write(root, &format!("debug/deps/libsyn-{HASH_B}.rlib"), 6_000);
        write(root, "debug/.cargo-lock", 0);

        let usage = scan(root, &mut Walker::new());

        assert_eq!(
            unit_names(&usage),
            [
                ("debug".to_owned(), "proc_macro2".to_owned()),
                ("debug".to_owned(), "syn".to_owned())
            ]
        );
    }

    #[test]
    fn attributes_legacy_examples_to_their_unit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            &format!("debug/.fingerprint/app-{HASH_A}/example-chat"),
            1_000,
        );
        write(root, &format!("debug/examples/chat-{HASH_A}"), 50_000);
        write(root, &format!("debug/examples/chat-{HASH_A}.d"), 1_000);
        write(root, "debug/examples/chat", 50_000);
        write(root, &format!("debug/examples/other-{HASH_B}"), 2_000);

        let usage = scan(root, &mut Walker::new());

        assert_eq!(usage.units.len(), 1);
        let (key, bytes) = usage.units.iter().next().unwrap();
        assert_eq!(key.hash, HASH_A);
        assert!(
            *bytes >= 52_000 && *bytes < 52_000 + SLACK,
            "bytes were {bytes}"
        );
    }

    #[test]
    fn finds_profiles_below_a_target_triple_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            &format!("aarch64-apple-darwin/debug/build/itoa/{HASH_A}/out/x"),
            4_096,
        );
        let usage = scan(root, &mut Walker::new());
        let key = usage.units.keys().next().unwrap();
        assert_eq!(key.profile, "aarch64-apple-darwin/debug");
    }

    #[test]
    fn finds_profiles_three_levels_below_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            &format!("analyzer/aarch64-apple-darwin/debug/build/itoa/{HASH_A}/out/x"),
            4_096,
        );
        write(
            root,
            "analyzer/aarch64-apple-darwin/debug/incremental/app-1/data",
            20_000,
        );
        write(root, "analyzer/aarch64-apple-darwin/a/b/ignored", 1_000);
        let usage = scan(root, &mut Walker::new());
        let key = usage.units.keys().next().unwrap();
        assert_eq!(key.profile, "analyzer/aarch64-apple-darwin/debug");
        assert!(usage.incremental >= 20_000);
    }

    #[test]
    fn lists_every_local_source_and_skips_registry_crates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let registry =
            root.join(".cargo/registry/src/index-0123456789abcdef/itoa-1.0.0/src/lib.rs");
        let first = root.join("work/src/lib.rs");
        let second = root.join("work/build.rs");
        let info = root.join("local.d");
        fs::write(
            &info,
            format!(
                "{}: {} {} {}\n",
                root.join("out.rlib").display(),
                registry.display(),
                first.display(),
                second.display()
            ),
        )
        .unwrap();
        assert_eq!(dep_info_sources(&info).unwrap(), [first, second]);

        let only_registry = root.join("registry.d");
        fs::write(&only_registry, format!("out: {}\n", registry.display())).unwrap();
        assert!(dep_info_sources(&only_registry).unwrap().is_empty());
    }

    #[test]
    fn treats_only_the_directories_of_cargo_and_rustup_as_external() {
        for external in [
            "/c/registry/src/index.crates.io-1949cf8c6b5b557f/itoa-1.0.0/src/lib.rs",
            "/c/git/checkouts/itoa-0123456789abcdef/abcdef0/src/lib.rs",
            "/r/toolchains/stable/lib/rustlib/src/rust/library/core/src/lib.rs",
        ] {
            assert!(is_external_source(Path::new(external)), "{external}");
        }
        for local in [
            "/work/app/crates/registry/src/lib.rs",
            "/work/registry/src/net/client.rs",
            "/home/u/checkouts/app/src/lib.rs",
            "/work/rustlib/src/lib.rs",
        ] {
            assert!(!is_external_source(Path::new(local)), "{local}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn reads_escaped_spaces_in_dep_info() {
        let dir = tempfile::tempdir().unwrap();
        let info = dir.path().join("spaced.d");
        fs::write(
            &info,
            "/t/out.rlib: /work/my\\ app/src/lib.rs /work/my\\ app/src/a.rs\n",
        )
        .unwrap();
        assert_eq!(
            dep_info_sources(&info).unwrap(),
            [
                Path::new("/work/my app/src/lib.rs").to_path_buf(),
                Path::new("/work/my app/src/a.rs").to_path_buf()
            ]
        );
    }
}
