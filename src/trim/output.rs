//! Text and JSON output of `descale trim`.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};

use super::features::{self, Status};
use super::fix::{self, Report};
use super::metadata::Metadata;
use super::{Analysis, Proposal};
use crate::render::to_json_text;
use crate::ui::{Styles, display_path};

/// Number of dropped crates listed by name.
const LISTED_CRATES: usize = 8;
/// Number of proposals shown in full, the rest are summarized.
const SHOWN_PROPOSALS: usize = 6;
/// Longest list of features or names printed on one line.
const LINE_LIMIT: usize = 160;

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn on_target(analysis: &Analysis) -> String {
    analysis
        .target
        .as_ref()
        .map_or_else(String::new, |target| format!(" on {target}"))
}

fn headline(analysis: &Analysis) -> String {
    let count = analysis.proposals.len();
    format!(
        "{} features nothing seems to use, trimming {} would stop compiling {}{}",
        plural(count, "dependency enables", "dependencies enable"),
        if count == 1 { "it" } else { "them" },
        plural(analysis.dropped_total.len(), "crate", "crates"),
        on_target(analysis)
    )
}

/// Joins `items` with commas, cut to about `LINE_LIMIT` characters with a count of the rest.
fn capped(items: &[String]) -> String {
    let mut text = String::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 && text.len() + item.len() > LINE_LIMIT {
            let _ = write!(text, " and {} more", items.len() - index);
            return text;
        }
        if index > 0 {
            text.push_str(", ");
        }
        text.push_str(item);
    }
    text
}

fn location(
    meta: &Metadata,
    analysis: &Analysis,
    proposal: &Proposal,
    home: Option<&Path>,
) -> String {
    let site = &analysis.sites[proposal.site];
    let path = site.manifest.strip_prefix(&meta.root).map_or_else(
        |_| display_path(&site.manifest, home),
        |relative| relative.display().to_string(),
    );
    format!("{path}:{} {}", site.line, site.table_label())
}

fn users(meta: &Metadata, proposal: &Proposal) -> String {
    let names: Vec<&str> = proposal
        .users
        .iter()
        .map(|&member| meta.packages[member].name.as_str())
        .collect();
    names.join(", ")
}

/// Width of the label column of a proposal.
const LABEL: usize = 10;

/// Writes `lines` after `label`, indenting continuation lines to the same column.
fn lines(out: &mut String, label: &str, lines: &[String]) {
    for (index, line) in lines.iter().enumerate() {
        let _ = writeln!(
            out,
            "  {:<LABEL$} {}",
            if index == 0 { label } else { "" },
            line.trim_end()
        );
    }
}

fn field(out: &mut String, label: &str, text: &str) {
    let _ = writeln!(out, "  {label:<LABEL$} {text}");
}

/// A highlighted `note` line, padded outside the color codes.
fn note(out: &mut String, styles: &Styles, text: &str) {
    let label = "note";
    let _ = writeln!(
        out,
        "  {}{} {text}",
        styles.paint(styles.warn, label),
        " ".repeat(LABEL - label.len())
    );
}

/// Removed features with presets and switches of optional dependencies left out, since they
/// have no effect of their own.
fn removed_features(
    meta: &Metadata,
    proposal: &Proposal,
    removed: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let table = &meta.packages[proposal.pkg].features;
    let own: Vec<String> = removed
        .iter()
        .filter(|feature| !features::is_structural_switch(table, &proposal.statuses, feature))
        .cloned()
        .collect();
    if !own.is_empty() {
        return own;
    }
    // Only switches of optional dependencies go, so name them.
    removed
        .iter()
        .filter(|feature| !features::is_pure_preset(table, &proposal.statuses, feature))
        .cloned()
        .collect()
}

fn presets(meta: &Metadata, proposal: &Proposal) -> Vec<String> {
    let table = &meta.packages[proposal.pkg].features;
    proposal
        .plan
        .removed
        .iter()
        .filter(|feature| features::is_pure_preset(table, &proposal.statuses, feature))
        .cloned()
        .collect()
}

fn crate_list(crates: &[String]) -> String {
    let mut text = crates
        .iter()
        .take(LISTED_CRATES)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if crates.len() > LISTED_CRATES {
        let _ = write!(text, " and {} more", crates.len() - LISTED_CRATES);
    }
    text
}

