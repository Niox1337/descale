//! Package versions of compiled units, read from the files Cargo wrote next to them.
//!
//! The dep-info file of a unit compiled from a registry crate lists its sources below
//! `registry/src/<index>/<name>-<version>/`. Units that run a build script have no dep-info
//! file. Their fingerprint names the fingerprint of the unit that compiled the build script,
//! which is matched against the fingerprint hash files of the other units of the profile.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::layout;

/// Prefix of the fingerprint JSON file of a unit that runs a build script.
const RUN_FINGERPRINT_PREFIX: &str = "run-build-script-";

/// Prefix of the crate name of a build script in fingerprint dependency lists.
const BUILD_SCRIPT_CRATE_PREFIX: &str = "build_script_";

/// What the files of one unit say about it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UnitFacts {
    /// Every path listed in the dep-info files of the unit.
    pub sources: Vec<PathBuf>,
    /// Fingerprint hashes of the unit as Cargo writes them, in hexadecimal.
    pub fingerprints: BTreeSet<String>,
    /// Fingerprint hashes of the build scripts a build script run depends on.
    pub build_script_deps: BTreeSet<String>,
    /// The unit runs a build script.
    pub runs_build_script: bool,
}

/// Reads the dep-info and fingerprint files of the unit with hash `hash` made of `paths`.
pub fn read_unit(hash: &str, paths: &[PathBuf]) -> UnitFacts {
    let mut facts = UnitFacts::default();
    let mut dep_infos = Vec::new();
    for path in paths {
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        let in_fingerprint_dir = path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == ".fingerprint");
        if meta.is_file() {
            if is_dep_info(path) && file_hash(path) == Some(hash) {
                dep_infos.push(path.clone());
            }
        } else if !meta.is_dir() {
            continue;
        } else if in_fingerprint_dir {
            read_fingerprints(path, &mut facts);
        } else if path.file_name().is_some_and(|name| name == hash) {
            // Layout v2 keeps a unit in `build/<package>/<hash>`.
            read_fingerprints(&path.join("fingerprint"), &mut facts);
            if !path.join("run").exists() {
                dep_infos.extend(
                    files(&path.join("out"))
                        .into_iter()
                        .filter(|file| is_dep_info(file)),
                );
            }
        } else {
            dep_infos.extend(
                files(path)
                    .into_iter()
                    .filter(|file| is_dep_info(file) && file_hash(file) == Some(hash)),
            );
        }
    }
    for file in dep_infos {
        facts.sources.extend(layout::dep_info_paths(&file));
    }
    facts
}

fn is_dep_info(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "d")
}

fn file_hash(path: &Path) -> Option<&str> {
    layout::unit_hash(path.file_name()?.to_str()?)
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

fn read_fingerprints(dir: &Path, facts: &mut UnitFacts) {
    for file in files(dir) {
        let Some(name) = file.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if let Some(stem) = name.strip_suffix(".json") {
            if stem.starts_with(RUN_FINGERPRINT_PREFIX) {
                facts.runs_build_script = true;
                if let Ok(text) = fs::read(&file) {
                    facts
                        .build_script_deps
                        .extend(build_script_dependencies(&text));
                }
            }
        } else if dir.join(format!("{name}.json")).is_file() {
            if let Ok(text) = fs::read_to_string(&file) {
                let text = text.trim();
                if text.len() == 16 && text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    facts.fingerprints.insert(text.to_ascii_lowercase());
                }
            }
        }
    }
}

/// Fingerprints of the build scripts listed in the dependencies of a fingerprint JSON
/// document, written the way Cargo writes fingerprint hash files.
fn build_script_dependencies(json: &[u8]) -> Vec<String> {
    let Ok(value) = serde_json::from_slice::<Value>(json) else {
        return Vec::new();
    };
    let Some(deps) = value.get("deps").and_then(Value::as_array) else {
        return Vec::new();
    };
    deps.iter()
        .filter_map(Value::as_array)
        .filter(|dep| {
            dep.get(1)
                .and_then(Value::as_str)
                .is_some_and(|name| name.starts_with(BUILD_SCRIPT_CRATE_PREFIX))
        })
        .filter_map(|dep| dep.get(3)?.as_u64())
        .map(fingerprint_hex)
        .collect()
}

