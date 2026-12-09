//! The `descale trim` command.
//!
//! It looks at every direct dependency of the workspace that enables a preset feature or default
//! features, works out which of the enabled features the workspace code appears to use and
//! proposes a smaller feature list. With `--fix` it applies the proposals one at a time and keeps
//! only what `cargo check` and the test build accept.

mod backup;
mod features;
mod fix;
mod lexer;
mod manifest;
mod metadata;
mod output;
mod platform;
mod source;
mod usage;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::PathBuf;

use crate::context::{Context, Outcome};
use crate::error::Error;

use self::features::{Confidence, Plan, Reference, Request, Status};
use self::manifest::Site;
use self::metadata::{Decl, Metadata, Simulation};
use self::source::SourceMap;
use self::usage::Usage;

/// Options of `descale trim`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Rewrite manifests instead of only printing proposals.
    pub fix: bool,
    /// Edit manifests even when they have uncommitted changes.
    pub allow_dirty: bool,
    /// Also run the test suites while verifying a change.
    pub run_tests: bool,
    /// Also apply proposals of medium confidence.
    pub apply_medium: bool,
}

/// Most features a proposal may add to a declaration to replace a preset or default features.
const MAX_ADDED_FEATURES: usize = 4;

/// A smaller feature request for one dependency declaration.
#[derive(Debug, Clone)]
pub struct Proposal {
    /// Index into [`Analysis::sites`].
    pub site: usize,
    /// The dependency package.
    pub pkg: usize,
    /// Workspace members whose code was searched.
    pub users: Vec<usize>,
    /// Features provided by another declaration, such as the shared workspace entry of an
    /// inherited dependency or the own features of the members that inherit an entry.
    pub base: BTreeSet<String>,
    pub original: Request,
    pub plan: Plan,
    /// Features kept because another declaration still enables them.
    pub forced: BTreeSet<String>,
    pub statuses: BTreeMap<String, Status>,
    pub confidence: Confidence,
    /// Why the confidence is not high.
    pub doubts: Vec<String>,
    pub before: Vec<String>,
    pub after: Vec<String>,
    /// Crates that would no longer be compiled for the default target, as `name version`.
    pub dropped: Vec<String>,
    /// The platform of a target specific declaration that this machine does not build, which
    /// `--fix` cannot verify.
    pub foreign_platform: Option<String>,
}

#[derive(Debug)]
pub struct Analysis {
    pub sites: Vec<Site>,
    /// Proposals that stop compiling at least one crate, the ones `--fix` applies.
    pub proposals: Vec<Proposal>,
    /// Smaller feature lists that compile the same crates, shown but never applied.
    pub minor: Vec<Proposal>,
    /// Declarations that enable a preset or default features and were analyzed.
    pub checked: usize,
    /// Crates that applying every proposal would stop compiling.
    pub dropped_total: Vec<String>,
    /// Dependencies that could not be analyzed or trimmed, with the reason.
    pub skipped: Vec<(String, String)>,
    /// The target the crate counts refer to.
    pub target: Option<String>,
}

/// Runs `descale trim` in the workspace that contains `ctx.dir`.
pub fn run(ctx: &Context, options: &Options) -> Result<Outcome, Error> {
    let root = metadata::workspace_root(&ctx.dir)?;
    if let Some(message) = backup::recover(&root)? {
        eprintln!("{message}");
    }
    let meta = metadata::load(&ctx.dir)?;
    let analysis = analyze(&meta)?;
    let home = crate::report::home_directory();
    if !options.fix {
        let text = if ctx.json {
            output::json(&meta, &analysis, None)
        } else {
            output::text(&meta, &analysis, home.as_deref(), true)
        };
        crate::ui::print(&text)?;
        return Ok(if analysis.proposals.is_empty() {
            Outcome::Clean
        } else {
            Outcome::Findings
        });
    }
    let report = fix::apply(&meta, &analysis, options, ctx.json)?;
    let text = if ctx.json {
        output::json(&meta, &analysis, Some(&report))
    } else {
        output::fix_text(&meta, &analysis, &report, home.as_deref(), true)
    };
    crate::ui::print(&text)?;
    Ok(if report.unapplied() {
        Outcome::Findings
    } else {
        Outcome::Clean
    })
}

