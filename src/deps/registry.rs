//! Releases of crates.io packages from the index cache that Cargo keeps on disk.
//!
//! Cargo stores the index entries it downloaded below
//! `$CARGO_HOME/registry/index/<index>/.cache`, one file per crate. A file holds a short header
//! followed by pairs of a version and its JSON index entry, each ended by a zero byte. An entry
//! lists the dependencies of the release with their version requirements. The cache is only as
//! fresh as the last time Cargo updated the index.

use std::cmp::Ordering;
use std::env;
use std::fs;
use std::path::PathBuf;

use serde_json::Value;

use super::graph::compare_versions;

/// Whether a newer release of a package that holds back an old version of a crate drops it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Release {
    /// A release within the semver range of the locked version no longer accepts the old
    /// version, so `cargo update -p` reaches it.
    Update(String),
    /// Only a release outside the semver range of the locked version no longer accepts the old
    /// version, so the requirement in Cargo.toml has to change.
    Upgrade(String),
    /// The newest release still accepts the old version with `requirement`.
    StillNeeds {
        release: String,
        requirement: String,
    },
    /// The index cache has no entry for the package or a requirement could not be read.
    Unknown,
    /// The package does not come from crates.io, so the index cache does not know it.
    NotRegistry,
}

impl Release {
    /// Whether the answer comes from the index cache.
    pub fn checked(&self) -> bool {
        matches!(
            self,
            Self::Update(_) | Self::Upgrade(_) | Self::StillNeeds { .. }
        )
    }
}

/// The crates.io index caches on this machine.
#[derive(Debug, Default)]
pub struct IndexCache {
    dirs: Vec<PathBuf>,
}

impl IndexCache {
    pub fn open() -> Self {
        let home = env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| crate::report::home_directory().map(|home| home.join(".cargo")));
        let mut dirs: Vec<PathBuf> = home
            .and_then(|home| fs::read_dir(home.join("registry/index")).ok())
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("index.crates.io-") || name.starts_with("github.com-")
            })
            .map(|entry| entry.path().join(".cache"))
            .collect();
        dirs.sort();
        Self { dirs }
    }

    /// Whether a release of `holder` newer than `version` stops accepting `crate_name` at
    /// `old_version`.
    pub fn check(
        &self,
        holder: &str,
        version: &str,
        crate_name: &str,
        old_version: &str,
    ) -> Release {
        let relative = cache_path(holder);
        self.dirs
            .iter()
            .find_map(|dir| fs::read(dir.join(&relative)).ok())
            .map_or(Release::Unknown, |bytes| {
                judge(&releases(&bytes), version, crate_name, old_version)
            })
    }
}

/// The path of the cache file of `name` below a cache directory.
fn cache_path(name: &str) -> PathBuf {
    let name = name.to_lowercase();
    match name.len() {
        1 => PathBuf::from("1").join(&name),
        2 => PathBuf::from("2").join(&name),
        3 => PathBuf::from("3").join(&name[..1]).join(&name),
        _ => PathBuf::from(&name[..2]).join(&name[2..4]).join(&name),
    }
}

/// One release of a package with the requirements of its normal and build dependencies.
#[derive(Debug, Clone)]
struct Entry {
    version: String,
    /// (crate name, requirement)
    requirements: Vec<(String, String)>,
}

/// The stable releases in a cache file that are not yanked, oldest first.
fn releases(bytes: &[u8]) -> Vec<Entry> {
    let mut entries: Vec<Entry> = bytes
        .split(|byte| *byte == 0)
        .filter(|entry| entry.first() == Some(&b'{'))
        .filter_map(|entry| serde_json::from_slice::<Value>(entry).ok())
        .filter(|entry| entry.get("yanked").and_then(Value::as_bool) != Some(true))
        .filter_map(|entry| {
            let version = entry.get("vers")?.as_str()?.to_owned();
            let requirements = entry
                .get("deps")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|dep| dep.get("kind").and_then(Value::as_str) != Some("dev"))
                .filter_map(|dep| {
                    let name = dep.get("package").or_else(|| dep.get("name"))?.as_str()?;
                    Some((name.to_owned(), dep.get("req")?.as_str()?.to_owned()))
                })
                .collect();
            Some(Entry {
                version,
                requirements,
            })
        })
        .filter(|entry| is_stable(&entry.version))
        .collect();
    entries.sort_by(|a, b| compare_versions(&a.version, &b.version));
    entries
}

