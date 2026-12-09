//! Feature expansion, classification and the computation of a smaller feature set.

use std::collections::{BTreeMap, BTreeSet};

use super::source::{Evidence, ItemKind};
use super::usage::Usage;

/// The `[features]` table of a package as `cargo metadata` reports it, implicit features included.
pub type FeatureTable = BTreeMap<String, Vec<String>>;

/// Everything a set of features turns on.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Expansion {
    pub features: BTreeSet<String>,
    /// Optional dependencies that become active, by the name the package uses for them.
    pub deps: BTreeSet<String>,
    /// Features requested on dependencies as `(dependency, feature, weak)`.
    pub dep_features: BTreeSet<(String, String, bool)>,
}

/// Expands `start` transitively inside `table`. Unknown names are ignored.
pub fn expand<'a>(table: &FeatureTable, start: impl IntoIterator<Item = &'a str>) -> Expansion {
    let mut expansion = Expansion::default();
    let mut pending: Vec<String> = start.into_iter().map(str::to_owned).collect();
    while let Some(feature) = pending.pop() {
        let Some(entries) = table.get(&feature) else { continue };
        if !expansion.features.insert(feature) {
            continue;
        }
        for entry in entries {
            if let Some(dep) = entry.strip_prefix("dep:") {
                expansion.deps.insert(dep.to_owned());
            } else if let Some((dep, dep_feature)) = entry.split_once('/') {
                if let Some(dep) = dep.strip_suffix('?') {
                    expansion.dep_features.insert((dep.to_owned(), dep_feature.to_owned(), true));
                } else {
                    expansion.deps.insert(dep.to_owned());
                    expansion.dep_features.insert((dep.to_owned(), dep_feature.to_owned(), false));
                    if table.contains_key(dep) {
                        pending.push(dep.to_owned());
                    }
                }
            } else {
                pending.push(entry.clone());
            }
        }
    }
    expansion
}

fn is_implicit_only(table: &FeatureTable, name: &str) -> bool {
    table.get(name).is_some_and(|entries| entries.len() == 1 && entries[0] == format!("dep:{name}"))
}

/// A feature whose value is a list of other features of the same package and nothing else.
pub fn is_preset(table: &FeatureTable, name: &str) -> bool {
    table.get(name).is_some_and(|entries| {
        !entries.is_empty()
            && entries.iter().all(|entry| !entry.contains('/') && !entry.starts_with("dep:"))
            && entries.iter().any(|entry| table.contains_key(entry) && !is_implicit_only(table, entry))
    })
}

/// A preset, or the `default` feature, whose source has no conditional code of its own, so
/// removing it only removes what it turns on.
pub fn is_pure_preset(table: &FeatureTable, statuses: &BTreeMap<String, Status>, name: &str) -> bool {
    (is_preset(table, name) || name == "default") && matches!(statuses.get(name), Some(Status::Structural) | None)
}

/// A feature that turns on at least one other real feature of the same package, such as `full`.
pub fn is_umbrella(table: &FeatureTable, name: &str) -> bool {
    table.get(name).is_some_and(|entries| {
        entries.iter().any(|entry| {
            !entry.contains('/') && !entry.starts_with("dep:") && table.contains_key(entry) && !is_implicit_only(table, entry)
        })
    })
}

/// A feature that only exists to activate an optional dependency of the same name.
pub fn is_implicit(table: &FeatureTable, name: &str) -> bool {
    is_implicit_only(table, name)
}

/// What the analysis concluded about one enabled feature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Items gated by the feature appear in the workspace code.
    Used(Vec<String>),
    /// The feature gates public items and none of them appears in the workspace code.
    /// `clean` is false when it also changes code without a public name.
    Unused { clean: bool },
    /// The feature does something the scan cannot attribute to a name.
    Unknown(&'static str),
    /// The feature only turns on other features or optional dependencies.
    Structural,
}

impl Status {
    pub fn keeps(&self) -> bool {
        matches!(self, Status::Used(_) | Status::Unknown(_))
    }
}

/// How code refers to the dependency.
pub struct Reference<'a> {
    /// The name the code uses for the crate.
    pub crate_name: &'a str,
    pub usage: &'a Usage,
    /// Match item names anywhere, used when the crate is re-exported to other packages.
    pub anywhere: bool,
}

