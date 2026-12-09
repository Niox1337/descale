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
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--manifest-path",
        ])
        .arg(workspace.join("Cargo.toml"))
        .output()
        .map_err(|source| Error::Io {
            context: "failed to run cargo".to_owned(),
            source,
        })?;
    if !output.status.success() {
        return Err(Error::Cargo(error_message(&output.stderr)));
    }
    parse_metadata(&output.stdout)
}

/// The first error line Cargo printed, or its last line when none starts with `error`. A
/// ` --> path:line:col` line that follows the error is appended, and a toolchain that is not
/// installed gets the command that installs it.
fn error_message(stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let position = lines.iter().position(|line| line.starts_with("error"));
    let line = position
        .map(|index| lines[index])
        .or_else(|| lines.last().copied())
        .unwrap_or("cargo metadata failed");
    let mut message = line.strip_prefix("error: ").unwrap_or(line).to_owned();
    if let Some(location) = position.and_then(|index| {
        lines[index + 1..]
            .iter()
            .take_while(|line| !line.starts_with("error"))
            .find(|line| line.starts_with("-->"))
    }) {
        message.push(' ');
        message.push_str(location);
    }
    if let Some(toolchain) = message
        .strip_prefix("toolchain '")
        .and_then(|rest| rest.split_once("' is not installed"))
        .map(|(toolchain, _)| toolchain.to_owned())
    {
        message.push_str(&format!(", run `rustup toolchain install {toolchain}`"));
    }
    message
}

/// Packages of the resolved dependency graph of one workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Packages {
    /// Every package of the graph and of `Cargo.lock` as (name with `-` replaced by `_`,
    /// version).
    pub live: BTreeSet<(String, String)>,
    /// Names of every package of the graph and of `Cargo.lock`, with `-` replaced by `_`.
    pub names: BTreeSet<String>,
    /// Names of the workspace packages with `-` replaced by `_`.
    pub workspace: BTreeSet<String>,
    /// Names of the packages that are not from a registry or git repository, with `-`
    /// replaced by `_`.
    pub local: BTreeSet<String>,
    /// Directories of the packages that are not from a registry or git repository.
    pub local_roots: Vec<PathBuf>,
    /// Directory that holds `Cargo.lock`.
    pub workspace_root: PathBuf,
}

/// Asks Cargo for the resolved dependency graph of the workspace rooted at `workspace` and
/// adds every package that `Cargo.lock` lists.
///
/// Cargo runs offline and must not change `Cargo.lock`, so a graph that cannot be resolved
/// from what is on disk is reported as an error. Cargo needs the manifests of all packages
/// of every platform, and packages of other platforms are often not downloaded. In that case
/// the graph is resolved again for the host platform only, which proves that `Cargo.lock`
/// matches the manifests. `cargo metadata` resolves the default features only, so packages
/// behind optional features are missing from its output. `Cargo.lock` lists them, and every
/// version it lists counts as used.
pub fn resolve_packages(workspace: &Path) -> Result<Packages, Error> {
    let json = match metadata(workspace, &["--offline", "--locked"]) {
        Ok(json) => json,
        Err(first) => {
            let host = host_triple(workspace).map_err(|_| first)?;
            metadata(
                workspace,
                &["--offline", "--locked", "--filter-platform", host.as_str()],
            )?
        }
    };
    let mut packages = parse_packages(&json)?;
    let lock_file = packages.workspace_root.join("Cargo.lock");
    let text = std::fs::read_to_string(&lock_file).map_err(|source| Error::Io {
        context: format!("failed to read {}", lock_file.display()),
        source,
    })?;
    let locked = parse_lock_file(&text);
    if locked.is_empty() {
        return Err(Error::Cargo(format!(
            "{} lists no packages",
            lock_file.display()
        )));
    }
    for package in locked {
        packages.names.insert(package.name.clone());
        if package.local {
            packages.local.insert(package.name.clone());
        }
        packages.live.insert((package.name, package.version));
    }
    Ok(packages)
}

/// A `[[package]]` table of `Cargo.lock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedPackage {
    /// Name with `-` replaced by `_`.
    pub name: String,
    pub version: String,
    /// The table has no `source`, so the package is a path package.
    pub local: bool,
}

/// Reads the packages a `Cargo.lock` file lists. A file that cannot be read lists none.
pub fn read_lock_file(path: &Path) -> Vec<LockedPackage> {
    std::fs::read_to_string(path)
        .map(|text| parse_lock_file(&text))
        .unwrap_or_default()
}

