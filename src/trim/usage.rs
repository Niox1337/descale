//! Collects the names that workspace code uses.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::lexer::{Token, Tokens, tokenize};

/// Names found in the source files of one package.
#[derive(Debug, Default, Clone)]
pub struct Usage {
    /// For every path segment, the segments that follow it in some path. A path segment equal to
    /// a crate name therefore lists what the code names inside that crate.
    pub qualified: HashMap<String, HashSet<String>>,
    /// Identifiers after `.` or `::`, which covers method calls and associated items.
    pub members: HashSet<String>,
    /// Identifiers followed by `!`.
    pub macros: HashSet<String>,
    /// Every identifier.
    pub idents: HashSet<String>,
    /// Crate names that the package re-exports with `pub use` or `pub extern crate`.
    pub reexported: HashSet<String>,
    /// Alias to the name it stands for, from `use x as y` and `extern crate x as y`.
    aliases: Vec<(String, String)>,
}

impl Usage {
    /// Adds what `other` uses.
    pub fn merge(&mut self, other: &Usage) {
        for (root, names) in &other.qualified {
            self.qualified
                .entry(root.clone())
                .or_default()
                .extend(names.iter().cloned());
        }
        self.members.extend(other.members.iter().cloned());
        self.macros.extend(other.macros.iter().cloned());
        self.idents.extend(other.idents.iter().cloned());
        self.reexported.extend(other.reexported.iter().cloned());
        self.aliases.extend(other.aliases.iter().cloned());
    }

    /// Names used inside the crate imported as `name`, including through aliases.
    pub fn inside(&self, name: &str) -> HashSet<&str> {
        let mut roots = vec![name];
        for (alias, target) in &self.aliases {
            if target == name {
                roots.push(alias);
            }
        }
        roots
            .iter()
            .filter_map(|root| self.qualified.get(*root))
            .flatten()
            .map(String::as_str)
            .collect()
    }