/// Reads the manifests of the workspace and computes every proposal.
pub fn analyze(meta: &Metadata) -> Result<Analysis, Error> {
    let mut sites = Vec::new();
    let mut site_member = Vec::new();
    let read = |path: &PathBuf| -> Result<String, Error> {
        fs::read_to_string(path).map_err(|source| Error::Io {
            context: format!("failed to read {}", path.display()),
            source,
        })
    };
    let root_manifest = meta.root.join("Cargo.toml");
    for site in manifest::sites(&root_manifest, &read(&root_manifest)?).map_err(Error::Trim)? {
        if site.workspace_entry {
            sites.push(site);
            site_member.push(None);
        }
    }
    for &member in &meta.members {
        let path = meta.packages[member].manifest_path.clone();
        for site in manifest::sites(&path, &read(&path)?).map_err(Error::Trim)? {
            if !site.workspace_entry {
                sites.push(site);
                site_member.push(Some(member));
            }
        }
    }
    let workspace_entries: HashMap<String, usize> = sites
        .iter()
        .enumerate()
        .filter(|(_, site)| site.workspace_entry)
        .map(|(index, site)| (site.key.clone(), index))
        .collect();

    // The dependency package behind every member declaration.
    let mut resolved: BTreeMap<usize, usize> = BTreeMap::new();
    for (index, site) in sites.iter().enumerate() {
        let Some(member) = site_member[index] else {
            continue;
        };
        let package = if site.inherits {
            match workspace_entries.get(&site.key) {
                Some(&entry) => sites[entry].package.clone(),
                None => continue,
            }
        } else {
            site.package.clone()
        };
        let renamed = package != site.key;
        let found = meta.deps.get(&member).into_iter().flatten().find(|dep| {
            meta.packages[dep.pkg].name == package
                && dep.kinds.contains(&site.kind)
                && (!renamed || site.key.replace('-', "_") == dep.name)
        });
        if let Some(dep) = found {
            if !meta.members.contains(&dep.pkg) {
                resolved.insert(index, dep.pkg);
            }
        }
    }

    let host = platform::Host::detect(&meta.root);
    let context = Ctx {
        meta,
        sites: &sites,
        site_member: &site_member,
        workspace_entries: &workspace_entries,
        host: host.as_ref(),
    };
    let baseline = simulate(&context, &HashMap::new(), true);
    let mut usages: HashMap<usize, Usage> = HashMap::new();
    let mut sources: HashMap<usize, SourceMap> = HashMap::new();
    let mut proposals = Vec::new();
    let mut minor = Vec::new();
    let mut skipped = Vec::new();
    let mut checked = 0;

    for mut unit in units(&context, &resolved) {
        let package = &meta.packages[unit.pkg];
        let table = &package.features;
        let triggered = unit
            .request
            .features
            .iter()
            .any(|feature| features::is_umbrella(table, feature))
            || (unit.request.default_features
                && table
                    .get("default")
                    .is_some_and(|entries| !entries.is_empty()));
        if !triggered {
            continue;
        }
        checked += 1;
        let Some((_, lib)) = &package.lib else {
            skipped.push((meta.label(unit.pkg), "it has no library target".to_owned()));
            continue;
        };
        let source = sources.entry(unit.pkg).or_insert_with(|| {
            let names: Vec<&str> = table.keys().map(String::as_str).collect();
            let extra: Vec<PathBuf> = package.build_script.iter().cloned().collect();
            source::scan(lib, &extra, &names)
        });
        if source.files == 0 {
            skipped.push((
                meta.label(unit.pkg),
                format!("its source at {} cannot be read", lib.display()),
            ));
            continue;
        }
        let crate_name = crate_name(meta, &sites[unit.site], unit.pkg);
        let mut usage = Usage::default();
        for member in &unit.users {
            usage.merge(member_usage(meta, &mut usages, *member));
        }
        let anywhere = usage.reexported.contains(&crate_name);
        if anywhere {
            for &member in &meta.members {
                let other = member_usage(meta, &mut usages, member).clone();
                usage.merge(&other);
            }
        }
        let platform_deps: BTreeSet<String> = package
            .decls
            .iter()
            .filter(|decl| decl.target.is_some())
            .map(|decl| decl.key.clone())
            .collect();
        let classify_with = |usage: &Usage| -> BTreeMap<String, Status> {
            let inside = usage.inside(&crate_name);
            let invoked = usage
                .macros
                .iter()
                .map(String::as_str)
                .chain(inside.iter().copied());
            let via_macros = source.reached_by_macros(invoked);
            let reference = Reference {
                crate_name: &crate_name,
                usage,
                anywhere,
                via_macros: &via_macros,
                platform_deps: &platform_deps,
            };
            let mut requested: Vec<&str> =
                unit.request.features.iter().map(String::as_str).collect();
            if unit.request.default_features {
                requested.push("default");
            }
            let mut statuses = features::expand(table, requested.iter().copied())
                .features
                .iter()
                .map(|feature| {
                    (
                        feature.clone(),
                        features::classify(
                            table,
                            feature,
                            source.features.get(feature),
                            &reference,
                        ),
                    )
                })
                .collect();
            features::mark_switches(&mut statuses, &source.switch_groups);
            statuses
        };
        let statuses = classify_with(&usage);
        let mut base = unit.base.clone();
        if !unit.member_features.is_empty() && !anywhere {
            // A feature that every member using it requests on its own needs no place in the shared entry.
            let per_member: Vec<(BTreeMap<String, Status>, BTreeSet<String>)> = unit
                .member_features
                .iter()
                .map(|(member, own)| {
                    let statuses = classify_with(member_usage(meta, &mut usages, *member));
                    (
                        statuses,
                        features::expand(table, own.iter().map(String::as_str)).features,
                    )
                })
                .collect();
            for (feature, status) in &statuses {
                let needed = per_member.iter().any(|(member_statuses, own)| {
                    matches!(member_statuses.get(feature), Some(Status::Used(_)))
                        && !own.contains(feature)
                });
                if matches!(status, Status::Used(_)) && !needed {
                    base.insert(feature.clone());
                }
            }
        }
        // Removals that another declaration keeps enabled change nothing for the workspace build
        // and can break the build of a single member, so they stay.
        let mut force = BTreeSet::new();
        let plan = loop {
            let Some(plan) = features::plan(table, &unit.request, &base, &statuses, &force) else {
                break None;
            };
            let simulation = simulate(
                &context,
                &HashMap::from([(unit.site, plan.request.clone())]),
                false,
            );
            let enabled = simulation
                .features
                .get(&unit.pkg)
                .cloned()
                .unwrap_or_default();
            let still: BTreeSet<String> = plan.removed.intersection(&enabled).cloned().collect();
            if still.is_empty() {
                break Some(plan);
            }
            force.extend(still);
        };
        let Some(plan) = plan else { continue };
        let added = plan
            .request
            .features
            .iter()
            .filter(|feature| !unit.request.features.contains(feature))
            .count();
        if added > MAX_ADDED_FEATURES {
            skipped.push((
                meta.label(unit.pkg),
                format!("a smaller feature list would need {added} explicit features, which is not worth the longer manifest"),
            ));
            continue;
        }
        let ambiguous = ambiguous_names(&plan.removed, source, &usage);
        unit.base = base;
        let mut proposal = proposal(
            &context, &baseline, unit, plan, statuses, anywhere, ambiguous,
        )?;
        proposal.forced = force;
        if proposal.dropped.is_empty() {
            minor.push(proposal);
        } else {
            proposals.push(proposal);
        }
    }

    let overrides: HashMap<usize, Request> = proposals
        .iter()
        .map(|proposal| (proposal.site, proposal.plan.request.clone()))
        .collect();
    let combined = simulate(&context, &overrides, true);
    let dropped_total = labels(meta, baseline.active.difference(&combined.active));
    proposals.sort_by(|a, b| {
        b.dropped
            .len()
            .cmp(&a.dropped.len())
            .then_with(|| meta.packages[a.pkg].name.cmp(&meta.packages[b.pkg].name))
    });
    minor.sort_by(|a, b| meta.packages[a.pkg].name.cmp(&meta.packages[b.pkg].name));
    let target = host.map(|host| host.triple);
    Ok(Analysis {
        sites,
        proposals,
        minor,
        checked,
        dropped_total,
        skipped,
        target,
    })
}