/// Classifies `feature` from what the source and the workspace code show.
pub fn classify(table: &FeatureTable, feature: &str, evidence: Option<&Evidence>, reference: &Reference<'_>) -> Status {
    let entries = table.get(feature).map(Vec::as_slice).unwrap_or(&[]);
    let changes_dependencies = entries.iter().any(|entry| entry.contains('/'));
    let empty = Evidence::default();
    let evidence = evidence.unwrap_or(&empty);
    if !evidence.items.is_empty() {
        let inside = reference.usage.inside(reference.crate_name);
        let used: Vec<String> = evidence
            .items
            .iter()
            .filter(|(name, kind)| {
                reference.anywhere && reference.usage.idents.contains(name)
                    || inside.contains(name.as_str())
                    || match kind {
                        ItemKind::Path => false,
                        ItemKind::Assoc => reference.usage.members.contains(name),
                        ItemKind::Macro => reference.usage.macros.contains(name),
                    }
            })
            .map(|(name, _)| name.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if !used.is_empty() {
            return Status::Used(used);
        }
    }
    if evidence.opaque_impls > 0 {
        return Status::Unknown("it gates trait implementations");
    }
    if !evidence.items.is_empty() {
        return Status::Unused { clean: evidence.private_code == 0 && !changes_dependencies };
    }
    if evidence.private_code > 0 {
        return Status::Unknown("it only changes internal code");
    }
    if changes_dependencies {
        return Status::Unknown("it changes features of other crates");
    }
    if entries.is_empty() {
        return Status::Unknown("no code in the crate refers to it");
    }
    Status::Structural
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Confidence {
    Medium,
    High,
}

impl Confidence {
    pub fn label(self) -> &'static str {
        match self {
            Confidence::High => "high",
            Confidence::Medium => "medium",
        }
    }
}

/// A declaration as written: its feature list and whether it keeps default features.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub features: Vec<String>,
    pub default_features: bool,
}

/// A smaller request and what it leaves out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub request: Request,
    /// Every feature that stays enabled through this declaration.
    pub kept: BTreeSet<String>,
    /// Features the declaration no longer enables, presets included.
    pub removed: BTreeSet<String>,
}

/// Computes the smallest request that keeps every feature `statuses` marks as needed.
///
/// `base` holds features another declaration already provides, such as the shared entry of an
/// inherited workspace dependency. `force` holds features to keep regardless of their status.
/// Explicitly listed features that are not presets always stay.
pub fn plan(
    table: &FeatureTable,
    request: &Request,
    base: &BTreeSet<String>,
    statuses: &BTreeMap<String, Status>,
    force: &BTreeSet<String>,
) -> Option<Plan> {
    let base_expansion = expand(table, base.iter().map(String::as_str)).features;
    let mut requested: Vec<&str> = request.features.iter().map(String::as_str).collect();
    if request.default_features {
        requested.push("default");
    }
    let enabled: BTreeSet<String> = expand(table, requested.iter().copied())
        .features
        .difference(&base_expansion)
        .cloned()
        .collect();

    let mut seeds: BTreeSet<&str> = enabled
        .iter()
        .filter(|feature| statuses.get(*feature).is_none_or(Status::keeps) || force.contains(*feature))
        .map(String::as_str)
        .collect();
    for feature in &request.features {
        if !is_pure_preset(table, statuses, feature) && table.contains_key(feature) {
            seeds.insert(feature);
        }
    }
    let mut kept = expand(table, seeds.iter().copied()).features;
    kept.extend(base_expansion.iter().cloned());
    // A feature whose whole expansion stays enabled anyway costs nothing and keeps the request short.
    loop {
        let kept_expansion = expand(table, kept.iter().map(String::as_str));
        let covered: Vec<String> = enabled
            .iter()
            .filter(|feature| !kept.contains(*feature))
            .filter(|feature| statuses.get(*feature) == Some(&Status::Structural))
            .filter(|feature| {
                let own = expand(table, [feature.as_str()]);
                own.features.iter().all(|f| f == *feature || kept.contains(f))
                    && own.deps.is_subset(&kept_expansion.deps)
                    && own.dep_features.is_subset(&kept_expansion.dep_features)
            })
            .cloned()
            .collect();
        if covered.is_empty() {
            break;
        }
        kept.extend(covered);
    }
    let removed: BTreeSet<String> = enabled.difference(&kept).cloned().collect();
    if removed.is_empty() {
        return None;
    }

    let has_default = table.contains_key("default");
    let default_features = request.default_features && (!has_default || kept.contains("default"));
    let mut provided: BTreeSet<String> = base_expansion.clone();
    if default_features {
        provided.extend(expand(table, ["default"]).features);
    }
    let mut features: Vec<String> = request
        .features
        .iter()
        .filter(|feature| kept.contains(*feature) || !table.contains_key(*feature))
        .cloned()
        .collect();
    let mut covered = cover(table, &provided, &features);
    let mut candidates: Vec<&String> = kept.iter().filter(|feature| !base_expansion.contains(*feature)).collect();
    candidates.sort_by_key(|feature| {
        (
            feature.starts_with('_'),
            is_implicit(table, feature),
            std::cmp::Reverse(expand(table, [feature.as_str()]).features.len()),
            (*feature).clone(),
        )
    });
    let mut added = Vec::new();
    for candidate in candidates {
        if candidate == "default" || covered.contains(candidate) {
            continue;
        }
        if statuses.get(candidate) == Some(&Status::Structural) {
            // A preset or switch whose whole effect is already requested adds nothing.
            let own = expand(table, [candidate.as_str()]);
            let current = expand(table, covered.iter().map(String::as_str));
            if own.features.iter().all(|f| f == candidate || covered.contains(f))
                && own.deps.is_subset(&current.deps)
                && own.dep_features.is_subset(&current.dep_features)
            {
                continue;
            }
        }
        features.push(candidate.clone());
        added.push(candidate.clone());
        covered = cover(table, &provided, &features);
    }
    features.truncate(features.len() - added.len());
    added.sort();
    features.extend(added);
    let kept_by_request: BTreeSet<String> = covered.difference(&base_expansion).cloned().collect();
    let removed: BTreeSet<String> = enabled.difference(&covered).cloned().collect();
    debug_assert!(!removed.is_empty());
    Some(Plan {
        request: Request { features, default_features },
        kept: kept_by_request,
        removed,
    })
}