/// Whether `version` has no pre-release part. Build metadata after `+` may contain `-`.
fn is_stable(version: &str) -> bool {
    !version.split('+').next().unwrap_or(version).contains('-')
}

/// Whether `release` still accepts `crate_name` at `old_version`. `None` when a requirement
/// cannot be read.
fn still_accepts(release: &Entry, crate_name: &str, old_version: &str) -> Option<Option<String>> {
    let mut accepting = None;
    for (name, requirement) in &release.requirements {
        if name == crate_name && matches(requirement, old_version)? {
            accepting = Some(requirement.clone());
        }
    }
    Some(accepting)
}

fn judge(entries: &[Entry], version: &str, crate_name: &str, old_version: &str) -> Release {
    let Some(newest) = entries.last() else {
        return Release::Unknown;
    };
    let compatible = caret(version);
    let newest_compatible = entries.iter().rev().find(|entry| {
        compare_versions(&entry.version, version) == Ordering::Greater
            && compatible
                .as_ref()
                .is_some_and(|range| range.contains(&entry.version))
    });
    if let Some(entry) = newest_compatible {
        if still_accepts(entry, crate_name, old_version) == Some(None) {
            return Release::Update(entry.version.clone());
        }
    }
    // The oldest newer release that drops the old version marks the smallest breaking
    // upgrade, and the newest release of its semver range is suggested.
    let newer = |entry: &&Entry| compare_versions(&entry.version, version) == Ordering::Greater;
    let drops = |entry: &&Entry| still_accepts(entry, crate_name, old_version) == Some(None);
    if let Some(first) = entries.iter().filter(newer).find(drops) {
        let range = caret(&first.version);
        let best = entries
            .iter()
            .rev()
            .filter(|entry| {
                range
                    .as_ref()
                    .is_some_and(|range| range.contains(&entry.version))
            })
            .find(drops)
            .unwrap_or(first);
        return Release::Upgrade(best.version.clone());
    }
    match still_accepts(newest, crate_name, old_version) {
        Some(Some(requirement)) => Release::StillNeeds {
            release: newest.version.clone(),
            requirement,
        },
        _ => Release::Unknown,
    }
}

/// A half open version range.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Range {
    low: [u64; 3],
    /// `None` for no upper bound.
    high: Option<[u64; 3]>,
    low_inclusive: bool,
}

impl Range {
    fn contains(&self, version: &str) -> bool {
        let Some(core) = core(version) else {
            return false;
        };
        let above = if self.low_inclusive {
            core >= self.low
        } else {
            core > self.low
        };
        above && self.high.is_none_or(|high| core < high)
    }
}

fn core(version: &str) -> Option<[u64; 3]> {
    let version = version.split(['+', '-']).next()?;
    let mut parts = version.split('.');
    let mut numbers = [0; 3];
    for slot in &mut numbers {
        *slot = parts.next()?.parse().ok()?;
    }
    Some(numbers)
}

/// The numbers of a partial version such as `1`, `1.2`, `1.2.*` or `1.2.3`, missing or
/// wildcard parts as `None`.
fn partial(text: &str) -> Option<[Option<u64>; 3]> {
    let text = text.split(['+', '-']).next()?.trim();
    let mut numbers = [None; 3];
    for (slot, part) in numbers.iter_mut().zip(text.split('.')) {
        if matches!(part, "*" | "x" | "X") {
            break;
        }
        *slot = Some(part.parse().ok()?);
    }
    numbers[0]?;
    Some(numbers)
}