/// Public items of removed features whose names appear in the code without the crate path,
/// which may be uses through a re-export or an import the scan does not follow.
fn ambiguous_names(removed: &BTreeSet<String>, source: &SourceMap, usage: &Usage) -> Vec<String> {
    let mut names = BTreeSet::new();
    for feature in removed {
        for (name, _) in source
            .features
            .get(feature)
            .map(|evidence| &evidence.items)
            .into_iter()
            .flatten()
        {
            if usage.idents.contains(name) {
                names.insert(name.clone());
            }
        }
    }
    names.into_iter().collect()
}

/// Shared lookups for the analysis.
struct Ctx<'a> {
    meta: &'a Metadata,
    sites: &'a [Site],
    site_member: &'a [Option<usize>],
    workspace_entries: &'a HashMap<String, usize>,
    host: Option<&'a platform::Host>,
}

/// One declaration to analyze, with the code it serves.
struct Unit {
    site: usize,
    pkg: usize,
    users: Vec<usize>,
    request: Request,
    base: BTreeSet<String>,
    /// For a shared workspace entry, the features each inheriting member adds itself.
    member_features: Vec<(usize, Vec<String>)>,
}

/// Workspace dependency entries by site, with the package they resolve to and the members that
/// inherit them together with the features each member adds.
type Inheriting = BTreeMap<usize, (usize, Vec<(usize, Vec<String>)>)>;

