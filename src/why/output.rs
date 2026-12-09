//! Text and JSON output of `descale cache why`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::diff::{BUILD_SCRIPT, Cause, Difference, Field, Findings, PackageFinding, Unit, normalize};
use super::fingerprint::{Kind, parse_feature_list};
use crate::render::Skipped;
use crate::ui::{Styles, display_path, format_bytes, table};
use crate::worktree::Worktree;

/// Packages shown with their own block in each worktree.
const MAX_BLOCKS: usize = 5;
/// Variants listed in one block.
const MAX_VARIANTS: usize = 4;
/// Differences listed in one block.
const MAX_DIFFERENCES: usize = 6;
/// Package names listed in one line.
const MAX_NAMES: usize = 4;
/// Characters shown of a value of an unknown field.
const MAX_VALUE_CHARS: usize = 60;

/// One analyzed worktree.
#[derive(Debug)]
pub struct Entry {
    pub worktree: Worktree,
    pub build_dir: PathBuf,
    /// Index of an earlier entry that uses the same build directory.
    pub shared_with: Option<usize>,
    pub units: Vec<Unit>,
    pub findings: Findings,
}

/// Everything the command prints.
pub struct Why<'a> {
    pub entries: &'a [Entry],
    pub skipped: &'a [Skipped],
    pub package: Option<&'a str>,
    pub home: Option<&'a Path>,
}

impl Why<'_> {
    pub fn wasted(&self) -> u64 {
        self.entries.iter().map(|entry| entry.findings.wasted).sum()
    }

    /// Distinct names of the packages compiled more than once.
    fn package_names(&self) -> BTreeSet<String> {
        self.entries
            .iter()
            .flat_map(|entry| &entry.findings.packages)
            .map(|finding| normalize(&finding.name))
            .collect()
    }

    pub fn has_findings(&self) -> bool {
        self.entries.iter().any(|entry| !entry.findings.packages.is_empty())
    }

    /// Packages per cause over all worktrees, each package once, largest waste first.
    fn advice(&self) -> BTreeMap<Cause, Vec<String>> {
        let mut findings: Vec<&PackageFinding> =
            self.entries.iter().flat_map(|entry| &entry.findings.packages).collect();
        findings.sort_by(|a, b| b.wasted.cmp(&a.wasted).then_with(|| a.name.cmp(&b.name)));
        let mut advice: BTreeMap<Cause, Vec<String>> = BTreeMap::new();
        for finding in findings {
            for cause in finding.causes() {
                let names = advice.entry(cause).or_default();
                if !names.contains(&finding.name) {
                    names.push(finding.name.clone());
                }
            }
        }
        advice
    }

    /// Environment variables named in environment differences.
    fn env_vars(&self) -> BTreeSet<String> {
        self.entries
            .iter()
            .flat_map(|entry| &entry.findings.packages)
            .flat_map(|finding| &finding.differences)
            .filter_map(|difference| match &difference.field {
                Field::Env(name) => Some(name.clone()),
                _ => None,
            })
            .collect()
    }
}