/// The versions that `cargo update` may move to from `version`.
fn caret(version: &str) -> Option<Range> {
    let [major, minor, patch] = core(version)?;
    comparator_range("^", [Some(major), Some(minor), Some(patch)])
}

/// The range of one comparator such as `^1.2`, `~1`, `>=0.3, <0.5` parts or `1.*`.
fn comparator_range(op: &str, version: [Option<u64>; 3]) -> Option<Range> {
    let [major, minor, patch] = version;
    let major = major?;
    let low = [major, minor.unwrap_or(0), patch.unwrap_or(0)];
    let next_minor = minor.map(|minor| [major, minor + 1, 0]);
    let range = |low, high, low_inclusive| {
        Some(Range {
            low,
            high,
            low_inclusive,
        })
    };
    match op {
        "^" => {
            let high = match (major, minor, patch) {
                (0, Some(0), Some(patch)) => [0, 0, patch + 1],
                (0, Some(minor), _) => [0, minor + 1, 0],
                (0, None, _) => [1, 0, 0],
                _ => [major + 1, 0, 0],
            };
            range(low, Some(high), true)
        }
        "~" => range(low, Some(next_minor.unwrap_or([major + 1, 0, 0])), true),
        "=" => match (minor, patch) {
            (Some(minor), Some(patch)) => range(low, Some([major, minor, patch + 1]), true),
            (Some(_), None) => range(low, next_minor, true),
            _ => range(low, Some([major + 1, 0, 0]), true),
        },
        ">=" => range(low, None, true),
        ">" => match (minor, patch) {
            (Some(_), Some(_)) => range(low, None, false),
            (Some(_), None) => range(next_minor?, None, true),
            _ => range([major + 1, 0, 0], None, true),
        },
        "<" => range([0, 0, 0], Some(low), true),
        "<=" => match (minor, patch) {
            (Some(minor), Some(patch)) => range([0, 0, 0], Some([major, minor, patch + 1]), true),
            (Some(_), None) => range([0, 0, 0], next_minor, true),
            _ => range([0, 0, 0], Some([major + 1, 0, 0]), true),
        },
        _ => None,
    }
}