fn units(ctx: &Ctx<'_>, resolved: &BTreeMap<usize, usize>) -> Vec<Unit> {
    let mut units = Vec::new();
    let mut inheriting: Inheriting = BTreeMap::new();
    for (&index, &pkg) in resolved {
        let site = &ctx.sites[index];
        let Some(member) = ctx.site_member[index] else {
            continue;
        };
        if !site.inherits {
            units.push(Unit {
                site: index,
                pkg,
                users: vec![member],
                request: site.request(),
                base: BTreeSet::new(),
                member_features: Vec::new(),
            });
            continue;
        }
        let Some(&entry) = ctx.workspace_entries.get(&site.key) else {
            continue;
        };
        let users = &mut inheriting.entry(entry).or_insert((pkg, Vec::new())).1;
        match users.iter_mut().find(|(known, _)| *known == member) {
            Some((_, features)) => features.extend(site.features.iter().cloned()),
            None => users.push((member, site.features.clone())),
        }
        if !site.features.is_empty() {
            let shared = ctx.sites[entry].request();
            let mut base: BTreeSet<String> = shared.features.iter().cloned().collect();
            if shared.default_features {
                base.insert("default".to_owned());
            }
            let request = Request {
                features: site.features.clone(),
                default_features: false,
            };
            units.push(Unit {
                site: index,
                pkg,
                users: vec![member],
                request,
                base,
                member_features: Vec::new(),
            });
        }
    }
    for (entry, (pkg, users)) in inheriting {
        units.push(Unit {
            site: entry,
            pkg,
            users: users.iter().map(|(member, _)| *member).collect(),
            request: ctx.sites[entry].request(),
            base: BTreeSet::new(),
            member_features: users,
        });
    }
    units
}

/// The name workspace code uses for the dependency.
fn crate_name(meta: &Metadata, site: &Site, pkg: usize) -> String {
    let package = &meta.packages[pkg];
    if site.key != package.name {
        return site.key.replace('-', "_");
    }
    package
        .lib
        .as_ref()
        .map_or_else(|| package.name.replace('-', "_"), |(name, _)| name.clone())
}

fn member_usage<'a>(
    meta: &Metadata,
    cache: &'a mut HashMap<usize, Usage>,
    member: usize,
) -> &'a Usage {
    cache.entry(member).or_insert_with(|| {
        let root = meta.packages[member]
            .manifest_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_default();
        usage::scan_package(&root)
    })
}

fn labels<'a>(meta: &Metadata, pkgs: impl Iterator<Item = &'a usize>) -> Vec<String> {
    let mut labels: Vec<String> = pkgs.map(|&pkg| meta.label(pkg)).collect();
    labels.sort();
    labels
}