/// Renders the result as text. With `color` the output contains ANSI escape sequences.
pub fn render(why: &Why<'_>, color: bool) -> String {
    let styles = Styles::new(color);
    let mut out = String::new();
    let _ = writeln!(out, "{}", headline(why, &styles));

    for entry in why.entries {
        let path = display_path(&entry.worktree.path, why.home);
        let branch = entry.worktree.branch.as_deref().unwrap_or("(detached)");
        let _ = writeln!(out, "\n{}", styles.paint(styles.section, &format!("{path}  {branch}")));
        if let Some(owner) = entry.shared_with {
            let owner = display_path(&why.entries[owner].worktree.path, why.home);
            let _ = writeln!(out, "  Shares its build directory with {owner}, see there.");
            continue;
        }
        let build_dir = display_path(&entry.build_dir, why.home);
        if entry.units.is_empty() {
            let _ = writeln!(out, "  No compiled units in {build_dir}.");
            continue;
        }
        let findings = &entry.findings;
        if findings.packages.is_empty() {
            let _ = writeln!(out, "  Every package is compiled once per mode in {build_dir}.");
        } else {
            let _ = writeln!(out, "  {} of {build_dir} is not shared", format_bytes(findings.wasted));
        }
        modes_line(&mut out, findings);
        worktree_blocks(&mut out, entry, &styles);
    }

    let advice = why.advice();
    if !advice.is_empty() {
        let _ = writeln!(out, "\n{}", styles.paint(styles.section, "What to do"));
        let vars = why.env_vars();
        for (cause, names) in &advice {
            let (title, suggestion) = cause_text(*cause, &vars);
            let _ = writeln!(out, "  {title} for {}", name_list(names));
            let _ = writeln!(out, "    {suggestion}");
        }
    }
    if !why.skipped.is_empty() {
        let _ = writeln!(out, "\n{}", styles.paint(styles.section, "Skipped"));
        for skipped in why.skipped {
            let _ = writeln!(out, "  {}  {}", display_path(&skipped.path, why.home), skipped.reason);
        }
    }
    out
}

fn headline(why: &Why<'_>, styles: &Styles) -> String {
    let analyzed = why
        .entries
        .iter()
        .filter(|entry| entry.shared_with.is_none())
        .count();
    let names = why.package_names();
    if names.is_empty() {
        let worktrees = plural(analyzed, "worktree", "worktrees");
        let subject = match why.package {
            Some(package) => format!("Package {package} is not"),
            None => "No package is".to_owned(),
        };
        return styles.paint(styles.headline, &format!("{subject} compiled more than once in {worktrees}"));
    }
    let affected = why
        .entries
        .iter()
        .filter(|entry| !entry.findings.packages.is_empty())
        .count();
    let verb = if names.len() == 1 { "is" } else { "are" };
    let lead = format!(
        "{} {verb} compiled more than once in {}, ",
        plural(names.len(), "package", "packages"),
        plural(affected, "worktree", "worktrees"),
    );
    let tail = format!("{} of builds are not shared", format_bytes(why.wasted()));
    format!("{}{}", styles.paint(styles.headline, &lead), styles.paint(styles.warn, &tail))
}

fn modes_line(out: &mut String, findings: &Findings) {
    if findings.modes.len() < 2 {
        return;
    }
    let mut modes: Vec<(&&str, &u64)> = findings.modes.iter().collect();
    modes.sort_by(|a, b| b.1.cmp(a.1));
    let list: Vec<String> = modes
        .iter()
        .map(|(mode, bytes)| format!("{mode} {}", format_bytes(**bytes)))
        .collect();
    let _ = writeln!(out, "  Kept apart by design, each mode has its own builds: {}", list.join(", "));
}

/// Writes one block per package, folding packages with the same causes into an earlier block.
fn worktree_blocks(out: &mut String, entry: &Entry, styles: &Styles) {
    let mut shown: Vec<(&PackageFinding, Vec<&PackageFinding>)> = Vec::new();
    let mut rest: Vec<&PackageFinding> = Vec::new();
    for finding in &entry.findings.packages {
        let causes = finding.causes();
        if let Some((_, followers)) = shown.iter_mut().find(|(lead, _)| lead.causes() == causes) {
            followers.push(finding);
        } else if shown.len() < MAX_BLOCKS {
            shown.push((finding, Vec::new()));
        } else {
            rest.push(finding);
        }
    }
    for (finding, followers) in &shown {
        package_block(out, entry, finding, followers, styles);
    }
    if !rest.is_empty() {
        let bytes: u64 = rest.iter().map(|finding| finding.wasted).sum();
        let _ = writeln!(
            out,
            "\n  {} more, {} not shared, use --package <name> to see one",
            plural(rest.len(), "package", "packages"),
            format_bytes(bytes)
        );
    }
}