fn cover(table: &FeatureTable, provided: &BTreeSet<String>, features: &[String]) -> BTreeSet<String> {
    let mut covered = expand(table, features.iter().map(String::as_str)).features;
    covered.extend(provided.iter().cloned());
    covered
}

/// Confidence of a plan: high when every removed feature gates public items nothing uses and
/// changes nothing else.
pub fn confidence(table: &FeatureTable, removed: &BTreeSet<String>, statuses: &BTreeMap<String, Status>) -> Confidence {
    let clean = removed.iter().all(|feature| match statuses.get(feature) {
        Some(Status::Unused { clean }) => *clean,
        Some(Status::Structural) => is_preset(table, feature),
        _ => false,
    });
    if clean { Confidence::High } else { Confidence::Medium }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::{Confidence, FeatureTable, Request, Status, classify, confidence, expand, is_preset, plan, Reference};
    use crate::trim::source::{Evidence, ItemKind};
    use crate::trim::usage::Usage;

    fn table(entries: &[(&str, &[&str])]) -> FeatureTable {
        entries
            .iter()
            .map(|(name, values)| ((*name).to_owned(), values.iter().map(|v| (*v).to_owned()).collect()))
            .collect()
    }

    fn tokio_like() -> FeatureTable {
        table(&[
            ("default", &[]),
            ("full", &["fs", "io-util", "macros", "net", "rt", "rt-multi-thread", "parking_lot", "sync"]),
            ("fs", &[]),
            ("io-util", &["bytes"]),
            ("bytes", &["dep:bytes"]),
            ("macros", &["tokio-macros"]),
            ("tokio-macros", &["dep:tokio-macros"]),
            ("net", &["libc", "mio/net"]),
            ("libc", &["dep:libc"]),
            ("mio", &["dep:mio"]),
            ("parking_lot", &["dep:parking_lot"]),
            ("rt", &[]),
            ("rt-multi-thread", &["rt"]),
            ("sync", &[]),
        ])
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn expands_dep_syntax_weak_and_strong_dependency_features() {
        let table = table(&[
            ("default", &["std"]),
            ("std", &["serde?/std", "dep:memchr"]),
            ("json", &["serde_json/std", "serde"]),
            ("serde", &["dep:serde"]),
            ("serde_json", &["dep:serde_json"]),
        ]);
        let all = expand(&table, ["default", "json"]);
        assert_eq!(all.features, set(&["default", "json", "serde", "serde_json", "std"]));
        assert_eq!(all.deps, set(&["memchr", "serde", "serde_json"]));
        assert!(all.dep_features.contains(&("serde".into(), "std".into(), true)));
        assert!(all.dep_features.contains(&("serde_json".into(), "std".into(), false)));
        assert!(is_preset(&table, "default"));
        assert!(!is_preset(&table, "json"));
        assert!(!is_preset(&table, "serde"));
    }

    /// Presets and dependency switches are structural, every other feature is unused unless overridden.
    fn statuses(table: &FeatureTable, overrides: &[(&str, Status)]) -> BTreeMap<String, Status> {
        let mut statuses: BTreeMap<String, Status> = table
            .iter()
            .map(|(name, entries)| {
                let structural = is_preset(table, name) || entries.iter().all(|e| e.starts_with("dep:")) && !entries.is_empty();
                (name.clone(), if structural { Status::Structural } else { Status::Unused { clean: true } })
            })
            .collect();
        for (name, status) in overrides {
            statuses.insert((*name).to_owned(), status.clone());
        }
        statuses
    }

    #[test]
    fn replaces_a_preset_by_the_features_in_use() {
        let table = tokio_like();
        let statuses = statuses(
            &table,
            &[
                ("default", Status::Unknown("no code in the crate refers to it")),
                ("macros", Status::Used(vec!["main".into()])),
                ("net", Status::Used(vec!["TcpListener".into()])),
                ("parking_lot", Status::Unknown("it only changes internal code")),
                ("rt", Status::Used(vec!["spawn".into()])),
                ("rt-multi-thread", Status::Used(vec!["main".into()])),
                ("sync", Status::Unused { clean: false }),
            ],
        );
        let request = Request { features: vec!["full".into()], default_features: true };
        let plan = plan(&table, &request, &BTreeSet::new(), &statuses, &BTreeSet::new()).unwrap();
        assert_eq!(plan.request.features, ["macros", "net", "parking_lot", "rt-multi-thread"]);
        assert!(plan.request.default_features, "an empty default needs no change");
        assert_eq!(plan.removed, set(&["bytes", "fs", "full", "io-util", "sync"]));
        assert_eq!(confidence(&table, &plan.removed, &statuses), Confidence::Medium);

        let forced = plan_with(&table, &request, &statuses, &["sync"]);
        assert!(forced.request.features.contains(&"sync".to_owned()));
        assert!(!forced.removed.contains("sync"));
    }

    fn plan_with(table: &FeatureTable, request: &Request, statuses: &BTreeMap<String, Status>, force: &[&str]) -> super::Plan {
        plan(table, request, &BTreeSet::new(), statuses, &set(force)).unwrap()
    }

    #[test]
    fn leaves_out_what_the_workspace_entry_already_provides() {
        let table = tokio_like();
        let statuses = statuses(&table, &[("sync", Status::Used(vec![])), ("rt", Status::Used(vec![]))]);
        let request = Request { features: vec!["full".into()], default_features: false };
        let plan = plan(&table, &request, &set(&["rt"]), &statuses, &BTreeSet::new()).unwrap();
        assert!(!plan.kept.contains("rt"));
        assert_eq!(plan.request.features, ["sync"]);
        assert!(plan.removed.contains("net") && !plan.removed.contains("rt"));
    }

    #[test]
    fn turns_off_default_features_when_a_default_feature_is_unused() {
        let table = table(&[("default", &["json", "tls"]), ("json", &[]), ("tls", &[]), ("cookies", &[])]);
        let statuses: BTreeMap<String, Status> = [
            ("json", Status::Used(vec!["json".into()])),
            ("tls", Status::Unused { clean: true }),
            ("default", Status::Structural),
            ("cookies", Status::Unused { clean: true }),
        ]
        .into_iter()
        .map(|(name, status)| (name.to_owned(), status))
        .collect();
        let request = Request { features: vec!["cookies".into()], default_features: true };
        let plan = plan(&table, &request, &BTreeSet::new(), &statuses, &BTreeSet::new()).unwrap();
        assert!(!plan.request.default_features);
        assert_eq!(plan.request.features, ["cookies", "json"], "explicit features stay");
        assert_eq!(plan.removed, set(&["default", "tls"]));
        assert_eq!(confidence(&table, &plan.removed, &statuses), Confidence::High);
    }

    #[test]
    fn classifies_from_evidence_and_usage() {
        let table = table(&[("net", &["mio/net"]), ("fs", &[]), ("json", &[]), ("tls", &["dep:tls"]), ("serde", &[]), ("std", &[])]);
        let mut usage = Usage::default();
        usage.scan_text("use tokio::net::TcpStream; fn f(r: R) { r.json(); }");
        let reference = Reference { crate_name: "tokio", usage: &usage, anywhere: false };
        let evidence = |items: &[(&str, ItemKind)], private_code, opaque_impls| Evidence {
            items: items.iter().map(|(name, kind)| ((*name).to_owned(), *kind)).collect(),
            private_code,
            opaque_impls,
        };
        let net = evidence(&[("net", ItemKind::Path), ("TcpStream", ItemKind::Path)], 3, 0);
        assert_eq!(classify(&table, "net", Some(&net), &reference), Status::Used(vec!["TcpStream".into(), "net".into()]));
        let fs = evidence(&[("fs", ItemKind::Path), ("read", ItemKind::Assoc)], 0, 0);
        assert_eq!(classify(&table, "fs", Some(&fs), &reference), Status::Unused { clean: true });
        let json = evidence(&[("json", ItemKind::Assoc)], 0, 0);
        assert!(matches!(classify(&table, "json", Some(&json), &reference), Status::Used(_)));
        let serde = evidence(&[("Serializer", ItemKind::Path)], 0, 1);
        assert!(matches!(classify(&table, "serde", Some(&serde), &reference), Status::Unknown(_)));
        assert!(matches!(classify(&table, "std", None, &reference), Status::Unknown(_)));
        assert_eq!(classify(&table, "tls", None, &reference), Status::Structural);
    }
}