    pub fn scan_text(&mut self, text: &str) {
        let tokens = Tokens::new(tokenize(text, true));
        let mut globbed: Vec<String> = Vec::new();
        let mut i = 0;
        while i < tokens.len() {
            #[allow(
                clippy::single_match,
                reason = "further token kinds are matched here when the scan grows"
            )]
            match tokens.get(i) {
                Some(Token::Ident(ident)) => {
                    self.idents.insert(ident.clone());
                    if i > 0
                        && (tokens.is_punct(i - 1, '.')
                            || (tokens.is_punct(i - 1, ':')
                                && i > 1
                                && tokens.is_punct(i - 2, ':')))
                    {
                        self.members.insert(ident.clone());
                    }
                    if tokens.is_punct(i + 1, '!') && !tokens.is_punct(i + 2, '=') {
                        self.macros.insert(ident.clone());
                    }
                    if ident == "use"
                        || (ident == "crate" && i > 0 && tokens.is_ident(i - 1, "extern"))
                    {
                        let public = is_public(&tokens, i);
                        let end = (i..tokens.len())
                            .find(|&k| tokens.is_punct(k, ';'))
                            .unwrap_or(tokens.len());
                        let mut paths = Vec::new();
                        use_tree(&tokens, i + 1, end, &mut Vec::new(), &mut paths);
                        for path in paths {
                            if let Some(alias) = path.alias.clone() {
                                if let Some(last) = path.segments.last() {
                                    self.aliases.push((alias, last.clone()));
                                }
                            }
                            if path.glob {
                                globbed.extend(path.segments.iter().cloned());
                            }
                            if public {
                                self.reexported.extend(path.segments.first().cloned());
                            }
                            self.add_path(&path.segments);
                        }
                        i = end;
                        continue;
                    }
                    let start = !(i >= 2
                        && tokens.is_punct(i - 1, ':')
                        && tokens.is_punct(i - 2, ':')
                        && i >= 3
                        && (tokens.ident(i - 3).is_some() || tokens.is_punct(i - 3, '>')));
                    if start && tokens.is_punct(i + 1, ':') && tokens.is_punct(i + 2, ':') {
                        let (segments, end) = path_at(&tokens, i);
                        self.add_path(&segments);
                        for k in i + 1..end {
                            if let Some(ident) = tokens.ident(k) {
                                self.idents.insert(ident.to_owned());
                                if tokens.is_punct(k - 1, ':') {
                                    self.members.insert(ident.to_owned());
                                }
                                if tokens.is_punct(k + 1, '!') {
                                    self.macros.insert(ident.to_owned());
                                }
                            }
                        }
                        i = end;
                        continue;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        if !globbed.is_empty() {
            // A glob import can bring any name of the file into scope from those modules.
            let all: Vec<String> = tokens
                .tokens
                .iter()
                .filter_map(|token| token.ident().map(str::to_owned))
                .collect();
            for root in globbed {
                self.qualified
                    .entry(root)
                    .or_default()
                    .extend(all.iter().cloned());
            }
        }
    }

    fn add_path(&mut self, segments: &[String]) {
        for (index, segment) in segments.iter().enumerate() {
            if index + 1 < segments.len() {
                self.qualified
                    .entry(segment.clone())
                    .or_default()
                    .extend(segments[index + 1..].iter().cloned());
            }
        }
    }
}

/// Scans every Rust file of the package rooted at `root`, leaving out nested packages.
pub fn scan_package(root: &Path) -> Usage {
    let mut usage = Usage::default();
    for file in package_files(root) {
        if let Ok(text) = fs::read_to_string(&file) {
            usage.scan_text(&text);
        }
    }
    usage
}

fn package_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let nested = path.join("Cargo.toml").is_file();
                if !name.starts_with('.') && name != "target" && !nested {
                    pending.push(path);
                }
            } else if name.ends_with(".rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn is_public(tokens: &Tokens, keyword: usize) -> bool {
    let mut k = keyword;
    if k >= 1 && tokens.is_ident(k - 1, "extern") {
        k -= 1;
    }
    if k >= 1 && tokens.is_ident(k - 1, "pub") {
        return true;
    }
    // `pub(crate) use` is not a re-export to other packages.
    false
}

/// A path collected from a `use` tree.
#[derive(Debug, Default)]
pub(super) struct UsePath {
    pub(super) segments: Vec<String>,
    pub(super) alias: Option<String>,
    pub(super) glob: bool,
}

/// Expands the `use` tree in `start..end` into separate paths.
pub(super) fn use_tree(
    tokens: &Tokens,
    start: usize,
    end: usize,
    prefix: &mut Vec<String>,
    out: &mut Vec<UsePath>,
) {
    let depth = prefix.len();
    let mut i = start;
    let mut current: Option<UsePath> = None;
    let finish =
        |current: &mut Option<UsePath>, prefix: &mut Vec<String>, out: &mut Vec<UsePath>| {
            if let Some(mut path) = current.take() {
                if path.segments.is_empty() && path.alias.is_none() && !path.glob {
                    prefix.truncate(depth);
                    return;
                }
                let mut segments = prefix.clone();
                segments.append(&mut path.segments);
                path.segments = segments;
                out.push(path);
            }
            prefix.truncate(depth);
        };
    while i < end {
        match tokens.get(i) {
            Some(Token::Ident(word)) if word == "as" => {
                if let (Some(path), Some(alias)) = (current.as_mut(), tokens.ident(i + 1)) {
                    path.alias = Some(alias.to_owned());
                }
                i += 2;
                continue;
            }
            Some(Token::Ident(word)) => {
                let path = current.get_or_insert_with(UsePath::default);
                if word != "self" || path.segments.is_empty() && depth == 0 {
                    path.segments.push(word.clone());
                }
            }
            Some(Token::Punct('*')) => current.get_or_insert_with(UsePath::default).glob = true,
            Some(Token::Punct('{')) => {
                let close = tokens.close(i).min(end);
                let mut inner_prefix = prefix.clone();
                if let Some(path) = current.take() {
                    inner_prefix.extend(path.segments);
                }
                // The prefix itself is also a path, which records the crate even for `use a::{}`.
                if inner_prefix.len() > depth {
                    out.push(UsePath {
                        segments: inner_prefix.clone(),
                        alias: None,
                        glob: false,
                    });
                }
                use_tree(tokens, i + 1, close, &mut inner_prefix, out);
                i = close + 1;
                continue;
            }
            Some(Token::Punct(',')) => finish(&mut current, prefix, out),
            _ => {}
        }
        i += 1;
    }
    finish(&mut current, prefix, out);
}

/// Reads the path that starts at `start` and returns its segments and the index after it.
fn path_at(tokens: &Tokens, start: usize) -> (Vec<String>, usize) {
    let mut segments = vec![tokens.ident(start).unwrap_or("").to_owned()];
    let mut i = start + 1;
    while tokens.is_punct(i, ':') && tokens.is_punct(i + 1, ':') {
        i += 2;
        if let Some(ident) = tokens.ident(i) {
            segments.push(ident.to_owned());
            i += 1;
        } else if tokens.is_punct(i, '<') {
            let mut depth = 0i32;
            while i < tokens.len() {
                if tokens.is_punct(i, '<') {
                    depth += 1;
                } else if tokens.is_punct(i, '>') && !tokens.is_punct(i - 1, '-') {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                } else if tokens.is_punct(i, ';') || tokens.is_punct(i, '{') {
                    break;
                }
                i += 1;
            }
        } else {
            break;
        }
    }
    (segments, i)
}

#[cfg(test)]
mod tests {
    use super::Usage;

    fn scanned(text: &str) -> Usage {
        let mut usage = Usage::default();
        usage.scan_text(text);
        usage
    }

    #[test]
    fn collects_names_used_inside_a_crate() {
        let usage = scanned(
            r#"
            use tokio::{net::TcpListener, io::{self, AsyncReadExt as _}};
            use serde::Deserialize as De;
            #[tokio::main]
            async fn main() {
                let x = std::time::Instant::now();
                tokio::spawn(async {});
                let v: Vec<u8> = reqwest::get("u").await.unwrap().json::<Vec<u8>>().await.unwrap();
                tokio::select! {}
            }
            "#,
        );
        let tokio = usage.inside("tokio");
        for name in [
            "net",
            "TcpListener",
            "io",
            "AsyncReadExt",
            "main",
            "spawn",
            "select",
        ] {
            assert!(tokio.contains(name), "{name} missing from {tokio:?}");
        }
        assert!(!tokio.contains("time"));
        assert!(usage.inside("serde").contains("Deserialize"));
        assert!(usage.inside("reqwest").contains("get"));
        assert!(usage.members.contains("json"));
        assert!(usage.macros.contains("select"));
    }

    #[test]
    fn follows_aliases_globs_and_reexports() {
        let usage = scanned(
            r#"
            extern crate tokio as tk;
            pub use serde;
            use regex::*;
            fn f() { tk::fs::read("x"); let r = Regex::new("a"); }
            "#,
        );
        assert!(usage.inside("tokio").contains("fs"));
        assert!(usage.inside("regex").contains("Regex"));
        assert!(usage.reexported.contains("serde"));
        assert!(!usage.reexported.contains("tokio"));
    }

    #[test]
    fn reads_code_in_doc_comments() {
        let usage = scanned("/// tokio::time::sleep(d).await;\npub fn f() {}\n");
        assert!(usage.inside("tokio").contains("time"));
    }
}