fn package_block(
    out: &mut String,
    entry: &Entry,
    finding: &PackageFinding,
    followers: &[&PackageFinding],
    styles: &Styles,
) {
    let units = &entry.units;
    let heading = format!(
        "{}  {}, {} not shared",
        finding.name,
        plural(finding.most, "variant", "variants"),
        format_bytes(finding.wasted)
    );
    let _ = writeln!(out, "\n  {}", styles.paint(styles.headline, &heading));
    let rows: Vec<[String; 4]> = finding
        .variants
        .iter()
        .take(MAX_VARIANTS)
        .map(|&index| {
            let unit = &units[index];
            [
                unit.hash.clone(),
                format_bytes(unit.bytes),
                unit.location.clone(),
                unit.mode(),
            ]
        })
        .collect();
    let mut rendered = String::new();
    table(
        &mut rendered,
        &["BUILD", "SIZE", "WHERE", "MODE"],
        &rows,
        &[false, true, false, false],
        styles,
    );
    for line in rendered.lines() {
        let _ = writeln!(out, "  {line}");
    }
    if finding.variants.len() > MAX_VARIANTS {
        let _ = writeln!(out, "    and {} more", finding.variants.len() - MAX_VARIANTS);
    }
    let _ = writeln!(out, "    Differs in");
    let lines = difference_lines(&finding.differences);
    for line in lines.iter().take(MAX_DIFFERENCES) {
        let _ = writeln!(out, "      {line}");
    }
    if lines.len() > MAX_DIFFERENCES {
        let _ = writeln!(out, "      and {} more", lines.len() - MAX_DIFFERENCES);
    }
    if !finding.tracked_env.is_empty() {
        let _ = writeln!(out, "    Its build script reruns when these change: {}", finding.tracked_env.join(", "));
    }
    if !followers.is_empty() {
        let names: Vec<String> = followers.iter().map(|follower| follower.name.clone()).collect();
        let bytes: u64 = followers.iter().map(|follower| follower.wasted).sum();
        let _ = writeln!(
            out,
            "    Same causes for {}, {} not shared",
            name_list(&names),
            format_bytes(bytes)
        );
    }
}

/// Lines for the differences of one package. Differences that only differ in the dependency
/// they were found in share one line that names every such dependency.
fn difference_lines(differences: &[Difference]) -> Vec<String> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for difference in differences {
        let groupable = !matches!(
            difference.field,
            Field::RebuiltDependency(_) | Field::Dependencies(_)
        );
        let (text, owner) = match owner(&difference.via) {
            Some(owner) if groupable => {
                let direct = Difference {
                    via: Vec::new(),
                    ..difference.clone()
                };
                (describe(&direct), Some(owner))
            }
            _ => (describe(difference), None),
        };
        let key = if owner.is_some() { format!("1{text}") } else { format!("0{text}") };
        match groups.iter_mut().find(|(existing, _)| *existing == key) {
            Some((_, owners)) => owners.extend(owner.filter(|owner| !owners.contains(owner))),
            None => groups.push((key, owner.into_iter().collect())),
        }
    }
    groups
        .into_iter()
        .map(|(key, owners)| {
            let text = &key[1..];
            if owners.is_empty() {
                return text.to_owned();
            }
            let owners = name_list(&owners);
            match text.split_once(": ") {
                Some((name, detail)) => format!("{name} of {owners}: {detail}"),
                None => format!("{owners}: {text}"),
            }
        })
        .collect()
}

