//! The dependency graph as `cargo tree` prints it.
//!
//! `cargo tree` resolves features the way a build does, separately for the platform, for build
//! scripts and proc macros, and with or without dev dependencies. The output is read with
//! `--prefix depth --format "{p}|{f}"`, where each line is a depth, the package and its
//! features, for example `3serde_derive v1.0.228 (proc-macro)|default`. A package whose
//! dependencies were printed before ends with ` (*)` and has no children of its own.

use std::collections::{BTreeSet, HashMap};

/// The format string passed to `cargo tree --format`.
pub const FORMAT: &str = "{p}|{f}";

/// A package as `cargo tree` names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TreePackage {
    pub name: String,
    pub version: String,
    /// The text in parentheses after the version, empty for crates.io. A path for path
    /// packages, a URL for git packages.
    pub source: String,
}

#[derive(Debug, Default)]
pub struct Tree {
    pub packages: Vec<TreePackage>,
    /// Packages printed with the `(proc-macro)` marker.
    pub proc_macros: BTreeSet<usize>,
    /// Packages at depth 0, the workspace members with `--workspace`.
    pub roots: Vec<usize>,
    /// Dependency edges as `(from, to)`.
    pub edges: BTreeSet<(usize, usize)>,
    /// The distinct feature lists each package was printed with.
    pub features: Vec<BTreeSet<String>>,
}

impl Tree {
    pub fn parse(output: &str) -> Self {
        let mut tree = Tree::default();
        let mut index: HashMap<TreePackage, usize> = HashMap::new();
        let mut stack: Vec<usize> = Vec::new();
        for line in output.lines() {
            let digits = line.bytes().take_while(u8::is_ascii_digit).count();
            let Ok(depth) = line[..digits].parse::<usize>() else {
                continue;
            };
            let rest = &line[digits..];
            let (package, features) = rest.rsplit_once('|').unwrap_or((rest, ""));
            let features = features.trim_end().trim_end_matches(" (*)").trim();
            let package = package.trim_end().trim_end_matches(" (*)");
            let (package, proc_macro) = match package.strip_suffix(" (proc-macro)") {
                Some(package) => (package, true),
                None => (package, false),
            };
            let Some(parsed) = parse_package(package) else {
                continue;
            };
            let node = *index.entry(parsed.clone()).or_insert_with(|| {
                tree.packages.push(parsed);
                tree.features.push(BTreeSet::new());
                tree.packages.len() - 1
            });
            tree.features[node].insert(features.to_owned());
            if proc_macro {
                tree.proc_macros.insert(node);
            }
            stack.truncate(depth);
            match stack.last() {
                Some(&parent) => {
                    tree.edges.insert((parent, node));
                }
                None if depth == 0 && !tree.roots.contains(&node) => tree.roots.push(node),
                None => {}
            }
            stack.push(node);
        }
        tree
    }
}

/// Splits `name vVERSION (source)` into its parts.
fn parse_package(text: &str) -> Option<TreePackage> {
    let (name, rest) = text.trim().split_once(" v")?;
    let (version, source) = match rest.split_once(' ') {
        Some((version, source)) => (version, source.trim()),
        None => (rest, ""),
    };
    let source = source
        .strip_prefix('(')
        .and_then(|source| source.strip_suffix(')'))
        .unwrap_or(source);
    Some(TreePackage {
        name: name.to_owned(),
        version: version.to_owned(),
        source: source.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::Tree;

    #[test]
    fn rebuilds_edges_from_depth_prefixed_output() {
        let output = "\
0app v0.1.0 (/work/app)|default
1serde v1.0.0|derive,std
2serde_derive v1.0.0 (proc-macro)|default
3syn v2.0.0|full
4unicode-ident v1.0.0|
1util v0.1.0 (/work/a|b/util)|
2serde v1.0.0|derive,std (*)
2unicode-ident v1.0.0|
2bs v1.0.0 (https://example.com/bs?branch=main#0123abcd)|

0util v0.1.0 (/work/a|b/util)|
1serde v1.0.0|std
2serde_core v1.0.0|
";
        let tree = Tree::parse(output);
        let name = |index: usize| tree.packages[index].name.as_str();
        let edges: Vec<(&str, &str)> = tree
            .edges
            .iter()
            .map(|&(a, b)| (name(a), name(b)))
            .collect();
        assert_eq!(
            edges,
            [
                ("app", "serde"),
                ("app", "util"),
                ("serde", "serde_derive"),
                ("serde", "serde_core"),
                ("serde_derive", "syn"),
                ("syn", "unicode-ident"),
                ("util", "serde"),
                ("util", "unicode-ident"),
                ("util", "bs"),
            ]
        );
        let roots: Vec<&str> = tree.roots.iter().map(|&r| name(r)).collect();
        assert_eq!(roots, ["app", "util"]);
        let serde = tree
            .packages
            .iter()
            .position(|p| p.name == "serde")
            .unwrap();
        assert_eq!(
            tree.features[serde].len(),
            2,
            "two feature sets: {:?}",
            tree.features[serde]
        );
        let derive = tree
            .packages
            .iter()
            .position(|p| p.name == "serde_derive")
            .unwrap();
        assert!(tree.proc_macros.contains(&derive));
        let bs = tree.packages.iter().find(|p| p.name == "bs").unwrap();
        assert_eq!(bs.source, "https://example.com/bs?branch=main#0123abcd");
        assert!(
            tree.packages
                .iter()
                .any(|p| p.name == "util" && p.source == "/work/a|b/util")
        );
        assert_eq!(tree.packages[0].source, "/work/app");
    }
}