/// Reads the `[[package]]` tables of a `Cargo.lock` file.
fn parse_lock_file(text: &str) -> Vec<LockedPackage> {
    #[derive(Default)]
    struct Table {
        package: bool,
        name: Option<String>,
        version: Option<String>,
        source: bool,
    }
    let mut packages = Vec::new();
    let mut finish = |table: Table| {
        if let (true, Some(name), Some(version)) = (table.package, table.name, table.version) {
            packages.push(LockedPackage {
                name: name.replace('-', "_"),
                version,
                local: !table.source,
            });
        }
    };
    let mut table = Table::default();
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            finish(std::mem::take(&mut table));
            table.package = line == "[[package]]";
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"').to_owned();
        match key.trim() {
            "name" => table.name = Some(value),
            "version" => table.version = Some(value),
            "source" => table.source = true,
            _ => {}
        }
    }
    finish(table);
    packages
}

/// Runs `cargo metadata` for the manifest at the root of `workspace` and returns its output.
fn metadata(workspace: &Path, extra: &[&str]) -> Result<Vec<u8>, Error> {
    let output = Command::new("cargo")
        .current_dir(workspace)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .args(["metadata", "--format-version", "1"])
        .args(extra)
        .arg("--manifest-path")
        .arg(workspace.join("Cargo.toml"))
        .output()
        .map_err(|source| Error::Io {
            context: "failed to run cargo".to_owned(),
            source,
        })?;
    if !output.status.success() {
        return Err(Error::Cargo(error_message(&output.stderr)));
    }
    Ok(output.stdout)
}

fn parse_packages(json: &[u8]) -> Result<Packages, Error> {
    let value: Value = serde_json::from_slice(json)
        .map_err(|err| Error::Cargo(format!("unreadable cargo metadata output: {err}")))?;
    let packages = value
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Cargo("cargo metadata reported no packages".to_owned()))?;
    let members: BTreeSet<&str> = value
        .get("workspace_members")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut result = Packages::default();
    for package in packages {
        let text = |key: &str| package.get(key).and_then(Value::as_str);
        let (Some(name), Some(version)) = (text("name"), text("version")) else {
            return Err(Error::Cargo(
                "cargo metadata listed a package without name or version".to_owned(),
            ));
        };
        let name = name.replace('-', "_");
        if text("id").is_some_and(|id| members.contains(id)) {
            result.workspace.insert(name.clone());
        }
        if text("source").is_none() {
            result.local.insert(name.clone());
            if let Some(dir) = text("manifest_path").and_then(|path| Path::new(path).parent()) {
                result.local_roots.push(dir.to_path_buf());
            }
        }
        result.names.insert(name.clone());
        result.live.insert((name, version.to_owned()));
    }
    result.workspace_root = value
        .get("workspace_root")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| Error::Cargo("cargo metadata reported no workspace root".to_owned()))?;
    Ok(result)
}

/// Runs a Cargo subcommand that reads the dependency graph of the workspace containing `dir`.
///
/// `--locked` makes Cargo fail instead of creating or updating `Cargo.lock` and `--offline`
/// keeps it from touching the network, so a missing download fails fast.
fn locked_offline(dir: &Path, args: &[&str]) -> Result<Vec<u8>, Error> {
    let output = Command::new("cargo")
        .current_dir(dir)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .args(args)
        .args(["--locked", "--offline"])
        .output()
        .map_err(|source| Error::Io {
            context: "failed to run cargo".to_owned(),
            source,
        })?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let message = error_message(&output.stderr);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if message.contains("--locked") {
        return Err(Error::Cargo(
            "Cargo.lock is missing or out of date, and descale never writes it. Run `cargo check` to update it, then try again"
                .to_owned(),
        ));
    }
    if stderr.contains("offline") {
        return Err(Error::Cargo(format!(
            "{message}. descale does not use the network, run `cargo fetch` while online, then try again"
        )));
    }
    Err(Error::Cargo(message))
}

/// Asks Cargo for the resolved dependency graph of the workspace that contains `dir`, with
/// `extra` arguments such as `--filter-platform <triple>` or `--no-deps`. Without them every
/// platform counts. See [`locked_offline`] for the flags.
pub fn resolve_graph(dir: &Path, extra: &[&str]) -> Result<Value, Error> {
    let mut args = vec!["metadata", "--format-version", "1"];
    args.extend_from_slice(extra);
    let output = locked_offline(dir, &args)?;
    serde_json::from_slice(&output)
        .map_err(|err| Error::Cargo(format!("unreadable cargo metadata output: {err}")))
}