/// Cargo writes a fingerprint hash as the hexadecimal digits of its little endian bytes.
fn fingerprint_hex(value: u64) -> String {
    value
        .to_le_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The version of package `name` that the sources come from, when every registry source
/// names that package and one version. Names compare with `-` and `_` treated alike.
pub fn registry_version(name: &str, sources: &[PathBuf]) -> Option<String> {
    let mut versions = BTreeSet::new();
    for source in sources {
        let Some(dir) = registry_package_dir(source) else {
            continue;
        };
        versions.insert(split_version(name, &dir)?.to_owned());
    }
    let mut versions = versions.into_iter();
    match (versions.next(), versions.next()) {
        (Some(version), None) => Some(version),
        _ => None,
    }
}

/// The directory name after `registry/src/<index>/` when a file below it follows.
fn registry_package_dir(source: &Path) -> Option<String> {
    let parts: Vec<&str> = source
        .components()
        .map(|component| match component {
            Component::Normal(part) => part.to_str().unwrap_or(""),
            _ => "",
        })
        .collect();
    let start = parts
        .windows(2)
        .position(|pair| pair[0] == "registry" && pair[1] == "src")?;
    let dir = parts.get(start + 3)?;
    (parts.len() > start + 4 && !dir.is_empty()).then(|| (*dir).to_owned())
}

/// Splits `<name>-<version>` for a known package name.
fn split_version<'a>(name: &str, dir: &'a str) -> Option<&'a str> {
    let normalize = |text: &str| text.replace('-', "_");
    let prefix = dir.get(..name.len())?;
    let rest = dir.get(name.len()..)?.strip_prefix('-')?;
    (normalize(prefix) == normalize(name) && is_semver(rest)).then_some(rest)
}

/// Whether `text` is a full semantic version: three numbers, then an optional pre-release
/// after `-` and optional build metadata after `+`, both dot separated identifiers.
fn is_semver(text: &str) -> bool {
    let (rest, build) = match text.split_once('+') {
        Some((rest, build)) => (rest, Some(build)),
        None => (text, None),
    };
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (rest, None),
    };
    let numbers: Vec<&str> = core.split('.').collect();
    let number = |part: &&str| {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (*part == "0" || !part.starts_with('0'))
    };
    let identifiers = |text: &str| {
        text.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    };
    numbers.len() == 3
        && numbers.iter().all(number)
        && pre.is_none_or(identifiers)
        && build.is_none_or(identifiers)
}