/// Whether `version` meets the Cargo requirement `requirement`, `None` when the requirement
/// cannot be read.
fn matches(requirement: &str, version: &str) -> Option<bool> {
    let mut all = true;
    for comparator in requirement.split(',') {
        let comparator = comparator.trim();
        if comparator == "*" {
            continue;
        }
        let op_len = comparator
            .find(|c: char| !matches!(c, '<' | '>' | '=' | '^' | '~'))
            .unwrap_or(comparator.len());
        let op = &comparator[..op_len];
        let wildcard = comparator.contains(['*', 'x', 'X']);
        let op = match op {
            "" if wildcard => "=",
            "" => "^",
            other => other,
        };
        let range = comparator_range(op, partial(&comparator[op_len..])?)?;
        all &= range.contains(version);
    }
    Some(all)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{Release, cache_path, judge, matches, releases};

    /// A cache file with `(version, yanked, requirement of dup)` entries.
    fn cache(entries: &[(&str, bool, Option<&str>)]) -> Vec<u8> {
        let mut bytes = b"\x03\x02\x00\x00\x00etag: \"x\"\x00".to_vec();
        for (version, yanked, requirement) in entries {
            let deps = match requirement {
                Some(req) => format!(
                    r#"[{{"name":"dup","req":"{req}","kind":"normal"}},{{"name":"other","req":"^1","kind":"dev"}}]"#
                ),
                None => "[]".to_owned(),
            };
            bytes.extend_from_slice(version.as_bytes());
            bytes.push(0);
            bytes.extend_from_slice(
                format!(r#"{{"name":"x","vers":"{version}","yanked":{yanked},"deps":{deps}}}"#)
                    .as_bytes(),
            );
            bytes.push(0);
        }
        bytes
    }

    #[test]
    fn tells_whether_a_newer_release_drops_the_old_version() {
        let bytes = cache(&[
            ("2.0.0", false, Some("^5")),
            ("3.0.0", false, Some("^5")),
            ("3.1.0", false, None),
            ("3.4.0", false, Some("^5")),
            ("3.5.0", false, Some("^6")),
            ("4.0.1", false, Some("^6")),
            ("5.0.0-rc.1", false, None),
            ("4.1.0", true, None),
        ]);
        let entries = releases(&bytes);
        assert_eq!(
            judge(&entries, "3.4.0", "dup", "5.5.3"),
            Release::Update("3.5.0".to_owned())
        );
        // From 2.0.0 every fix is a breaking upgrade, the smallest one is the 3.x series.
        assert_eq!(
            judge(&entries, "2.0.0", "dup", "5.5.3"),
            Release::Upgrade("3.5.0".to_owned())
        );

        let bytes = cache(&[
            ("0.4.0", false, Some("^0.3")),
            ("0.5.0", false, Some("0.3.17")),
            ("0.6.0", false, None),
        ]);
        let entries = releases(&bytes);
        assert_eq!(
            judge(&entries, "0.4.0", "dup", "0.3.18"),
            Release::Upgrade("0.6.0".to_owned())
        );

        let bytes = cache(&[
            ("0.4.0", false, Some("^0.3")),
            ("0.4.1", false, Some(">=0.3, <0.5")),
        ]);
        let entries = releases(&bytes);
        assert_eq!(
            judge(&entries, "0.4.0", "dup", "0.3.18"),
            Release::StillNeeds {
                release: "0.4.1".to_owned(),
                requirement: ">=0.3, <0.5".to_owned(),
            }
        );
        assert_eq!(
            judge(&entries, "0.4.0", "dup", "0.5.0"),
            Release::Update("0.4.1".to_owned())
        );
        assert_eq!(judge(&[], "1.0.0", "dup", "1.0.0"), Release::Unknown);
    }

    #[test]
    fn build_metadata_with_a_hyphen_is_no_pre_release() {
        let bytes = cache(&[
            ("0.25.0+spec-1.1.0", false, None),
            ("1.0.0+spec-1.1.0", false, None),
        ]);
        let versions: Vec<String> = releases(&bytes)
            .into_iter()
            .map(|entry| entry.version)
            .collect();
        assert_eq!(versions, ["0.25.0+spec-1.1.0", "1.0.0+spec-1.1.0"]);
        assert_eq!(cache_path("Serde"), PathBuf::from("se/rd/serde"));
        assert_eq!(cache_path("syn"), PathBuf::from("3/s/syn"));
        assert_eq!(cache_path("h2"), PathBuf::from("2/h2"));
    }

    #[test]
    fn matches_cargo_requirements() {
        for (requirement, version, expected) in [
            ("^0.3", "0.3.18", true),
            ("0.3", "0.4.0", false),
            ("0.0.3", "0.0.4", false),
            ("~1.2", "1.2.9", true),
            ("~1.2", "1.3.0", false),
            ("=1.2.3", "1.2.3", true),
            ("1.*", "1.9.0", true),
            ("1.*", "2.0.0", false),
            (">=0.3, <0.5", "0.4.2", true),
            (">=0.3, <0.5", "0.5.0", false),
            ("> 1.2", "1.3.0", true),
            ("<= 1.2", "1.2.7", true),
            ("*", "7.0.0", true),
        ] {
            assert_eq!(
                matches(requirement, version),
                Some(expected),
                "{requirement} {version}"
            );
        }
        assert_eq!(matches("^banana", "1.0.0"), None);
    }
}