/// One line that names a difference and both values.
pub fn describe(difference: &Difference) -> String {
    let owner = owner(&difference.via);
    let subject = |name: &str| match &owner {
        Some(owner) => format!("{name} of {owner}"),
        None => name.to_owned(),
    };
    let (old, new) = (&difference.old, &difference.new);
    match &difference.field {
        Field::Features => format!("{}: {}", subject("features"), feature_change(old, new)),
        Field::DeclaredFeatures => format!("{}: {}", subject("declared features"), feature_change(old, new)),
        Field::Rustflags => {
            let name = if difference.kind == Kind::Doc { "RUSTDOCFLAGS" } else { "RUSTFLAGS" };
            format!("{}: {} vs {}", subject(name), flags(old), flags(new))
        }
        Field::Rustc => format!("{}: built by two different compilers", subject("toolchain")),
        Field::CompileKind => format!(
            "{}: {} vs {}",
            subject("target platform"),
            platform(old),
            platform(new)
        ),
        Field::Profile => format!(
            "{}: opt-level, debug info, panic strategy or cargo rustc arguments differ",
            subject("profile settings")
        ),
        Field::BuildOverride => format!(
            "{}: one copy is compiled for build scripts or proc macros with the build-override profile",
            subject("profile settings")
        ),
        Field::Env(name) => format!(
            "{}: {} vs {}",
            subject(&format!("environment variable {name}")),
            env_value(old),
            env_value(new)
        ),
        Field::Config => format!("{}: differ", subject("linker or -Zallow-features")),
        Field::Target => format!("{}: edition, crate type or source file changed", subject("target definition")),
        Field::Path => format!("{}: another version or location of the package", subject("source")),
        Field::Location => format!(
            "{}: the same build is kept in {} and in {}",
            subject("directory"),
            old.as_str().unwrap_or("?"),
            new.as_str().unwrap_or("?")
        ),
        Field::RebuiltDependency(name) => format!(
            "{} was rebuilt in place after one of these builds",
            dependency_name(name, &difference.via)
        ),
        Field::Dependencies(name) => match (old.as_u64(), new.as_u64()) {
            (Some(0), _) | (_, Some(0)) => format!(
                "{} is a dependency of only one of the builds",
                dependency_name(name, &difference.via)
            ),
            _ => format!(
                "{} is used {} vs {} times",
                dependency_name(name, &difference.via),
                compact(old),
                compact(new)
            ),
        },
        Field::Other(name) => format!("{}: {} vs {}", subject(name), compact(old), compact(new)),
        Field::Unknown => match &owner {
            Some(owner) => format!("{owner}: differs in an unknown way (hash differs)"),
            None => "differs in an unknown way (hash differs)".to_owned(),
        },
    }
}

/// Name of the unit at the end of a dependency path. Cargo names the dependency on a build
/// script `build_script_build`, which is replaced by the package that owns the build script.
fn owner(via: &[String]) -> Option<String> {
    let last = via.last()?;
    if last != BUILD_SCRIPT {
        return Some(last.clone());
    }
    match via.iter().rev().find(|name| *name != BUILD_SCRIPT) {
        Some(package) => Some(format!("the build script of {package}")),
        None => Some("its build script".to_owned()),
    }
}

/// Describes the dependency `name` of the unit at the end of `via`.
fn dependency_name(name: &str, via: &[String]) -> String {
    if name == BUILD_SCRIPT {
        let mut path = via.to_vec();
        path.push(name.to_owned());
        return owner(&path).unwrap_or_default();
    }
    match owner(via) {
        Some(owner) => format!("dependency {name} of {owner}"),
        None => format!("dependency {name}"),
    }
}

fn feature_change(old: &Value, new: &Value) -> String {
    let parse = |value: &Value| value.as_str().and_then(parse_feature_list);
    match (parse(old), parse(new)) {
        (Some(before), Some(after)) => {
            let mut changes: Vec<String> = after
                .iter()
                .filter(|feature| !before.contains(feature))
                .map(|feature| format!("+{feature}"))
                .collect();
            changes.extend(
                before
                    .iter()
                    .filter(|feature| !after.contains(feature))
                    .map(|feature| format!("-{feature}")),
            );
            let list = |features: &[String]| format!("[{}]", features.join(", "));
            let suffix = if changes.is_empty() { String::new() } else { format!(" ({})", changes.join(" ")) };
            format!("{} vs {}{suffix}", list(&before), list(&after))
        }
        _ => format!("{} vs {}", compact(old), compact(new)),
    }
}