/// Versions of the units of one profile. A unit that runs a build script takes the version
/// of the unit that compiled the build script, found through its fingerprint.
pub fn profile_versions<K: Ord + Clone>(
    units: &BTreeMap<K, (String, UnitFacts)>,
) -> BTreeMap<K, String> {
    let mut versions: BTreeMap<K, String> = BTreeMap::new();
    let mut by_fingerprint: BTreeMap<&str, Vec<&K>> = BTreeMap::new();
    for (key, (name, facts)) in units {
        for fingerprint in &facts.fingerprints {
            by_fingerprint.entry(fingerprint).or_default().push(key);
        }
        if !facts.runs_build_script {
            if let Some(version) = registry_version(name, &facts.sources) {
                versions.insert(key.clone(), version);
            }
        }
    }
    for (key, (name, facts)) in units {
        if !facts.runs_build_script || facts.build_script_deps.is_empty() {
            continue;
        }
        let mut found = BTreeSet::new();
        for fingerprint in &facts.build_script_deps {
            for other in by_fingerprint
                .get(fingerprint.as_str())
                .into_iter()
                .flatten()
            {
                let same_package = units.get(*other).is_some_and(|(other_name, _)| {
                    other_name.replace('-', "_") == name.replace('-', "_")
                });
                if same_package {
                    found.insert(versions.get(*other).cloned());
                }
            }
        }
        if let (1, Some(Some(version))) = (found.len(), found.into_iter().next()) {
            versions.insert(key.clone(), version);
        }
    }
    versions
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{
        UnitFacts, build_script_dependencies, profile_versions, read_unit, registry_version,
    };

    /// Dep-info files only name absolute paths, which need a drive letter on Windows.
    const REGISTRY: &str = if cfg!(windows) {
        "C:/Users/u/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f"
    } else {
        "/home/u/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f"
    };

    fn source(relative: &str) -> PathBuf {
        PathBuf::from(format!("{REGISTRY}/{relative}"))
    }

    #[test]
    fn reads_the_version_from_registry_sources() {
        let sources = [
            source("proc-macro2-1.0.86/src/lib.rs"),
            source("proc-macro2-1.0.86/src/parse.rs"),
            PathBuf::from("/w/target/debug/build/proc-macro2/0123456789abcdef/out/generated.rs"),
        ];
        assert_eq!(
            registry_version("proc-macro2", &sources).as_deref(),
            Some("1.0.86")
        );
        assert_eq!(
            registry_version("proc_macro2", &sources).as_deref(),
            Some("1.0.86")
        );
        let prerelease = [source("windows-sys-0.60.0-rc.1/src/lib.rs")];
        assert_eq!(
            registry_version("windows-sys", &prerelease).as_deref(),
            Some("0.60.0-rc.1")
        );
    }

    #[test]
    fn refuses_unclear_or_foreign_sources() {
        assert_eq!(
            registry_version("app", &[PathBuf::from("/w/app/src/lib.rs")]),
            None
        );
        assert_eq!(registry_version("serde", &[]), None);
        let other_package = [
            source("serde-1.0.1/src/lib.rs"),
            source("itoa-1.0.0/src/lib.rs"),
        ];
        assert_eq!(registry_version("serde", &other_package), None);
        let two_versions = [
            source("serde-1.0.1/src/lib.rs"),
            source("serde-1.0.2/src/lib.rs"),
        ];
        assert_eq!(registry_version("serde", &two_versions), None);
        let longer_name = [source("serde_json-1.0.1/src/lib.rs")];
        assert_eq!(registry_version("serde", &longer_name), None);
        let numbered_name = [source("foo-2-1.0.0/src/lib.rs")];
        assert_eq!(registry_version("foo", &numbered_name), None);
        assert_eq!(
            registry_version("foo-2", &numbered_name).as_deref(),
            Some("1.0.0")
        );
        let build_metadata = [source("wasi-0.11.0+wasi-snapshot-preview1/src/lib.rs")];
        assert_eq!(
            registry_version("wasi", &build_metadata).as_deref(),
            Some("0.11.0+wasi-snapshot-preview1")
        );
        let truncated = [source("serde-1.0.1")];
        assert_eq!(registry_version("serde", &truncated), None);
        let git = [PathBuf::from(
            "/home/u/.cargo/git/checkouts/serde-abc/1234567/src/lib.rs",
        )];
        assert_eq!(registry_version("serde", &git), None);
    }

    #[test]
    fn decodes_build_script_fingerprints_like_cargo_writes_them() {
        let json = br#"{"rustc":1,"deps":[[10906402600214287920,"build_script_build",false,427661470071969168],[1,"libc",false,5]],"local":[]}"#;
        assert_eq!(build_script_dependencies(json), ["90d5c257d75bef05"]);
        assert!(build_script_dependencies(b"not json").is_empty());
    }

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn links_a_build_script_run_to_the_compiled_build_script_in_both_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let script_d = format!("x: {}\n", source("serde-1.0.200/build.rs").display());
        let run_json = r#"{"deps":[[1,"build_script_build",false,427661470071969168]]}"#;

        write(
            root,
            "v2/build/serde/aaaaaaaaaaaaaaaa/out/build_script_build.d",
            &script_d,
        );
        write(
            root,
            "v2/build/serde/aaaaaaaaaaaaaaaa/fingerprint/build-script-build-script-build",
            "90d5c257d75bef05",
        );
        write(
            root,
            "v2/build/serde/aaaaaaaaaaaaaaaa/fingerprint/build-script-build-script-build.json",
            "{}",
        );
        write(
            root,
            "v2/build/serde/bbbbbbbbbbbbbbbb/fingerprint/run-build-script-build-script-build.json",
            run_json,
        );
        write(root, "v2/build/serde/bbbbbbbbbbbbbbbb/run/output", "");
        write(
            root,
            "v2/build/serde/bbbbbbbbbbbbbbbb/out/unrelated.d",
            &format!("x: {}\n", source("serde-9.9.9/a.rs").display()),
        );

        write(
            root,
            "old/build/serde-cccccccccccccccc/build_script_build-cccccccccccccccc.d",
            &script_d,
        );
        write(
            root,
            "old/.fingerprint/serde-cccccccccccccccc/build-script-build-script-build",
            "90d5c257d75bef05",
        );
        write(
            root,
            "old/.fingerprint/serde-cccccccccccccccc/build-script-build-script-build.json",
            "{}",
        );
        write(
            root,
            "old/.fingerprint/serde-dddddddddddddddd/run-build-script-build-script-build.json",
            run_json,
        );
        write(root, "old/build/serde-dddddddddddddddd/output", "");

        let unit = |hash: &str, paths: &[&str]| {
            let paths: Vec<PathBuf> = paths.iter().map(|path| root.join(path)).collect();
            ("serde".to_owned(), read_unit(hash, &paths))
        };
        let mut units: BTreeMap<&str, (String, UnitFacts)> = BTreeMap::new();
        units.insert(
            "v2-script",
            unit("aaaaaaaaaaaaaaaa", &["v2/build/serde/aaaaaaaaaaaaaaaa"]),
        );
        units.insert(
            "v2-run",
            unit("bbbbbbbbbbbbbbbb", &["v2/build/serde/bbbbbbbbbbbbbbbb"]),
        );
        let versions = profile_versions(&units);
        assert_eq!(
            versions.get("v2-script").map(String::as_str),
            Some("1.0.200")
        );
        assert_eq!(versions.get("v2-run").map(String::as_str), Some("1.0.200"));

        let mut units: BTreeMap<&str, (String, UnitFacts)> = BTreeMap::new();
        units.insert(
            "old-script",
            unit(
                "cccccccccccccccc",
                &[
                    "old/.fingerprint/serde-cccccccccccccccc",
                    "old/build/serde-cccccccccccccccc",
                ],
            ),
        );
        units.insert(
            "old-run",
            unit(
                "dddddddddddddddd",
                &[
                    "old/.fingerprint/serde-dddddddddddddddd",
                    "old/build/serde-dddddddddddddddd",
                ],
            ),
        );
        let versions = profile_versions(&units);
        assert_eq!(
            versions.get("old-script").map(String::as_str),
            Some("1.0.200")
        );
        assert_eq!(versions.get("old-run").map(String::as_str), Some("1.0.200"));

        units.remove("old-script");
        assert!(profile_versions(&units).is_empty());
    }
}