fn proposal_text(
    out: &mut String,
    meta: &Metadata,
    analysis: &Analysis,
    proposal: &Proposal,
    home: Option<&Path>,
    styles: &Styles,
) {
    let package = &meta.packages[proposal.pkg];
    let title = format!("{} {}", package.name, package.version);
    let _ = writeln!(
        out,
        "{}  {}  used by {}",
        styles.paint(styles.section, &title),
        location(meta, analysis, proposal, home),
        users(meta, proposal)
    );
    lines(out, "current", &proposal.before);
    lines(out, "proposed", &proposal.after);
    let mut removed = removed_features(meta, proposal, &proposal.plan.removed).join(", ");
    let presets = presets(meta, proposal);
    if !presets.is_empty() {
        let _ = write!(removed, " (replaces {})", presets.join(", "));
    }
    field(out, "removes", &removed);
    let used: Vec<String> = proposal
        .statuses
        .iter()
        .filter_map(|(feature, status)| match status {
            Status::Used(items) => Some(format!(
                "{feature} ({})",
                items.iter().take(2).cloned().collect::<Vec<_>>().join(", ")
            )),
            _ => None,
        })
        .collect();
    if !used.is_empty() {
        field(out, "uses", &capped(&used));
    }
    // Features turned on by a used feature need no explanation of their own.
    let table = &meta.packages[proposal.pkg].features;
    let used_features = proposal
        .statuses
        .iter()
        .filter(|(_, status)| matches!(status, Status::Used(_)))
        .map(|(f, _)| f.as_str());
    let mut implied = features::expand(table, used_features.clone()).features;
    for feature in used_features {
        implied.remove(feature);
    }
    let unknown: Vec<String> = proposal
        .statuses
        .iter()
        .filter(|(feature, _)| proposal.plan.kept.contains(*feature))
        .filter(|(feature, _)| !implied.contains(*feature) && *feature != "default")
        .filter_map(|(feature, status)| {
            status
                .kept_reason()
                .map(|reason| format!("{feature} ({reason})"))
        })
        .collect();
    if !unknown.is_empty() {
        field(out, "keeps", &capped(&unknown));
    }
    field(
        out,
        "drops",
        &format!(
            "{}: {}",
            plural(proposal.dropped.len(), "crate", "crates"),
            crate_list(&proposal.dropped)
        ),
    );
    field(
        out,
        "confidence",
        &format!(
            "{}, {}",
            proposal.confidence.label(),
            confidence_reason(proposal)
        ),
    );
    let forced = removed_features(meta, proposal, &proposal.forced);
    if !forced.is_empty() {
        note(
            out,
            styles,
            &format!(
                "also keeps {} because other declarations enable it in the same build",
                capped(&forced)
            ),
        );
    }
    if proposal.foreign_platform.is_some() {
        note(
            out,
            styles,
            "--fix leaves it alone because it cannot verify it here",
        );
    }
}

fn confidence_reason(proposal: &Proposal) -> String {
    match proposal.confidence {
        features::Confidence::High => {
            "the removed features only gate public items the code never names".to_owned()
        }
        features::Confidence::Medium => proposal.doubts.join(", and "),
    }
}

/// One line about smaller feature lists that compile the same crates.
fn minor(out: &mut String, meta: &Metadata, analysis: &Analysis) {
    if analysis.minor.is_empty() {
        return;
    }
    let items: Vec<String> = analysis
        .minor
        .iter()
        .map(|proposal| {
            let removed = removed_features(meta, proposal, &proposal.plan.removed);
            format!(
                "{} ({})",
                analysis.sites[proposal.site].key,
                removed.join(", ")
            )
        })
        .collect();
    let _ = writeln!(
        out,
        "\nLow priority, no crate dropped{}: {}. These compile the same crates, so --fix leaves them alone.",
        on_target(analysis),
        capped(&items)
    );
}

/// Renders the proposals of a dry run.
pub fn text(meta: &Metadata, analysis: &Analysis, home: Option<&Path>, color: bool) -> String {
    let styles = Styles::new(color);
    let mut out = String::new();
    if analysis.proposals.is_empty() {
        let headline = format!("No unused feature pulls in a crate{}", on_target(analysis));
        let _ = writeln!(out, "{}", styles.paint(styles.headline, &headline));
        let _ = writeln!(
            out,
            "  Checked {} with presets or default features",
            plural(analysis.checked, "declaration", "declarations")
        );
        minor(&mut out, meta, analysis);
        skipped(&mut out, analysis);
        return out;
    }
    let _ = writeln!(
        out,
        "{}",
        styles.paint(styles.headline, &headline(analysis))
    );
    for proposal in analysis.proposals.iter().take(SHOWN_PROPOSALS) {
        out.push('\n');
        proposal_text(&mut out, meta, analysis, proposal, home, &styles);
    }
    if analysis.proposals.len() > SHOWN_PROPOSALS {
        let rest: Vec<String> = analysis.proposals[SHOWN_PROPOSALS..]
            .iter()
            .map(|proposal| {
                format!(
                    "{} ({})",
                    analysis.sites[proposal.site].key,
                    plural(proposal.dropped.len(), "crate", "crates")
                )
            })
            .collect();
        let _ = writeln!(
            out,
            "\n{} more, with --json for details: {}",
            rest.len(),
            capped(&rest)
        );
    }
    minor(&mut out, meta, analysis);
    skipped(&mut out, analysis);
    let _ = writeln!(
        out,
        "\nApply with descale trim --fix, which applies high confidence proposals, verifies every change with cargo check and a test build of the workspace and of each affected member, and rolls back what breaks. Add --apply-medium to include medium confidence proposals."
    );
    out
}

