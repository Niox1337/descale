//! Resolution of the directories Cargo uses for build output.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::error::Error;

/// Directories Cargo writes to for one workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildDirs {
    /// Holds final artifacts such as binaries.
    pub target: PathBuf,
    /// Holds intermediate artifacts. Equal to `target` unless `build.build-dir` is set.
    pub build: PathBuf,
    /// Names of the workspace packages with `-` replaced by `_`.
    pub packages: BTreeSet<String>,
}

/// Asks Cargo for the directories of the workspace rooted at `workspace`.
///
/// Cargo applies its configuration files, environment variables and path templates.
/// Only a manifest at the root of `workspace` counts, so a worktree nested inside another
/// one does not resolve to the enclosing workspace. Cargo is started through `PATH` so that
/// rustup picks the toolchain of the worktree, and rustup is told not to install toolchains.
pub fn resolve(workspace: &Path) -> Result<BuildDirs, Error> {
    let output = Command::new("cargo")
        .current_dir(workspace)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .args(["metadata", "--format-version", "1", "--no-deps", "--manifest-path"])
        .arg(workspace.join("Cargo.toml"))
        .output()
        .map_err(|source| Error::Io {
            context: "failed to run cargo".to_owned(),
            source,
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let lines = || stderr.lines().map(str::trim).filter(|line| !line.is_empty());
        let message = lines()
            .find(|line| line.starts_with("error"))
            .or_else(|| lines().last())
            .unwrap_or("cargo metadata failed");
        return Err(Error::Cargo(
            message.strip_prefix("error: ").unwrap_or(message).to_owned(),
        ));
    }
    parse_metadata(&output.stdout)
}

fn parse_metadata(json: &[u8]) -> Result<BuildDirs, Error> {
    let value: Value = serde_json::from_slice(json)
        .map_err(|err| Error::Cargo(format!("unreadable cargo metadata output: {err}")))?;
    let target = value
        .get("target_directory")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Cargo("cargo metadata reported no target directory".to_owned()))?;
    let build = value
        .get("build_directory")
        .and_then(Value::as_str)
        .unwrap_or(target);
    let packages = value
        .get("packages")
        .and_then(Value::as_array)
        .map(|packages| {
            packages
                .iter()
                .filter_map(|package| package.get("name").and_then(Value::as_str))
                .map(|name| name.replace('-', "_"))
                .collect()
        })
        .unwrap_or_default();
    Ok(BuildDirs {
        target: PathBuf::from(target),
        build: PathBuf::from(build),
        packages,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::parse_metadata;

    #[test]
    fn reads_separate_build_directory() {
        let json = br#"{"packages":[],"target_directory":"/w/target","build_directory":"/cache/build","version":1}"#;
        let dirs = parse_metadata(json).unwrap();
        assert_eq!(dirs.target, PathBuf::from("/w/target"));
        assert_eq!(dirs.build, PathBuf::from("/cache/build"));
    }

    #[test]
    fn collects_package_names_with_underscores() {
        let json = br#"{"packages":[{"name":"my-app"},{"name":"core"}],"target_directory":"/w/target","version":1}"#;
        let dirs = parse_metadata(json).unwrap();
        let names: Vec<&str> = dirs.packages.iter().map(String::as_str).collect();
        assert_eq!(names, ["core", "my_app"]);
    }

    #[test]
    fn build_directory_defaults_to_target_directory() {
        let json = br#"{"packages":[],"target_directory":"/w/target","version":1}"#;
        let dirs = parse_metadata(json).unwrap();
        assert_eq!(dirs.build, dirs.target);
    }
}