/// Declarations of every workspace member, with `overrides` applied to the sites they name.
fn member_decls(ctx: &Ctx<'_>, overrides: &HashMap<usize, Request>) -> HashMap<usize, Vec<Decl>> {
    let mut decls: HashMap<usize, Vec<Decl>> = ctx
        .meta
        .members
        .iter()
        .map(|&member| (member, Vec::new()))
        .collect();
    for (index, site) in ctx.sites.iter().enumerate() {
        let Some(member) = ctx.site_member[index] else {
            continue;
        };
        let own = overrides
            .get(&index)
            .cloned()
            .unwrap_or_else(|| site.request());
        let (package, features, default_features) = if site.inherits {
            let Some(&entry) = ctx.workspace_entries.get(&site.key) else {
                continue;
            };
            let shared = overrides
                .get(&entry)
                .cloned()
                .unwrap_or_else(|| ctx.sites[entry].request());
            let mut features = shared.features;
            features.extend(own.features);
            (
                ctx.sites[entry].package.clone(),
                features,
                shared.default_features,
            )
        } else {
            (site.package.clone(), own.features, own.default_features)
        };
        decls.entry(member).or_default().push(Decl {
            package,
            key: site.key.clone(),
            kind: site.kind,
            optional: site.optional,
            default_features,
            features,
            target: platform_of(site),
        });
    }
    decls
}

/// The platform of a declaration in a `[target.'...'.dependencies]` table.
fn platform_of(site: &Site) -> Option<String> {
    match site.table.as_slice() {
        [target, platform, ..] if target == "target" => Some(platform.clone()),
        _ => None,
    }
}

/// Replays feature resolution, for the default target only when `on_target` is set.
fn simulate(ctx: &Ctx<'_>, overrides: &HashMap<usize, Request>, on_target: bool) -> Simulation {
    metadata::simulate(
        ctx.meta,
        &member_decls(ctx, overrides),
        if on_target { ctx.host } else { None },
    )
}

fn proposal(
    ctx: &Ctx<'_>,
    baseline: &Simulation,
    unit: Unit,
    plan: Plan,
    statuses: BTreeMap<String, Status>,
    anywhere: bool,
    ambiguous: Vec<String>,
) -> Result<Proposal, Error> {
    let meta = ctx.meta;
    let site = &ctx.sites[unit.site];
    let text = fs::read_to_string(&site.manifest).map_err(|source| Error::Io {
        context: format!("failed to read {}", site.manifest.display()),
        source,
    })?;
    let edited = manifest::edit(&text, site, &plan.request).map_err(Error::Trim)?;
    let (_, before, after) = manifest::changed_lines(&text, &edited);
    let simulation = simulate(
        ctx,
        &HashMap::from([(unit.site, plan.request.clone())]),
        true,
    );
    let dropped = labels(meta, baseline.active.difference(&simulation.active));
    let foreign_platform =
        platform_of(site).filter(|platform| !ctx.host.is_some_and(|host| host.matches(platform)));
    let mut confidence = features::confidence(&plan.removed, &statuses);
    let mut doubts = Vec::new();
    if let Some(platform) = &foreign_platform {
        doubts.push(format!(
            "it is only compiled for {platform}, which this machine does not build"
        ));
    }
    if anywhere {
        doubts.push(
            "the workspace re-exports the crate, so code elsewhere may use what the features gate"
                .to_owned(),
        );
    }
    if !ambiguous.is_empty() {
        let shown: Vec<&str> = ambiguous.iter().take(3).map(String::as_str).collect();
        let more = if ambiguous.len() > 3 {
            format!(" and {} more", ambiguous.len() - 3)
        } else {
            String::new()
        };
        doubts.push(format!(
            "the code names {}{more} without the crate path, which the removed features gate",
            shown.join(", ")
        ));
    }
    if !doubts.is_empty() {
        confidence = Confidence::Medium;
    }
    Ok(Proposal {
        site: unit.site,
        pkg: unit.pkg,
        users: unit.users,
        base: unit.base,
        original: unit.request,
        plan,
        forced: BTreeSet::new(),
        statuses,
        confidence,
        doubts,
        before,
        after,
        dropped,
        foreign_platform,
    })
}