/// Runs `cargo tree --workspace --prefix depth` with `edges` such as `normal,build` and the
/// `format` string. Without `target` Cargo picks the platform from its configuration.
pub fn tree(dir: &Path, edges: &str, format: &str, target: Option<&str>) -> Result<String, Error> {
    let mut args = vec![
        "tree",
        "--workspace",
        "--prefix",
        "depth",
        "-e",
        edges,
        "--format",
        format,
    ];
    if let Some(target) = target {
        args.extend(["--target", target]);
    }
    locked_offline(dir, &args).map(|output| String::from_utf8_lossy(&output).into_owned())
}

/// The target triple of the host, as reported by the compiler that Cargo uses in `dir`.
pub fn host_triple(dir: &Path) -> Result<String, Error> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc)
        .current_dir(dir)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .arg("-vV")
        .output()
        .map_err(|source| Error::Io {
            context: "failed to run rustc".to_owned(),
            source,
        })?;
    if !output.status.success() {
        return Err(Error::Rustc(error_message(&output.stderr)));
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(|host| host.trim().to_owned())
        .ok_or_else(|| Error::Rustc("rustc -vV did not report a host target".to_owned()))
}

/// The output of `rustc --print cfg` for `triple` with the extra `--cfg` flags in `cfgs`.
/// Fails with the message of rustc, for example when it does not know the target.
pub fn target_cfg(dir: &Path, triple: &str, cfgs: &[String]) -> Result<String, Error> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let mut command = Command::new(rustc);
    command
        .current_dir(dir)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .args(["--print", "cfg", "--target", triple]);
    for cfg in cfgs {
        command.args(["--cfg", cfg]);
    }
    let output = command.output().map_err(|source| Error::Io {
        context: "failed to run rustc".to_owned(),
        source,
    })?;
    if !output.status.success() {
        return Err(Error::Rustc(error_message(&output.stderr)));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Names of the packages that live inside `workspace`, with `-` replaced by `_`.
///
/// This includes workspace members and path dependencies that are not members, which Cargo
/// hashes relative to the workspace root so their units look identical in every worktree.
/// The dependency graph is resolved, offline first.
pub fn local_packages(workspace: &Path) -> Result<LocalPackages, Error> {
    let root = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let mut last_error = None;
    for offline in [true, false] {
        let mut command = Command::new("cargo");
        command
            .current_dir(workspace)
            .env("RUSTUP_AUTO_INSTALL", "0")
            .args(["metadata", "--format-version", "1", "--manifest-path"])
            .arg(workspace.join("Cargo.toml"));
        if offline {
            command.arg("--offline");
        }
        let output = command.output().map_err(|source| Error::Io {
            context: "failed to run cargo".to_owned(),
            source,
        })?;
        if output.status.success() {
            return parse_local_packages(&output.stdout, &root);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        last_error = stderr
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("error"))
            .map(|line| line.strip_prefix("error: ").unwrap_or(line).to_owned());
    }
    Err(Error::Cargo(
        last_error.unwrap_or_else(|| "cargo metadata failed".to_owned()),
    ))
}

/// The packages that live inside a workspace directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalPackages {
    /// Package names with `-` replaced by `_`.
    pub names: BTreeSet<String>,
    /// Directories that hold the manifests of those packages.
    pub dirs: Vec<PathBuf>,
    /// The same directories by package name, for packages that share a name.
    pub roots: std::collections::BTreeMap<String, Vec<PathBuf>>,
}

fn parse_local_packages(json: &[u8], root: &Path) -> Result<LocalPackages, Error> {
    let value: Value = serde_json::from_slice(json)
        .map_err(|err| Error::Cargo(format!("unreadable cargo metadata output: {err}")))?;
    let packages = value
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Cargo("cargo metadata listed no packages".to_owned()))?;
    let mut found = LocalPackages::default();
    for package in packages {
        let local = package.get("source").is_none_or(Value::is_null);
        let manifest = package
            .get("manifest_path")
            .and_then(Value::as_str)
            .map(Path::new)
            .map(|path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf()));
        let inside = manifest.as_ref().is_some_and(|path| path.starts_with(root));
        if let (true, true, Some(name)) =
            (local, inside, package.get("name").and_then(Value::as_str))
        {
            let name = name.replace('-', "_");
            if let Some(dir) = manifest.as_deref().and_then(Path::parent) {
                found.dirs.push(dir.to_path_buf());
                found
                    .roots
                    .entry(name.clone())
                    .or_default()
                    .push(dir.to_path_buf());
            }
            found.names.insert(name);
        }
    }
    Ok(found)
}

fn parse_metadata(json: &[u8]) -> Result<BuildDirs, Error> {
    let value: Value = serde_json::from_slice(json)
        .map_err(|err| Error::Cargo(format!("unreadable cargo metadata output: {err}")))?;
    build_dirs(&value)
}