fn flags(value: &Value) -> String {
    match value.as_array() {
        Some(items) if items.is_empty() => "(none)".to_owned(),
        Some(items) => {
            let words: Vec<String> = items
                .iter()
                .map(|item| item.as_str().map_or_else(|| item.to_string(), str::to_owned))
                .collect();
            format!("\"{}\"", words.join(" "))
        }
        None if value.is_null() => "(none)".to_owned(),
        None => compact(value),
    }
}

fn platform(value: &Value) -> &'static str {
    match value.as_u64() {
        Some(0) => "host",
        _ => "another --target",
    }
}

fn env_value(value: &Value) -> String {
    match value.as_str() {
        Some(text) => format!("\"{text}\""),
        None => "(unset)".to_owned(),
    }
}

fn compact(value: &Value) -> String {
    let text = match value {
        Value::Null => "(missing)".to_owned(),
        other => other.to_string(),
    };
    if text.chars().count() > MAX_VALUE_CHARS {
        let short: String = text.chars().take(MAX_VALUE_CHARS).collect();
        format!("{short}...")
    } else {
        text
    }
}

/// Short title and suggestion for a cause.
fn cause_text(cause: Cause, vars: &BTreeSet<String>) -> (String, &'static str) {
    match cause {
        Cause::Features => (
            "Feature sets differ".to_owned(),
            "Cargo unifies features over everything one invocation builds, so -p versus --workspace, --all-targets and dev-dependencies change them. Run cargo build, check, clippy, test and rust-analyzer with the same package selection and --all-targets choice, or enable the features where the dependency is declared so every selection agrees.",
        ),
        Cause::Rustflags => (
            "RUSTFLAGS differ".to_owned(),
            "Set the flags in one place, build.rustflags in .cargo/config.toml, instead of in the environment of one shell or editor. For rust-analyzer set the same RUSTFLAGS through rust-analyzer.cargo.extraEnv.",
        ),
        Cause::Toolchain => (
            "Different toolchains share the build directory".to_owned(),
            "Use one toolchain for the terminal, the editor and scripts, pinned in rust-toolchain.toml, or give the other toolchain its own target directory.",
        ),
        Cause::Platform => (
            "Some builds pass --target and some do not".to_owned(),
            "--target with the host triple still builds a separate copy. Set build.target in .cargo/config.toml so every tool agrees, or leave it out everywhere.",
        ),
        Cause::Profile => (
            "Profile settings differ".to_owned(),
            "Compare [profile] sections such as profile.test, CARGO_PROFILE_* environment variables and cargo rustc arguments between the invocations. Passing --target also changes the profile of build scripts.",
        ),
        Cause::BuildOverride => (
            "Dependencies of build scripts and proc macros are compiled twice".to_owned(),
            "A crate that only build scripts and proc macros need in one invocation is compiled with profile.dev.build-override, which leaves out debug info, so it does not match the copy other invocations made. cargo check always does this. Set debug = true under [profile.dev.build-override] to share them.",
        ),
        Cause::Environment => {
            let list: Vec<&str> = vars.iter().map(String::as_str).collect();
            (
                format!("Build scripts see different values of {}", list.join(", ")),
                "Give every tool the same values, for rust-analyzer through rust-analyzer.cargo.extraEnv. A build script that reruns makes everything that depends on it recompile.",
            )
        }
        Cause::Config => (
            "Linker or unstable feature settings differ".to_owned(),
            "Keep target.<triple>.linker and -Zallow-features the same for every invocation.",
        ),
        Cause::Source => (
            "Builds of another version or of a changed manifest are left over".to_owned(),
            "Cargo keeps old builds after Cargo.lock or a manifest changes. cargo clean -p <package> removes them.",
        ),
        Cause::SeparateDirectory => (
            "The same build is kept in two directories".to_owned(),
            "rust-analyzer builds in its own directory when rust-analyzer.cargo.targetDir is set. That avoids waiting for the build lock and keeps its flags from invalidating cargo builds, at the cost of a second copy.",
        ),
        Cause::RebuiltInPlace => (
            "A dependency was rebuilt in place".to_owned(),
            "These builds are out of date and the next build that uses them recompiles. A build script that reruns because an environment variable or file differs between tools is the usual reason.",
        ),
        Cause::Unknown => (
            "The hash differs for a reason the fingerprints do not record".to_owned(),
            "Cargo also hashes the package version, RUSTC_WORKSPACE_WRAPPER and __CARGO_DEFAULT_LIB_METADATA into unit names. Builds of an older version are the most common case, cargo clean -p <package> removes them.",
        ),
    }
}

