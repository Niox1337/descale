//! Reading and rewriting dependency declarations in `Cargo.toml` files.
//!
//! Edits go through `toml_edit`, which keeps comments, whitespace and the order of keys.

use std::path::{Path, PathBuf};

use toml_edit::{Array, DocumentMut, InlineTable, Item, TableLike, Value};

use super::features::Request;
use super::metadata::Kind;

/// One dependency declaration in a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub manifest: PathBuf,
    /// Keys leading to the dependency table, such as `["target", "cfg(unix)", "dependencies"]`.
    pub table: Vec<String>,
    pub key: String,
    pub package: String,
    pub kind: Kind,
    /// The entry lives in `[workspace.dependencies]`.
    pub workspace_entry: bool,
    /// The entry says `workspace = true`.
    pub inherits: bool,
    pub features: Vec<String>,
    pub default_features: Option<bool>,
    pub optional: bool,
    /// A `path` or `git` dependency.
    pub local: bool,
    /// One based line of the key.
    pub line: usize,
}

impl Site {
    /// The table header as written in the manifest, such as `[target.'cfg(unix)'.dependencies]`.
    pub fn table_label(&self) -> String {
        let parts: Vec<String> = self
            .table
            .iter()
            .map(|part| {
                if part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    part.clone()
                } else {
                    format!("'{part}'")
                }
            })
            .collect();
        format!("[{}]", parts.join("."))
    }

    pub fn request(&self) -> Request {
        Request {
            features: self.features.clone(),
            default_features: self.default_features.unwrap_or(true),
        }
    }
}

const TABLES: [(&str, Kind); 5] = [
    ("dependencies", Kind::Normal),
    ("dev-dependencies", Kind::Dev),
    ("dev_dependencies", Kind::Dev),
    ("build-dependencies", Kind::Build),
    ("build_dependencies", Kind::Build),
];

