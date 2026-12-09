//! The platform whose dependencies `descale deps` counts.
//!
//! Cargo itself picks the platform from `--target`, `CARGO_BUILD_TARGET`, `build.target` in
//! its configuration files and finally the host. The same order is followed here to name the
//! platform in the output. `cargo tree` applies the configuration on its own, so a
//! configuration this reader does not understand only affects the printed name.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::cargo_dirs;
use crate::error::Error;

/// Value of `--target` that keeps the dependencies of every platform.
pub const ALL_TARGETS: &str = "all";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Option,
    Environment,
    Config(PathBuf),
    Host,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    /// `None` when every platform counts.
    pub triple: Option<String>,
    pub origin: Origin,
}

impl Platform {
    /// Whether builds for this platform live in a directory named after the triple.
    pub fn is_cross(&self) -> bool {
        self.origin != Origin::Host && self.triple.is_some()
    }

    /// How the platform was chosen, for the notes of the output.
    pub fn describe(&self) -> String {
        let Some(triple) = &self.triple else {
            return "Dependencies of every platform are counted.".to_owned();
        };
        let origin = match &self.origin {
            Origin::Option => "from --target".to_owned(),
            Origin::Environment => "from CARGO_BUILD_TARGET".to_owned(),
            Origin::Config(path) => format!("from build.target in {}", path.display()),
            Origin::Host => "the host, no build.target is configured".to_owned(),
        };
        format!(
            "Dependencies used on {triple} are counted ({origin}), pass `--target <triple>` or `--target {ALL_TARGETS}` to change it."
        )
    }
}

/// Chooses the platform for the workspace in `dir`. The host is only asked for when nothing
/// else names a platform.
pub fn choose(dir: &Path, option: Option<&str>) -> Result<Platform, Error> {
    if let Some(option) = option {
        return Ok(Platform {
            triple: (option != ALL_TARGETS).then(|| option.to_owned()),
            origin: Origin::Option,
        });
    }
    if let Some(triple) = env::var("CARGO_BUILD_TARGET").ok().filter(|triple| !triple.is_empty()) {
        return Ok(Platform {
            triple: Some(triple),
            origin: Origin::Environment,
        });
    }
    if let Some((triple, path)) = configured_target(dir) {
        return Ok(Platform {
            triple: Some(triple),
            origin: Origin::Config(path),
        });
    }
    Ok(Platform {
        triple: Some(cargo_dirs::host_triple(dir)?),
        origin: Origin::Host,
    })
}

/// The first `build.target` of the configuration files Cargo reads for `dir`, nearest first.
fn configured_target(dir: &Path) -> Option<(String, PathBuf)> {
    let cargo_home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| crate::report::home_directory().map(|home| home.join(".cargo")));
    let mut candidates: Vec<PathBuf> = dir
        .ancestors()
        .flat_map(|ancestor| [ancestor.join(".cargo/config.toml"), ancestor.join(".cargo/config")])
        .collect();
    if let Some(home) = cargo_home {
        candidates.extend([home.join("config.toml"), home.join("config")]);
    }
    candidates.into_iter().find_map(|path| {
        let text = fs::read_to_string(&path).ok()?;
        build_target(&text).map(|triple| (triple, path))
    })
}

/// Reads `build.target` from the text of a Cargo configuration file. A list of targets yields
/// its first entry.
///
/// shortcut: understands `[build]` tables, dotted keys and one line inline tables and arrays,
/// upgrade to a TOML parser when multi line values have to be supported.
fn build_target(text: &str) -> Option<String> {
    let mut table = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            table = header.trim_end_matches(']').trim().replace(['"', ' '], "");
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().replace(['"', ' '], "");
        let full = if table.is_empty() { key } else { format!("{table}.{key}") };
        let value = value.trim();
        if full == "build.target" {
            return first_string(value);
        }
        if full == "build" && value.starts_with('{') {
            let inner = value.split("target").nth(1)?;
            return first_string(inner.trim_start().strip_prefix('=')?.trim());
        }
    }
    None
}

/// The first quoted string of `value`, which may be a string or an array of strings.
fn first_string(value: &str) -> Option<String> {
    let start = value.find(['"', '\''])?;
    let quote = value[start..].chars().next()?;
    let rest = &value[start + 1..];
    let end = rest.find(quote)?;
    Some(rest[..end].to_owned()).filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::build_target;

    #[test]
    fn reads_build_target_in_its_common_spellings() {
        assert_eq!(build_target("[build]\ntarget = \"x86_64-pc-windows-gnu\"\n").as_deref(), Some("x86_64-pc-windows-gnu"));
        assert_eq!(
            build_target("# comment\n[alias]\nb = \"build\"\n[build]\njobs = 4\ntarget = [\"wasm32-unknown-unknown\", \"x86_64-unknown-linux-gnu\"]\n")
                .as_deref(),
            Some("wasm32-unknown-unknown")
        );
        assert_eq!(build_target("build.target = 'aarch64-apple-darwin'\n").as_deref(), Some("aarch64-apple-darwin"));
        assert_eq!(build_target("build = { target = \"thumbv7em-none-eabihf\" }\n").as_deref(), Some("thumbv7em-none-eabihf"));
        assert_eq!(build_target("[target.x86_64-pc-windows-msvc]\nlinker = \"lld\"\n"), None);
        assert_eq!(build_target("[build]\nrustflags = [\"--cfg\", \"x\"]\n"), None);
    }
}
