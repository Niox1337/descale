//! Evaluation of `[target.'...'.dependencies]` platforms against the target cargo builds for.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::lexer::{Token, Tokens, tokenize};

/// The target cargo compiles for by default: `build.target` when configured, the host otherwise.
#[derive(Debug, Clone, Default)]
pub struct Host {
    pub triple: String,
    /// `rustc --print cfg` entries as name and optional value.
    pub cfg: Vec<(String, Option<String>)>,
}

impl Host {
    /// Asks `rustc` in `dir`, which honors toolchain overrides, for the default target.
    pub fn detect(dir: &Path) -> Option<Host> {
        let configured = configured_target(dir);
        let rustc = |args: &[&str]| -> Option<String> {
            let output = Command::new("rustc")
                .current_dir(dir)
                .env("RUSTUP_AUTO_INSTALL", "0")
                .args(args)
                .output()
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
        };
        if let Some(target) = configured {
            let cfg = rustc(&["--print", "cfg", "--target", &target])?;
            let triple = Path::new(&target)
                .file_stem()
                .filter(|_| target.ends_with(".json"))
                .map_or_else(
                    || target.clone(),
                    |stem| stem.to_string_lossy().into_owned(),
                );
            return Some(Host {
                triple,
                cfg: parse_cfg(&cfg),
            });
        }
        let version = rustc(&["-vV"])?;
        let triple = version
            .lines()
            .find_map(|line| line.strip_prefix("host: "))?
            .trim()
            .to_owned();
        let cfg = rustc(&["--print", "cfg"])?;
        Some(Host {
            triple,
            cfg: parse_cfg(&cfg),
        })
    }

    /// Whether a dependency table for `platform`, a target triple or a `cfg(..)` expression,
    /// applies to the host.
    pub fn matches(&self, platform: &str) -> bool {
        let platform = platform.trim();
        let Some(inner) = platform
            .strip_prefix("cfg(")
            .and_then(|rest| rest.strip_suffix(')'))
        else {
            return platform == self.triple;
        };
        let tokens = Tokens::new(tokenize(inner, false));
        self.eval(&tokens, 0, tokens.len())
    }

    fn eval(&self, tokens: &Tokens, start: usize, end: usize) -> bool {
        let Some(name) = tokens.ident(start) else {
            return false;
        };
        match name {
            "all" | "any" | "not" if tokens.is_punct(start + 1, '(') => {
                let close = tokens.close(start + 1).min(end);
                let mut results = Vec::new();
                let mut i = start + 2;
                while i < close {
                    let mut j = i;
                    while j < close && !tokens.is_punct(j, ',') {
                        j = if tokens.is_open(j) {
                            tokens.close(j) + 1
                        } else {
                            j + 1
                        };
                    }
                    if j > i {
                        results.push(self.eval(tokens, i, j));
                    }
                    i = j + 1;
                }
                match name {
                    "all" => results.iter().all(|r| *r),
                    "any" => results.iter().any(|r| *r),
                    _ => !results.first().copied().unwrap_or(false),
                }
            }
            _ => {
                let value = match (tokens.is_punct(start + 1, '='), tokens.get(start + 2)) {
                    (true, Some(Token::Str(value))) => Some(value.as_str()),
                    _ => None,
                };
                self.cfg
                    .iter()
                    .any(|(key, set)| key == name && set.as_deref() == value)
            }
        }
    }
}

/// The `build.target` that cargo uses in `dir`, from `CARGO_BUILD_TARGET` or the nearest cargo
/// configuration file that sets it. A list of targets yields its first entry.
pub fn configured_target(dir: &Path) -> Option<String> {
    if let Some(target) = std::env::var("CARGO_BUILD_TARGET")
        .ok()
        .filter(|target| !target.is_empty())
    {
        return Some(target);
    }
    let mut files: Vec<PathBuf> = Vec::new();
    for ancestor in dir.ancestors() {
        files.push(ancestor.join(".cargo/config.toml"));
        files.push(ancestor.join(".cargo/config"));
    }
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")));
    if let Some(home) = cargo_home {
        files.push(home.join("config.toml"));
        files.push(home.join("config"));
    }
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Ok(document) = text.parse::<toml_edit::DocumentMut>() else {
            continue;
        };
        let Some(target) = document.get("build").and_then(|build| build.get("target")) else {
            continue;
        };
        let value = target.as_str().map(str::to_owned).or_else(|| {
            target.as_array().and_then(|array| {
                array
                    .iter()
                    .find_map(|value| value.as_str().map(str::to_owned))
            })
        });
        let Some(value) = value else { continue };
        // A relative path to a target specification is relative to the directory holding `.cargo`.
        if value.ends_with(".json") {
            let base = file.parent().and_then(Path::parent).unwrap_or(dir);
            return Some(base.join(&value).display().to_string());
        }
        return Some(value);
    }
    None
}

fn parse_cfg(text: &str) -> Vec<(String, Option<String>)> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| match line.split_once('=') {
            Some((key, value)) => (
                key.trim().to_owned(),
                Some(value.trim().trim_matches('"').to_owned()),
            ),
            None => (line.to_owned(), None),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{Host, configured_target, parse_cfg};

    #[test]
    fn reads_the_build_target_from_the_nearest_cargo_config() {
        if std::env::var_os("CARGO_BUILD_TARGET").is_some() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("crates/app");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(temp.path().join(".cargo")).unwrap();
        std::fs::write(
            temp.path().join(".cargo/config.toml"),
            "[build]\ntarget = [\"wasm32-unknown-unknown\", \"x86_64-unknown-linux-gnu\"]\n",
        )
        .unwrap();
        assert_eq!(
            configured_target(&nested).as_deref(),
            Some("wasm32-unknown-unknown")
        );
    }

    #[test]
    fn evaluates_cfg_expressions_and_triples() {
        let host = Host {
            triple: "aarch64-apple-darwin".to_owned(),
            cfg: parse_cfg(
                "unix\ntarget_os=\"macos\"\ntarget_family=\"unix\"\ntarget_pointer_width=\"64\"\n",
            ),
        };
        assert!(host.matches("cfg(unix)"));
        assert!(!host.matches("cfg(windows)"));
        assert!(host.matches("cfg(any(windows, target_os = \"macos\"))"));
        assert!(host.matches("cfg(all(unix, not(target_os = \"linux\")))"));
        assert!(!host.matches("cfg(not(unix))"));
        assert!(host.matches("aarch64-apple-darwin"));
        assert!(!host.matches("x86_64-pc-windows-msvc"));
    }
}
