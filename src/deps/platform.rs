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
    /// `None` when every platform counts. The first one when several are configured.
    pub triple: Option<String>,
    pub origin: Origin,
    /// Further triples of a `build.target` list, which Cargo builds for as well.
    pub more: Vec<String>,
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
        let mut triples = triple.clone();
        for more in &self.more {
            triples.push_str(", ");
            triples.push_str(more);
        }
        format!(
            "Dependencies used on {triples} are counted ({origin}), pass `--target <triple>` or `--target {ALL_TARGETS}` to change it."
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
            more: Vec::new(),
        });
    }
    if let Some(triple) = env::var("CARGO_BUILD_TARGET")
        .ok()
        .filter(|triple| !triple.is_empty())
    {
        return Ok(Platform {
            triple: Some(triple),
            origin: Origin::Environment,
            more: Vec::new(),
        });
    }
    if let Some((mut triples, path)) = configured_target(dir) {
        let first = triples.remove(0);
        return Ok(Platform {
            triple: Some(first),
            origin: Origin::Config(path),
            more: triples,
        });
    }
    Ok(Platform {
        triple: Some(cargo_dirs::host_triple(dir)?),
        origin: Origin::Host,
        more: Vec::new(),
    })
}

/// The first `build.target` of the configuration files Cargo reads for `dir`, nearest first.
fn configured_target(dir: &Path) -> Option<(Vec<String>, PathBuf)> {
    let cargo_home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| crate::report::home_directory().map(|home| home.join(".cargo")));
    let mut candidates: Vec<PathBuf> = dir
        .ancestors()
        .flat_map(|ancestor| {
            [
                ancestor.join(".cargo/config.toml"),
                ancestor.join(".cargo/config"),
            ]
        })
        .collect();
    if let Some(home) = cargo_home {
        candidates.extend([home.join("config.toml"), home.join("config")]);
    }
    candidates.into_iter().find_map(|path| {
        let text = fs::read_to_string(&path).ok()?;
        build_target(&text).map(|triple| (triple, path))
    })
}

/// Reads `build.target` from the text of a Cargo configuration file, a string or a list of
/// strings. Returns `None` when the key is missing or the file is no valid TOML.
fn build_target(text: &str) -> Option<Vec<String>> {
    let document = text.parse::<toml_edit::DocumentMut>().ok()?;
    let value = document.get("build")?.get("target")?;
    let triples: Vec<String> = match value.as_str() {
        Some(triple) => vec![triple.to_owned()],
        None => value
            .as_array()?
            .iter()
            .filter_map(|entry| entry.as_str().map(str::to_owned))
            .collect(),
    };
    Some(triples)
        .filter(|triples| !triples.is_empty() && triples.iter().all(|triple| !triple.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::build_target;

    fn first(text: &str) -> Option<String> {
        build_target(text).map(|mut triples| triples.remove(0))
    }

    #[test]
    fn reads_build_target_in_its_common_spellings() {
        assert_eq!(
            first("[build]\ntarget = \"x86_64-pc-windows-gnu\"\n").as_deref(),
            Some("x86_64-pc-windows-gnu")
        );
        assert_eq!(
            build_target(
                "# comment\n[alias]\nb = \"build\"\n[build]\njobs = 4\ntarget = [\n  \"wasm32-unknown-unknown\",\n  \"x86_64-unknown-linux-gnu\",\n]\n"
            ),
            Some(vec![
                "wasm32-unknown-unknown".to_owned(),
                "x86_64-unknown-linux-gnu".to_owned()
            ])
        );
        assert_eq!(
            first("build.target = 'aarch64-apple-darwin'\n").as_deref(),
            Some("aarch64-apple-darwin")
        );
        assert_eq!(
            first("build = { target = \"thumbv7em-none-eabihf\" }\n").as_deref(),
            Some("thumbv7em-none-eabihf")
        );
        assert_eq!(
            first("build = { target-dir = \"target\", target = \"x86_64-unknown-linux-gnu\" }\n")
                .as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            build_target("[target.x86_64-pc-windows-msvc]\nlinker = \"lld\"\n"),
            None
        );
        assert_eq!(
            build_target("[build]\nrustflags = [\"--cfg\", \"x\"]\n"),
            None
        );
    }
}