/// Reads the build directories and package names from `cargo metadata` output. Output made
/// with `--no-deps` lists only the workspace packages, other output lists every package.
pub fn build_dirs(value: &Value) -> Result<BuildDirs, Error> {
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

    use super::{error_message, parse_lock_file, parse_metadata, parse_packages};

    #[test]
    fn error_messages_keep_the_location_and_name_the_missing_toolchain() {
        let manifest = b"error: invalid type: integer `2021`, expected a string or workspace\n --> m/Cargo.toml:4:11\n  |\n4 | edition = 2021\n  |           ^^^^\nerror: failed to load manifest for workspace member\n";
        assert_eq!(
            error_message(manifest),
            "invalid type: integer `2021`, expected a string or workspace --> m/Cargo.toml:4:11"
        );
        let toolchain = b"error: toolchain '1.42.0-aarch64-apple-darwin' is not installed\nhelp: run `rustup toolchain install` to install it\n";
        assert_eq!(
            error_message(toolchain),
            "toolchain '1.42.0-aarch64-apple-darwin' is not installed, run `rustup toolchain install 1.42.0-aarch64-apple-darwin`"
        );
    }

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
    fn local_packages_include_path_dependencies_inside_the_workspace_only() {
        let json = br#"{"packages":[
            {"name":"app","source":null,"manifest_path":"/w/app/Cargo.toml"},
            {"name":"vendored-lib","source":null,"manifest_path":"/w/app/vendor/lib/Cargo.toml"},
            {"name":"sibling","source":null,"manifest_path":"/other/sibling/Cargo.toml"},
            {"name":"serde","source":"registry+https://github.com/rust-lang/crates.io-index","manifest_path":"/w/app/serde/Cargo.toml"}
        ]}"#;
        let found = super::parse_local_packages(json, std::path::Path::new("/w/app")).unwrap();
        let names: Vec<&str> = found.names.iter().map(String::as_str).collect();
        assert_eq!(names, ["app", "vendored_lib"]);
        assert_eq!(
            found.dirs,
            [PathBuf::from("/w/app"), PathBuf::from("/w/app/vendor/lib")]
        );
        assert_eq!(
            found.roots["vendored_lib"],
            [PathBuf::from("/w/app/vendor/lib")]
        );
    }

    #[test]
    fn build_directory_defaults_to_target_directory() {
        let json = br#"{"packages":[],"target_directory":"/w/target","version":1}"#;
        let dirs = parse_metadata(json).unwrap();
        assert_eq!(dirs.build, dirs.target);
    }

    #[test]
    fn collects_the_resolved_packages_and_the_workspace_members() {
        let json = br#"{"packages":[
            {"name":"my-app","version":"0.1.0","id":"path+file:///w#my-app@0.1.0","source":null,"manifest_path":"/w/Cargo.toml"},
            {"name":"serde","version":"1.0.200","id":"registry+x#serde@1.0.200","source":"registry+x","manifest_path":"/r/serde-1.0.200/Cargo.toml"},
            {"name":"proc-macro2","version":"1.0.86","id":"registry+x#proc-macro2@1.0.86","source":"registry+x","manifest_path":"/r/p/Cargo.toml"}
        ],"workspace_members":["path+file:///w#my-app@0.1.0"],"workspace_root":"/w","target_directory":"/w/target","version":1}"#;
        let packages = parse_packages(json).unwrap();
        assert!(
            packages
                .live
                .contains(&("serde".to_owned(), "1.0.200".to_owned()))
        );
        assert!(
            packages
                .live
                .contains(&("proc_macro2".to_owned(), "1.0.86".to_owned()))
        );
        assert_eq!(packages.workspace.iter().collect::<Vec<_>>(), ["my_app"]);
        assert_eq!(packages.local_roots, [PathBuf::from("/w")]);
        assert_eq!(packages.local.iter().collect::<Vec<_>>(), ["my_app"]);
        assert_eq!(packages.names.len(), 3);
    }

    #[test]
    fn reads_package_versions_from_a_lock_file() {
        let text = r#"# This file is automatically @generated by Cargo.
version = 4

[[package]]
name = "proc-macro2"
version = "1.0.86"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = [
 "unicode-ident",
]

[[package]]
name = "my-app"
version = "0.1.0"
"#;
        let packages = parse_lock_file(text);
        let summary: Vec<(&str, &str, bool)> = packages
            .iter()
            .map(|package| {
                (
                    package.name.as_str(),
                    package.version.as_str(),
                    package.local,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [("proc_macro2", "1.0.86", false), ("my_app", "0.1.0", true)]
        );
    }
}