/// Lists every dependency declaration of the manifest at `path` with contents `text`.
pub fn sites(path: &Path, text: &str) -> Result<Vec<Site>, String> {
    let document =
        toml_edit::Document::parse(text).map_err(|err| format!("{}: {err}", path.display()))?;
    let root = document.as_table();
    let mut sites = Vec::new();
    let line_of = |offset: usize| text[..offset.min(text.len())].matches('\n').count() + 1;
    let mut collect =
        |table: &dyn TableLike, keys: Vec<String>, kind: Kind, workspace_entry: bool| {
            for (key, item) in table.iter() {
                let line = table
                    .key(key)
                    .and_then(|k| k.span())
                    .or_else(|| item.span())
                    .map_or(0, |span| line_of(span.start));
                let mut site = Site {
                    manifest: path.to_path_buf(),
                    table: keys.clone(),
                    key: key.to_owned(),
                    package: key.to_owned(),
                    kind,
                    workspace_entry,
                    inherits: false,
                    features: Vec::new(),
                    default_features: None,
                    optional: false,
                    local: false,
                    line,
                };
                if let Some(entry) = item.as_table_like() {
                    if let Some(package) = entry.get("package").and_then(Item::as_str) {
                        site.package = package.to_owned();
                    }
                    site.inherits = entry
                        .get("workspace")
                        .and_then(Item::as_bool)
                        .unwrap_or(false);
                    site.features = entry
                        .get("features")
                        .and_then(Item::as_array)
                        .map(|array| {
                            array
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    site.default_features = entry
                        .get("default-features")
                        .or_else(|| entry.get("default_features"))
                        .and_then(Item::as_bool);
                    site.optional = entry
                        .get("optional")
                        .and_then(Item::as_bool)
                        .unwrap_or(false);
                    site.local = entry.contains_key("path") || entry.contains_key("git");
                }
                sites.push(site);
            }
        };
    for (name, kind) in TABLES {
        if let Some(table) = root.get(name).and_then(Item::as_table_like) {
            collect(table, vec![name.to_owned()], kind, false);
        }
    }
    if let Some(targets) = root.get("target").and_then(Item::as_table_like) {
        for (platform, item) in targets.iter() {
            let Some(platform_table) = item.as_table_like() else {
                continue;
            };
            for (name, kind) in TABLES {
                if let Some(table) = platform_table.get(name).and_then(Item::as_table_like) {
                    collect(
                        table,
                        vec!["target".to_owned(), platform.to_owned(), name.to_owned()],
                        kind,
                        false,
                    );
                }
            }
        }
    }
    if let Some(table) = root
        .get("workspace")
        .and_then(Item::as_table_like)
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(Item::as_table_like)
    {
        collect(
            table,
            vec!["workspace".to_owned(), "dependencies".to_owned()],
            Kind::Normal,
            true,
        );
    }
    Ok(sites)
}

/// Rewrites the declaration `site` in `text` so it requests `request`.
pub fn edit(text: &str, site: &Site, request: &Request) -> Result<String, String> {
    let mut document: DocumentMut = text
        .parse()
        .map_err(|err| format!("{}: {err}", site.manifest.display()))?;
    let mut table: &mut dyn TableLike = document.as_table_mut();
    for key in &site.table {
        table = table
            .get_mut(key)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| {
                format!(
                    "{} has no table {}",
                    site.manifest.display(),
                    site.table_label()
                )
            })?;
    }
    let item = table
        .get_mut(&site.key)
        .ok_or_else(|| format!("{} has no dependency {}", site.manifest.display(), site.key))?;
    let original_default = site.default_features.unwrap_or(true);
    let turn_off_default = original_default && !request.default_features && !site.inherits;
    // The space before the closing brace of an inline table belongs to its last value.
    let closing = item.as_inline_table().and_then(|table| {
        let (key, value) = table.iter().last()?;
        Some((
            key.to_owned(),
            value
                .decor()
                .suffix()
                .and_then(|raw| raw.as_str())
                .unwrap_or("")
                .to_owned(),
        ))
    });

    if item.as_table_like().is_none() {
        // A plain version string becomes an inline table.
        let Some(value) = item.as_value().cloned() else {
            return Err(format!(
                "unsupported declaration of {} in {}",
                site.key,
                site.manifest.display()
            ));
        };
        let prefix = value
            .decor()
            .prefix()
            .and_then(|raw| raw.as_str())
            .unwrap_or(" ")
            .to_owned();
        let suffix = value
            .decor()
            .suffix()
            .and_then(|raw| raw.as_str())
            .unwrap_or("")
            .to_owned();
        let mut version = value;
        version.decor_mut().clear();
        let mut inline = InlineTable::new();
        inline.insert("version", version);
        let mut replacement = Value::InlineTable(inline);
        replacement.decor_mut().set_prefix(prefix);
        replacement.decor_mut().set_suffix(suffix);
        *item = Item::Value(replacement);
    }
    let inline = item.is_inline_table();
    let entry = item.as_table_like_mut().ok_or_else(|| {
        format!(
            "unsupported declaration of {} in {}",
            site.key,
            site.manifest.display()
        )
    })?;

    if request.features.is_empty() {
        entry.remove("features");
    } else if let Some(array) = entry.get_mut("features").and_then(Item::as_array_mut) {
        rewrite_array(array, &request.features);
    } else {
        let array: Array = request.features.iter().map(String::as_str).collect();
        entry.insert("features", Item::Value(Value::Array(array)));
    }

    if turn_off_default {
        let existing = ["default-features", "default_features"]
            .into_iter()
            .find(|key| entry.contains_key(key));
        match existing {
            Some(key) => {
                if let Some(Item::Value(value)) = entry.get_mut(key) {
                    let decor = value.decor().clone();
                    *value = Value::from(false);
                    *value.decor_mut() = decor;
                }
            }
            None => {
                entry.insert("default-features", Item::Value(Value::from(false)));
                if inline {
                    if let Some(table) = item.as_inline_table_mut() {
                        place_after_version(table);
                    }
                }
            }
        }
    }
    if let (Some((key, suffix)), Some(table)) = (closing, item.as_inline_table_mut()) {
        let last = table.iter().last().map(|(last, _)| last.to_owned());
        if last.as_deref() != Some(key.as_str()) {
            if let Some(value) = table.get_mut(&key) {
                value.decor_mut().set_suffix("");
            }
            if let Some(value) = last.and_then(|last| table.get_mut(&last)) {
                value.decor_mut().set_suffix(suffix);
            }
        }
    }
    Ok(document.to_string())
}

/// Moves `default-features` right after `version`, or after the first key, keeping all other keys in order.
fn place_after_version(table: &mut InlineTable) {
    let keys: Vec<String> = table.iter().map(|(key, _)| key.to_owned()).collect();
    let anchor = keys.iter().position(|key| key == "version").unwrap_or(0);
    let rank = |key: &str| -> usize {
        match keys.iter().position(|k| k == key) {
            _ if key == "default-features" => 1,
            Some(index) if index <= anchor => 0,
            _ => 2,
        }
    };
    table.sort_values_by(|a, _, b, _| rank(a.get()).cmp(&rank(b.get())));
}

/// Replaces the strings in `array` by `wanted`, keeping the position and formatting of the
/// entries that stay. New entries take the place and layout of the first removed entry. In an
/// array over several lines, a comment after an entry belongs to that entry and leaves with it.
fn rewrite_array(array: &mut Array, wanted: &[String]) {
    let prefix_of = |array: &Array, index: usize| -> String {
        array
            .get(index)
            .and_then(|value| value.decor().prefix())
            .and_then(|raw| raw.as_str())
            .unwrap_or("")
            .to_owned()
    };
    let old: Vec<Option<String>> = array
        .iter()
        .map(|value| value.as_str().map(str::to_owned))
        .collect();
    let first_prefix = prefix_of(array, 0);
    let multiline = (0..old.len()).any(|index| prefix_of(array, index).contains('\n'));
    let removed: Vec<usize> = old
        .iter()
        .enumerate()
        .filter(|(_, value)| value.as_ref().is_some_and(|value| !wanted.contains(value)))
        .map(|(index, _)| index)
        .collect();
    // The layout of an entry is its prefix from the last line break on, without comments.
    let layout = |prefix: &str| prefix.rfind('\n').map(|at| prefix[at..].to_owned());
    let template = removed
        .first()
        .copied()
        .or_else(|| old.len().checked_sub(1))
        .and_then(|index| layout(&prefix_of(array, index)))
        .unwrap_or_else(|| "\n    ".to_owned());
    let insert_at = removed
        .first()
        .copied()
        .unwrap_or(old.len() - removed.len());
    for &index in removed.iter().rev() {
        if multiline {
            // Text before the first line break of a prefix is the comment of the entry before it.
            let own = prefix_of(array, index);
            let previous_comment = own.split('\n').next().unwrap_or("").to_owned();
            let rest = |text: &str| {
                text.find('\n')
                    .map_or_else(String::new, |at| text[at..].to_owned())
            };
            if index + 1 < array.len() {
                let next = prefix_of(array, index + 1);
                if let Some(value) = array.get_mut(index + 1) {
                    value
                        .decor_mut()
                        .set_prefix(format!("{previous_comment}{}", rest(&next)));
                }
            } else {
                let trailing = array.trailing().as_str().unwrap_or("").to_owned();
                array.set_trailing(format!("{previous_comment}{}", rest(&trailing)));
            }
        }
        array.remove(index);
    }
    let added: Vec<&String> = wanted
        .iter()
        .filter(|feature| !old.iter().any(|value| value.as_ref() == Some(*feature)))
        .collect();
    for (offset, feature) in added.iter().enumerate() {
        let mut value = Value::from(feature.as_str());
        let prefix = if multiline {
            // The comment of the entry before the insertion point stays right after that entry.
            let at = insert_at + offset;
            let carrier = if at < array.len() {
                prefix_of(array, at)
            } else {
                array.trailing().as_str().unwrap_or("").to_owned()
            };
            let comment = carrier.split('\n').next().unwrap_or("").to_owned();
            if !comment.is_empty() && carrier.contains('\n') {
                let rest = carrier[comment.len()..].to_owned();
                match array.get_mut(at) {
                    Some(next) => {
                        next.decor_mut().set_prefix(rest);
                    }
                    None => array.set_trailing(rest),
                }
            }
            format!(
                "{}{template}",
                if carrier.contains('\n') {
                    comment
                } else {
                    String::new()
                }
            )
        } else if array.is_empty() && offset == 0 {
            String::new()
        } else {
            " ".to_owned()
        };
        value.decor_mut().set_prefix(prefix);
        value.decor_mut().set_suffix("");
        let at = insert_at + offset;
        if !multiline && at > 0 && at == array.len() {
            // The space before the closing bracket belongs to the last entry, so it moves to the
            // appended one, otherwise the new entry would follow a space and a comma.
            if let Some(last) = array.get_mut(at - 1) {
                let suffix = last
                    .decor()
                    .suffix()
                    .and_then(|raw| raw.as_str())
                    .unwrap_or("")
                    .to_owned();
                last.decor_mut().set_suffix("");
                value.decor_mut().set_suffix(suffix);
            }
        }
        array.insert_formatted(at, value);
    }
    if !multiline {
        if let Some(first) = array.get_mut(0) {
            first.decor_mut().set_prefix(first_prefix);
        }
    }
    if array.is_empty() {
        array.set_trailing_comma(false);
        array.set_trailing("");
    }
}

/// The lines that differ between `before` and `after`, as `(first line, old lines, new lines)`.
pub fn changed_lines(before: &str, after: &str) -> (usize, Vec<String>, Vec<String>) {
    let old: Vec<&str> = before.lines().collect();
    let new: Vec<&str> = after.lines().collect();
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    // A pure insertion or deletion shows the line before it, so both sides have context.
    let prefix = if prefix > 0 && (old.len() - suffix == prefix || new.len() - suffix == prefix) {
        prefix - 1
    } else {
        prefix
    };
    let take = |lines: &[&str]| lines.iter().map(|line| (*line).to_owned()).collect();
    (
        prefix + 1,
        take(&old[prefix..old.len() - suffix]),
        take(&new[prefix..new.len() - suffix]),
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{changed_lines, edit, sites};
    use crate::trim::features::Request;
    use crate::trim::metadata::Kind;

    const MANIFEST: &str = r#"[package]
name = "app" # the app
version = "0.1.0"

[dependencies]
# async runtime
tokio = { version = "1", features = ["full"] } # keep in sync
serde = "1"
http-client = { package = "reqwest", version = "0.12", features = ["json", "blocking"] }
shared = { workspace = true, features = ["full"] }
local = { path = "../local" }

[dependencies.regex]
version = "1"
features = [
    "std",  # always
    "unicode",
    "perf",
]

[target.'cfg(unix)'.dependencies]
nix = { version = "0.29", default-features = true, features = ["fs"] }

[workspace.dependencies]
shared = { version = "2", features = ["all"] }
"#;

    fn request(features: &[&str], default_features: bool) -> Request {
        Request {
            features: features.iter().map(|f| (*f).to_owned()).collect(),
            default_features,
        }
    }

    fn site(key: &str) -> super::Site {
        sites(Path::new("Cargo.toml"), MANIFEST)
            .unwrap()
            .into_iter()
            .find(|site| site.key == key && !(key == "shared" && site.workspace_entry))
            .unwrap()
    }

    #[test]
    fn lists_declarations_with_renames_targets_and_inheritance() {
        let all = sites(Path::new("Cargo.toml"), MANIFEST).unwrap();
        let keys: Vec<(&str, usize)> = all
            .iter()
            .map(|site| (site.key.as_str(), site.line))
            .collect();
        assert_eq!(
            keys,
            [
                ("tokio", 7),
                ("serde", 8),
                ("http-client", 9),
                ("shared", 10),
                ("local", 11),
                ("regex", 13),
                ("nix", 22),
                ("shared", 25)
            ]
        );
        let renamed = &all[2];
        assert_eq!(renamed.package, "reqwest");
        assert_eq!(renamed.features, ["json", "blocking"]);
        assert!(all[3].inherits && all[4].local);
        assert_eq!(all[6].table_label(), "[target.'cfg(unix)'.dependencies]");
        assert_eq!(all[6].default_features, Some(true));
        assert!(all[7].workspace_entry && all[7].kind == Kind::Normal);
    }

    #[test]
    fn replaces_a_preset_and_keeps_comments() {
        let text = edit(MANIFEST, &site("tokio"), &request(&["macros", "rt"], true)).unwrap();
        let (line, before, after) = changed_lines(MANIFEST, &text);
        assert_eq!(line, 7);
        assert_eq!(
            before,
            [r#"tokio = { version = "1", features = ["full"] } # keep in sync"#]
        );
        assert_eq!(
            after,
            [r#"tokio = { version = "1", features = ["macros", "rt"] } # keep in sync"#]
        );
    }

    #[test]
    fn turns_off_default_features_after_the_version() {
        let text = edit(MANIFEST, &site("http-client"), &request(&["json"], false)).unwrap();
        let (_, _, after) = changed_lines(MANIFEST, &text);
        assert_eq!(
            after,
            [
                r#"http-client = { package = "reqwest", version = "0.12", default-features = false, features = ["json"] }"#
            ]
        );

        let text = edit(MANIFEST, &site("serde"), &request(&["std"], false)).unwrap();
        let (_, _, after) = changed_lines(MANIFEST, &text);
        assert_eq!(
            after,
            [r#"serde = { version = "1", default-features = false, features = ["std"] }"#]
        );

        let text = edit(MANIFEST, &site("nix"), &request(&["fs"], false)).unwrap();
        let (_, _, after) = changed_lines(MANIFEST, &text);
        assert_eq!(
            after,
            [r#"nix = { version = "0.29", default-features = false, features = ["fs"] }"#]
        );
    }

    #[test]
    fn edits_multiline_arrays_in_table_form() {
        let text = edit(
            MANIFEST,
            &site("regex"),
            &request(&["std", "unicode-perl"], false),
        )
        .unwrap();
        let (line, before, after) = changed_lines(MANIFEST, &text);
        assert_eq!(line, 17);
        assert_eq!(before, ["    \"unicode\",", "    \"perf\",", "]"]);
        assert_eq!(
            after,
            ["    \"unicode-perl\",", "]", "default-features = false"]
        );
        assert!(text.contains("\"std\",  # always"));
    }

    #[test]
    fn keeps_the_closing_space_and_comments_with_their_entries() {
        let manifest = r#"[dependencies]
console = { version = "0.16" }
tokio = { version = "1", features = [
    "full", # everything
] } # trailing comment
mixed = { version = "1", features = [
    "a", # keep me
    "full", # everything
    "b",
] }

[dependencies.futures]
version = "0.3"
"#;
        let find = |key: &str| {
            sites(Path::new("Cargo.toml"), manifest)
                .unwrap()
                .into_iter()
                .find(|site| site.key == key)
                .unwrap()
        };

        let text = edit(manifest, &find("console"), &request(&[], false)).unwrap();
        assert_eq!(
            changed_lines(manifest, &text).2,
            [r#"console = { version = "0.16", default-features = false }"#]
        );

        let text = edit(manifest, &find("tokio"), &request(&["sync"], true)).unwrap();
        assert!(
            text.contains("features = [\n    \"sync\",\n] } # trailing comment\n"),
            "{text}"
        );
        assert!(
            text.contains("tokio = { version = \"1\", features = [\n    \"sync\",\n] }"),
            "{text}"
        );

        let text = edit(manifest, &find("mixed"), &request(&["a", "c", "b"], true)).unwrap();
        assert!(
            text.contains("    \"a\", # keep me\n    \"c\",\n    \"b\",\n] }"),
            "{text}"
        );

        let text = edit(manifest, &find("futures"), &request(&["std"], false)).unwrap();
        let (line, before, after) = changed_lines(manifest, &text);
        assert_eq!(line, 13);
        assert_eq!(before, [r#"version = "0.3""#]);
        assert_eq!(
            after,
            [
                r#"version = "0.3""#,
                r#"features = ["std"]"#,
                "default-features = false"
            ]
        );
    }

    #[test]
    fn inherited_entries_only_change_their_own_features() {
        let text = edit(MANIFEST, &site("shared"), &request(&["one"], false)).unwrap();
        let (_, _, after) = changed_lines(MANIFEST, &text);
        assert_eq!(
            after,
            [r#"shared = { workspace = true, features = ["one"] }"#]
        );

        let workspace_entry = sites(Path::new("Cargo.toml"), MANIFEST)
            .unwrap()
            .pop()
            .unwrap();
        let text = edit(MANIFEST, &workspace_entry, &request(&[], true)).unwrap();
        let (line, _, after) = changed_lines(MANIFEST, &text);
        assert_eq!(
            (line, after),
            (25, vec![r#"shared = { version = "2" }"#.to_owned()])
        );
    }

    #[test]
    fn appended_features_take_the_space_before_the_closing_bracket() {
        let manifest =
            "[dependencies]\ntracing = { version = \"0.1\", features = [ \"a\", \"b\" ] }\n";
        let site = sites(Path::new("Cargo.toml"), manifest)
            .unwrap()
            .pop()
            .unwrap();
        let text = edit(manifest, &site, &request(&["a", "b", "std"], false)).unwrap();
        let (_, _, after) = changed_lines(manifest, &text);
        assert_eq!(
            after,
            [
                r#"tracing = { version = "0.1", default-features = false, features = [ "a", "b", "std" ] }"#
            ]
        );
    }
}
