//! Releases of crates.io packages from the index cache that Cargo keeps on disk.
//!
//! Cargo stores the index entries it downloaded below
//! `$CARGO_HOME/registry/index/<index>/.cache`, one file per crate. A file holds a short header
//! followed by pairs of a version and its JSON index entry, each ended by a zero byte. The
//! cache is only as fresh as the last time Cargo updated the index.

use std::env;
use std::fs;
use std::path::PathBuf;

use serde_json::Value;

use super::graph::compare_versions;

/// What the index cache says about newer releases of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Release {
    /// A newer stable release that is not yanked.
    Newer(String),
    /// No newer stable release is known.
    Latest,
    /// The cache has no entry for the package.
    Unknown,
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

    /// Looks for a release of `name` newer than `version`.
    pub fn check(&self, name: &str, version: &str) -> Release {
        let relative = cache_path(name);
        self.dirs
            .iter()
            .find_map(|dir| fs::read(dir.join(&relative)).ok())
            .map_or(Release::Unknown, |bytes| newest_release(&bytes, version))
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

/// The newest stable release in a cache file that is newer than `version`.
fn newest_release(bytes: &[u8], version: &str) -> Release {
    let newest = bytes
        .split(|byte| *byte == 0)
        .filter(|entry| entry.first() == Some(&b'{'))
        .filter_map(|entry| serde_json::from_slice::<Value>(entry).ok())
        .filter(|entry| entry.get("yanked").and_then(Value::as_bool) != Some(true))
        .filter_map(|entry| entry.get("vers").and_then(Value::as_str).map(str::to_owned))
        .filter(|release| !release.contains('-'))
        .max_by(|a, b| compare_versions(a, b));
    match newest {
        Some(newest) if compare_versions(&newest, version).is_gt() => Release::Newer(newest),
        _ => Release::Latest,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{Release, cache_path, newest_release};

    #[test]
    fn finds_the_newest_stable_release_that_is_not_yanked() {
        let mut bytes = b"\x03\x02\x00\x00\x00etag: \"x\"\x00".to_vec();
        for (version, yanked) in [("1.0.0", false), ("1.2.0", false), ("2.0.0-rc.1", false), ("1.3.0", true)] {
            bytes.extend_from_slice(version.as_bytes());
            bytes.push(0);
            bytes.extend_from_slice(format!(r#"{{"name":"x","vers":"{version}","yanked":{yanked}}}"#).as_bytes());
            bytes.push(0);
        }
        assert_eq!(newest_release(&bytes, "1.0.0"), Release::Newer("1.2.0".to_owned()));
        assert_eq!(newest_release(&bytes, "1.2.0"), Release::Latest);
        assert_eq!(cache_path("Serde"), PathBuf::from("se/rd/serde"));
        assert_eq!(cache_path("syn"), PathBuf::from("3/s/syn"));
        assert_eq!(cache_path("h2"), PathBuf::from("2/h2"));
    }
}