fn skipped(out: &mut String, analysis: &Analysis) {
    for (name, reason) in &analysis.skipped {
        let _ = writeln!(out, "  Skipped {name}, {reason}");
    }
}

/// Renders the result of `--fix`.
pub fn fix_text(
    meta: &Metadata,
    analysis: &Analysis,
    report: &Report,
    home: Option<&Path>,
    color: bool,
) -> String {
    let styles = Styles::new(color);
    let mut out = String::new();
    if report.outcomes.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            styles.paint(styles.headline, "Nothing to trim, no manifest was changed")
        );
        minor(&mut out, meta, analysis);
        return out;
    }
    let applied = report
        .outcomes
        .iter()
        .filter(|outcome| matches!(outcome.status, fix::Status::Applied | fix::Status::Partial))
        .count();
    let attempted = report
        .outcomes
        .iter()
        .filter(|outcome| !matches!(outcome.status, fix::Status::Held | fix::Status::Skipped))
        .count();
    let headline = format!(
        "Trimmed {} of {}",
        applied,
        plural(attempted, "dependency", "dependencies")
    );
    let _ = writeln!(out, "{}", styles.paint(styles.headline, &headline));
    if let Some(targets) = &report.targets {
        let _ = writeln!(out, "  Verified {targets}");
    }
    if report.lock_refreshed {
        let _ = writeln!(
            out,
            "  Cargo.lock was out of date, cargo updated it while checking the unchanged workspace"
        );
    }
    let names = |status: fix::Status| -> Vec<String> {
        report
            .outcomes
            .iter()
            .filter(|outcome| outcome.status == status)
            .map(|outcome| {
                analysis.sites[analysis.proposals[outcome.proposal].site]
                    .key
                    .clone()
            })
            .collect()
    };
    let held = names(fix::Status::Held);
    if !held.is_empty() {
        let _ = writeln!(
            out,
            "  Not applied, medium confidence: {}. Pass --apply-medium to apply them after the same verification",
            capped(&held)
        );
    }
    let skipped = names(fix::Status::Skipped);
    if !skipped.is_empty() {
        let _ = writeln!(
            out,
            "  Not applied, only compiled for platforms this machine does not build: {}",
            capped(&skipped)
        );
    }
    for outcome in report
        .outcomes
        .iter()
        .filter(|outcome| !matches!(outcome.status, fix::Status::Held | fix::Status::Skipped))
    {
        let proposal = &analysis.proposals[outcome.proposal];
        let package = &meta.packages[proposal.pkg];
        out.push('\n');
        let title = format!("{} {}", package.name, package.version);
        let _ = writeln!(
            out,
            "{}  {}  {}, {}",
            styles.paint(styles.section, &title),
            location(meta, analysis, proposal, home),
            outcome.status.label(),
            plural(outcome.checks, "verification run", "verification runs")
        );
        if matches!(outcome.status, fix::Status::Applied | fix::Status::Partial) {
            lines(&mut out, "before", &outcome.before);
            lines(&mut out, "after", &outcome.after);
            field(
                &mut out,
                "removed",
                &removed_features(meta, proposal, &outcome.removed).join(", "),
            );
        }
        let restored = removed_features(meta, proposal, &outcome.restored);
        if !restored.is_empty() {
            let pronoun = if restored.len() == 1 { "it" } else { "them" };
            let what = outcome
                .failure
                .as_ref()
                .map_or("the build broke", |failure| failure.what.as_str());
            note(
                &mut out,
                &styles,
                &format!(
                    "kept {} because {what} without {pronoun}",
                    restored.join(", ")
                ),
            );
        }
        if let Some(failure) = &outcome.failure {
            field(&mut out, "error", &failure.to_string());
        }
    }
    if !report.changes.is_empty() {
        out.push('\n');
        let width = report
            .changes
            .iter()
            .map(|change| relative(meta, &change.path, home).chars().count())
            .max()
            .unwrap_or(0);
        let (mut insertions, mut deletions) = (0, 0);
        for change in &report.changes {
            let name = relative(meta, &change.path, home);
            let _ = writeln!(
                out,
                " {name:<width$} | {} {}{}",
                change.insertions + change.deletions,
                "+".repeat(change.insertions.min(40)),
                "-".repeat(change.deletions.min(40))
            );
            insertions += change.insertions;
            deletions += change.deletions;
        }
        let _ = writeln!(
            out,
            " {} changed, {}(+), {}(-)",
            plural(report.changes.len(), "file", "files"),
            plural(insertions, "insertion", "insertions"),
            plural(deletions, "deletion", "deletions")
        );
    } else {
        let _ = writeln!(out, "\nNo file was changed.");
    }
    minor(&mut out, meta, analysis);
    out
}

