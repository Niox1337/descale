//! Evaluation of `[target.'...'.dependencies]` platforms against the host.

use std::path::Path;
use std::process::Command;

use super::lexer::{Token, Tokens, tokenize};

/// The target this machine compiles for by default.
#[derive(Debug, Clone, Default)]
pub struct Host {
    pub triple: String,
    /// `rustc --print cfg` entries as name and optional value.
    pub cfg: Vec<(String, Option<String>)>,
}

impl Host {
    /// Asks `rustc` in `dir`, which honors toolchain overrides, for the host target.
    pub fn detect(dir: &Path) -> Option<Host> {
        let rustc = |args: &[&str]| -> Option<String> {
            let output = Command::new("rustc")
                .current_dir(dir)
                .env("RUSTUP_AUTO_INSTALL", "0")
                .args(args)
                .output()
                .ok()?;
            output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
        };
        let version = rustc(&["-vV"])?;
        let triple = version.lines().find_map(|line| line.strip_prefix("host: "))?.trim().to_owned();
        let cfg = rustc(&["--print", "cfg"])?;
        Some(Host { triple, cfg: parse_cfg(&cfg) })
    }

    /// Whether a dependency table for `platform`, a target triple or a `cfg(..)` expression,
    /// applies to the host.
    pub fn matches(&self, platform: &str) -> bool {
        let platform = platform.trim();
        let Some(inner) = platform.strip_prefix("cfg(").and_then(|rest| rest.strip_suffix(')')) else {
            return platform == self.triple;
        };
        let tokens = Tokens::new(tokenize(inner, false));
        self.eval(&tokens, 0, tokens.len())
    }

    fn eval(&self, tokens: &Tokens, start: usize, end: usize) -> bool {
        let Some(name) = tokens.ident(start) else { return false };
        match name {
            "all" | "any" | "not" if tokens.is_punct(start + 1, '(') => {
                let close = tokens.close(start + 1).min(end);
                let mut results = Vec::new();
                let mut i = start + 2;
                while i < close {
                    let mut j = i;
                    while j < close && !tokens.is_punct(j, ',') {
                        j = if tokens.is_open(j) { tokens.close(j) + 1 } else { j + 1 };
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
                self.cfg.iter().any(|(key, set)| key == name && set.as_deref() == value)
            }
        }
    }
}

fn parse_cfg(text: &str) -> Vec<(String, Option<String>)> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| match line.split_once('=') {
            Some((key, value)) => (key.trim().to_owned(), Some(value.trim().trim_matches('"').to_owned())),
            None => (line.to_owned(), None),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{Host, parse_cfg};

    #[test]
    fn evaluates_cfg_expressions_and_triples() {
        let host = Host {
            triple: "aarch64-apple-darwin".to_owned(),
            cfg: parse_cfg("unix\ntarget_os=\"macos\"\ntarget_family=\"unix\"\ntarget_pointer_width=\"64\"\n"),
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