fn name_list(names: &[String]) -> String {
    match names.len() {
        0 => String::new(),
        1 => names[0].clone(),
        count if count <= MAX_NAMES => format!("{} and {}", names[..count - 1].join(", "), names[count - 1]),
        count => format!("{} and {} more", names[..MAX_NAMES].join(", "), count - MAX_NAMES),
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// Renders the result as a JSON document.
pub fn to_json(why: &Why<'_>) -> String {
    let worktrees: Vec<Value> = why
        .entries
        .iter()
        .map(|entry| {
            let packages: Vec<Value> = entry
                .findings
                .packages
                .iter()
                .map(|finding| package_json(entry, finding))
                .collect();
            json!({
                "path": entry.worktree.path.display().to_string(),
                "branch": entry.worktree.branch,
                "build_directory": entry.build_dir.display().to_string(),
                "shared_with": entry
                    .shared_with
                    .map(|owner| why.entries[owner].worktree.path.display().to_string()),
                "wasted_bytes": entry.findings.wasted,
                "bytes_by_mode": entry.findings.modes,
                "packages": packages,
            })
        })
        .collect();
    let vars = why.env_vars();
    let advice: Vec<Value> = why
        .advice()
        .into_iter()
        .map(|(cause, names)| {
            let (title, suggestion) = cause_text(cause, &vars);
            json!({
                "cause": cause.key(),
                "title": title,
                "suggestion": suggestion,
                "packages": names,
            })
        })
        .collect();
    let skipped: Vec<Value> = why
        .skipped
        .iter()
        .map(|skipped| json!({"path": skipped.path.display().to_string(), "reason": skipped.reason}))
        .collect();
    let document = json!({
        "command": "cache why",
        "schema": 1,
        "package": why.package,
        "wasted_bytes": why.wasted(),
        "packages_compiled_more_than_once": why.package_names().len(),
        "worktrees": worktrees,
        "advice": advice,
        "skipped": skipped,
    });
    crate::render::to_json_text(&document)
}

fn package_json(entry: &Entry, finding: &PackageFinding) -> Value {
    let variants: Vec<Value> = finding
        .variants
        .iter()
        .map(|&index| {
            let unit = &entry.units[index];
            json!({
                "hash": unit.hash,
                "bytes": unit.bytes,
                "location": unit.location,
                "mode": unit.mode(),
                "unit": unit.fingerprint.label,
            })
        })
        .collect();
    let differences: Vec<Value> = finding
        .differences
        .iter()
        .map(|difference| {
            let name = match &difference.field {
                Field::Env(name) | Field::RebuiltDependency(name) | Field::Dependencies(name) => Some(name.clone()),
                _ => None,
            };
            json!({
                "field": difference.field.key(),
                "name": name,
                "old": json_value(&difference.field, &difference.old),
                "new": json_value(&difference.field, &difference.new),
                "via": difference.via,
                "cause": difference.field.cause().key(),
                "description": describe(difference),
            })
        })
        .collect();
    json!({
        "name": finding.name,
        "wasted_bytes": finding.wasted,
        "variants": variants,
        "differences": differences,
        "build_script_env": finding.tracked_env,
    })
}

/// Feature lists become arrays, every other value is kept as Cargo wrote it.
fn json_value(field: &Field, value: &Value) -> Value {
    match field {
        Field::Features | Field::DeclaredFeatures => value
            .as_str()
            .and_then(parse_feature_list)
            .map_or_else(|| value.clone(), Value::from),
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::{Value, json};

    use super::{Entry, Why, describe, render, to_json};
    use crate::why::diff::{Difference, Field, analyze, tests::workspace};
    use crate::why::fingerprint::Kind;
    use crate::worktree::Worktree;

    fn entry() -> Entry {
        let units = workspace();
        let findings = analyze(&units, None);
        Entry {
            worktree: Worktree {
                path: PathBuf::from("/w/app"),
                branch: Some("main".to_owned()),
                bare: false,
                detached: false,
                locked: false,
                prunable: false,
            },
            build_dir: PathBuf::from("/w/app/target"),
            shared_with: None,
            units,
            findings,
        }
    }

    #[test]
    fn describes_differences_in_plain_words() {
        let difference = |field, old: Value, new: Value, via: &[&str], kind| Difference {
            field,
            old,
            new,
            via: via.iter().map(|name| (*name).to_owned()).collect(),
            kind,
        };
        let features = difference(
            Field::Features,
            Value::from(r#"["default", "std"]"#),
            Value::from(r#"["std", "x"]"#),
            &["dep"],
            Kind::Normal,
        );
        assert_eq!(describe(&features), "features of dep: [default, std] vs [std, x] (+x -default)");
        let flags = difference(Field::Rustflags, json!(["-C", "target-cpu=native"]), json!([]), &[], Kind::Doc);
        assert_eq!(describe(&flags), "RUSTDOCFLAGS: \"-C target-cpu=native\" vs (none)");
        let env = difference(Field::Env("CC".to_owned()), Value::Null, Value::from("clang"), &[], Kind::BuildScriptRun);
        assert_eq!(describe(&env), "environment variable CC: (unset) vs \"clang\"");
        let unknown = difference(Field::Unknown, Value::Null, Value::Null, &[], Kind::Normal);
        assert_eq!(describe(&unknown), "differs in an unknown way (hash differs)");
    }

    #[test]
    fn text_leads_with_the_headline_and_prints_each_suggestion_once() {
        let entries = [entry()];
        let why = Why { entries: &entries, skipped: &[], package: None, home: None };
        let text = render(&why, false);
        assert!(text.starts_with("2 packages are compiled more than once in 1 worktree, 580 B of builds are not shared\n"), "{text}");
        assert!(text.contains("features: [default, std, x] vs [default, std, x, y] (+y)"), "{text}");
        assert!(text.contains("RUSTFLAGS: (none) vs \"--cfg foo\""), "{text}");
        assert!(text.contains("features of dep:"), "{text}");
        assert_eq!(text.matches("Feature sets differ for dep and a").count(), 1, "{text}");
        assert_eq!(text.matches("RUSTFLAGS differ for dep\n").count(), 1, "{text}");
    }

    #[test]
    fn json_lists_variants_and_differences_in_bytes() {
        let entries = [entry()];
        let why = Why { entries: &entries, skipped: &[], package: None, home: None };
        let document: Value = serde_json::from_str(&to_json(&why)).unwrap();
        assert_eq!(document["command"], "cache why");
        assert_eq!(document["schema"], 1);
        assert_eq!(document["wasted_bytes"], 580);
        let dep = &document["worktrees"][0]["packages"][0];
        assert_eq!(dep["name"], "dep");
        assert_eq!(dep["variants"].as_array().unwrap().len(), 3);
        assert_eq!(dep["differences"][0]["field"], "features");
        assert_eq!(dep["differences"][0]["new"], json!(["default", "std", "x", "y"]));
        assert_eq!(document["advice"][0]["cause"], "features");
    }
}