fn relative(meta: &Metadata, path: &Path, home: Option<&Path>) -> String {
    path.strip_prefix(&meta.root).map_or_else(
        |_| display_path(path, home),
        |relative| relative.display().to_string(),
    )
}

fn proposal_json(meta: &Metadata, analysis: &Analysis, proposal: &Proposal) -> Value {
    let package = &meta.packages[proposal.pkg];
    let site = &analysis.sites[proposal.site];
    let statuses: Vec<Value> = proposal
        .statuses
        .iter()
        .map(|(feature, status)| {
            let (state, detail) = match status {
                Status::Used(items) => ("used", json!(items)),
                Status::Unused { clean } => ("unused", json!({ "changes_internal_code": !clean })),
                Status::Unknown(reason) => ("unknown", json!(reason)),
                Status::Structural => ("structural", Value::Null),
            };
            json!({ "feature": feature, "status": state, "detail": detail })
        })
        .collect();
    json!({
        "dependency": site.key,
        "package": package.name,
        "version": package.version,
        "manifest": site.manifest.display().to_string(),
        "line": site.line,
        "table": site.table_label(),
        "workspace_entry": site.workspace_entry,
        "members": proposal.users.iter().map(|&member| meta.packages[member].name.clone()).collect::<Vec<_>>(),
        "current": { "features": proposal.original.features, "default_features": proposal.original.default_features },
        "proposed": { "features": proposal.plan.request.features, "default_features": proposal.plan.request.default_features },
        "current_text": proposal.before.join("\n"),
        "proposed_text": proposal.after.join("\n"),
        "removed_features": removed_features(meta, proposal, &proposal.plan.removed),
        "replaced_presets": presets(meta, proposal),
        "features": statuses,
        "dropped_crates": proposal.dropped,
        "kept_because_enabled_elsewhere": proposal.forced,
        "confidence": proposal.confidence.label(),
        "doubts": proposal.doubts,
        "foreign_platform": proposal.foreign_platform,
    })
}

/// Renders the analysis, and the outcome of `--fix` when given, as a JSON document.
pub fn json(meta: &Metadata, analysis: &Analysis, report: Option<&Report>) -> String {
    let mut document = json!({
        "command": "trim",
        "schema": 1,
        "workspace_root": meta.root.display().to_string(),
        "checked_declarations": analysis.checked,
        "target": analysis.target,
        "proposals": analysis.proposals.iter().map(|proposal| proposal_json(meta, analysis, proposal)).collect::<Vec<_>>(),
        "no_crate_dropped": analysis.minor.iter().map(|proposal| proposal_json(meta, analysis, proposal)).collect::<Vec<_>>(),
        "dropped_crates": analysis.dropped_total,
        "skipped": analysis.skipped.iter().map(|(name, reason)| json!({ "package": name, "reason": reason })).collect::<Vec<_>>(),
    });
    if let Some(report) = report {
        let outcomes: Vec<Value> = report
            .outcomes
            .iter()
            .map(|outcome| {
                let proposal = &analysis.proposals[outcome.proposal];
                json!({
                    "dependency": analysis.sites[proposal.site].key,
                    "manifest": analysis.sites[proposal.site].manifest.display().to_string(),
                    "status": outcome.status.label(),
                    "features": outcome.request.as_ref().map(|request| request.features.clone()),
                    "default_features": outcome.request.as_ref().map(|request| request.default_features),
                    "removed_features": removed_features(meta, proposal, &outcome.removed),
                    "kept_after_failure": removed_features(meta, proposal, &outcome.restored),
                    "verification_runs": outcome.checks,
                    "error": outcome.failure.as_ref().map(ToString::to_string),
                })
            })
            .collect();
        let changes: Vec<Value> = report
            .changes
            .iter()
            .map(|change| json!({ "path": change.path.display().to_string(), "insertions": change.insertions, "deletions": change.deletions }))
            .collect();
        document["fix"] = json!({
            "outcomes": outcomes,
            "changed_files": changes,
            "verified_targets": report.targets,
            "lock_refreshed": report.lock_refreshed,
        });
    }
    to_json_text(&document)
}
