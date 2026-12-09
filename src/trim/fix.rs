//! Applying proposals with verification and automatic rollback.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::backup::Backup;
use super::features::{self, Request};
use super::manifest;
use super::metadata::{Metadata, cargo, first_error};
use super::{Analysis, Proposal};
use crate::error::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Every proposed feature was removed.
    Applied,
    /// Some removals broke the build and were put back.
    Partial,
    /// No removal passed verification, the declaration is unchanged.
    Reverted,
    /// The declaration only applies to another platform, so it cannot be verified here.
    Skipped,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Applied => "applied",
            Status::Partial => "partial",
            Status::Reverted => "reverted",
            Status::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Outcome {
    /// Index into [`Analysis::proposals`].
    pub proposal: usize,
    pub status: Status,
    /// The request that was written, absent when reverted.
    pub request: Option<Request>,
    /// Features no longer enabled through the declaration.
    pub removed: BTreeSet<String>,
    /// Removals that broke verification.
    pub restored: BTreeSet<String>,
    /// First error of the failing verification, if any.
    pub error: Option<String>,
    /// Number of configurations that were verified.
    pub checks: usize,
    pub before: Vec<String>,
    pub after: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct FileChange {
    pub path: PathBuf,
    pub insertions: usize,
    pub deletions: usize,
}

#[derive(Debug, Default)]
pub struct Report {
    pub outcomes: Vec<Outcome>,
    pub changes: Vec<FileChange>,
}

impl Report {
    /// Some proposal could not be applied in full.
    pub fn unapplied(&self) -> bool {
        self.outcomes.iter().any(|outcome| outcome.status != Status::Applied)
    }
}

/// Applies the proposals of `analysis` one dependency at a time.
pub fn apply(meta: &Metadata, analysis: &Analysis, options: &super::Options, quiet: bool) -> Result<Report, Error> {
    let mut report = Report::default();
    if analysis.proposals.is_empty() {
        return Ok(report);
    }
    let mut manifests: Vec<PathBuf> = Vec::new();
    for proposal in &analysis.proposals {
        let path = analysis.sites[proposal.site].manifest.clone();
        if !manifests.contains(&path) {
            manifests.push(path);
        }
    }
    if analysis.proposals.iter().all(|proposal| proposal.foreign_platform.is_some()) {
        report.outcomes = (0..analysis.proposals.len()).map(skipped).collect();
        return Ok(report);
    }
    if !options.allow_dirty {
        refuse_dirty(&meta.root, &manifests)?;
    }
    let lock = meta.root.join("Cargo.lock");
    let mut paths = manifests.clone();
    paths.push(lock.clone());
    let backup = Backup::new(&paths)?;
    interrupt::install();
    let progress = |message: &str| {
        if !quiet {
            eprintln!("{message}");
        }
    };
    let mut verifier = Verifier { root: meta.root.clone(), offline: meta.offline, run_tests: options.run_tests };

    progress("Checking the workspace before any change");
    let mut baseline = verifier.run()?;
    if baseline.is_err() && verifier.offline {
        // Some crates may only be missing from the local cache, so try once with network access.
        verifier.offline = false;
        baseline = verifier.run()?;
    }
    if let Err(message) = baseline {
        return Err(Error::Trim(format!(
            "the workspace does not pass verification before any change, fix that first: {message}"
        )));
    }
    let mut state = State {
        texts: HashMap::new(),
        lock: lock.clone(),
        lock_bytes: fs::read(&lock).ok(),
        verifier: &verifier,
    };
    for path in &manifests {
        let text = fs::read_to_string(path)
            .map_err(|source| Error::Io { context: format!("failed to read {}", path.display()), source })?;
        state.texts.insert(path.clone(), text);
    }

    for (index, proposal) in analysis.proposals.iter().enumerate() {
        let name = &meta.packages[proposal.pkg].name;
        if let Some(platform) = &proposal.foreign_platform {
            progress(&format!("Skipping {name}, it is only compiled for {platform}"));
            report.outcomes.push(skipped(index));
            continue;
        }
        progress(&format!("Trimming {name}"));
        let outcome = state.trim(meta, analysis, index, proposal, &progress)?;
        progress(&format!("  {}", outcome.status.label()));
        report.outcomes.push(outcome);
    }

    for path in backup.paths() {
        let before = backup.original(path).map(|bytes| String::from_utf8_lossy(bytes).into_owned()).unwrap_or_default();
        let after = fs::read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default();
        if before != after {
            let (insertions, deletions) = line_stat(&before, &after);
            report.changes.push(FileChange { path: path.to_path_buf(), insertions, deletions });
        }
    }
    if interrupt::interrupted() {
        return Err(Error::Trim("interrupted, the manifests and Cargo.lock were restored".to_owned()));
    }
    backup.keep();
    Ok(report)
}

/// The outcome of a proposal for a platform this machine does not build.
fn skipped(proposal: usize) -> Outcome {
    Outcome {
        proposal,
        status: Status::Skipped,
        request: None,
        removed: BTreeSet::new(),
        restored: BTreeSet::new(),
        error: None,
        checks: 0,
        before: Vec::new(),
        after: Vec::new(),
    }
}

fn refuse_dirty(root: &Path, manifests: &[PathBuf]) -> Result<(), Error> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["status", "--porcelain", "--"])
        .args(manifests)
        .output()
        .map_err(|source| Error::Io { context: "failed to run git".to_owned(), source })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Trim(format!(
            "cannot check the manifests for uncommitted changes ({}), pass --allow-dirty to edit them anyway",
            stderr.trim()
        )));
    }
    let dirty: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.get(3..))
        .map(str::to_owned)
        .collect();
    if dirty.is_empty() {
        return Ok(());
    }
    Err(Error::Trim(format!(
        "refusing to edit manifests with uncommitted changes: {}. Commit or stash them, or pass --allow-dirty",
        dirty.join(", ")
    )))
}

struct State<'a> {
    /// Accepted contents of every manifest that may change.
    texts: HashMap<PathBuf, String>,
    lock: PathBuf,
    /// Accepted contents of `Cargo.lock`.
    lock_bytes: Option<Vec<u8>>,
    verifier: &'a Verifier,
}

impl State<'_> {
    fn write(&self, path: &Path, text: &str) -> Result<(), Error> {
        fs::write(path, text).map_err(|source| Error::Io { context: format!("failed to write {}", path.display()), source })?;
        match &self.lock_bytes {
            Some(bytes) => fs::write(&self.lock, bytes),
            None => fs::remove_file(&self.lock).or_else(|err| if err.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(err) }),
        }
        .map_err(|source| Error::Io { context: format!("failed to write {}", self.lock.display()), source })
    }

    /// Applies one proposal, narrowing it down until verification passes.
    fn trim(
        &mut self,
        meta: &Metadata,
        analysis: &Analysis,
        index: usize,
        proposal: &Proposal,
        progress: &dyn Fn(&str),
    ) -> Result<Outcome, Error> {
        let site = &analysis.sites[proposal.site];
        let table = &meta.packages[proposal.pkg].features;
        let accepted = self.texts.get(&site.manifest).cloned().unwrap_or_default();
        let units: Vec<String> =
            proposal.plan.removed.iter().filter(|feature| !features::is_pure_preset(table, &proposal.statuses, feature)).cloned().collect();
        let mut search = Search {
            proposal,
            table,
            units: &units,
            last_tested: None,
            first_error: None,
            tests: 0,
        };
        let mut attempt = |remove: &BTreeSet<String>| -> Result<bool, Error> {
            let Some(plan) = search.plan_for(remove) else { return Ok(true) };
            let text = manifest::edit(&accepted, site, &plan.request).map_err(Error::Trim)?;
            self.write(&site.manifest, &text)?;
            search.tests += 1;
            let result = self.verifier.run()?;
            search.last_tested = Some(remove.clone());
            match result {
                Ok(()) => Ok(true),
                Err(message) => {
                    search.first_error.get_or_insert(message);
                    Ok(false)
                }
            }
        };
        let kept_removals = narrow(&units, &mut attempt, progress)?;

        let plan = search.plan_for(&kept_removals);
        let Some(plan) = plan.filter(|_| !kept_removals.is_empty()) else {
            self.write(&site.manifest, &accepted)?;
            return Ok(Outcome {
                proposal: index,
                status: Status::Reverted,
                request: None,
                removed: BTreeSet::new(),
                restored: all_removed(proposal),
                error: search.first_error,
                checks: search.tests,
                before: Vec::new(),
                after: Vec::new(),
            });
        };
        let text = manifest::edit(&accepted, site, &plan.request).map_err(Error::Trim)?;
        if search.last_tested.as_ref() != Some(&kept_removals) {
            self.write(&site.manifest, &text)?;
            if let Err(message) = self.verifier.run()? {
                self.write(&site.manifest, &accepted)?;
                return Ok(Outcome {
                    proposal: index,
                    status: Status::Reverted,
                    request: None,
                    removed: BTreeSet::new(),
                    restored: all_removed(proposal),
                    error: Some(message),
                    checks: search.tests + 1,
                    before: Vec::new(),
                    after: Vec::new(),
                });
            }
        }
        self.lock_bytes = fs::read(&self.lock).ok();
        self.texts.insert(site.manifest.clone(), text.clone());
        let (_, before, after) = manifest::changed_lines(&accepted, &text);
        let restored: BTreeSet<String> = proposal.plan.removed.difference(&plan.removed).cloned().collect();
        let status = if restored.is_empty() { Status::Applied } else { Status::Partial };
        Ok(Outcome {
            proposal: index,
            status,
            request: Some(plan.request),
            removed: plan.removed,
            restored,
            error: search.first_error,
            checks: search.tests + usize::from(search.last_tested.as_ref() != Some(&kept_removals)),
            before,
            after,
        })
    }
}

fn all_removed(proposal: &Proposal) -> BTreeSet<String> {
    proposal.plan.removed.clone()
}

struct Search<'a> {
    proposal: &'a Proposal,
    table: &'a features::FeatureTable,
    units: &'a [String],
    last_tested: Option<BTreeSet<String>>,
    first_error: Option<String>,
    tests: usize,
}

impl Search<'_> {
    /// The plan that removes only the features in `remove`.
    fn plan_for(&self, remove: &BTreeSet<String>) -> Option<features::Plan> {
        let force: BTreeSet<String> = self.units.iter().filter(|unit| !remove.contains(*unit)).cloned().collect();
        features::plan(self.table, &self.proposal.original, &self.proposal.base, &self.proposal.statuses, &force)
    }
}

/// Finds a large set of `units` that `attempt` accepts. The whole set is tried first, after a
/// failure each half is narrowed down on its own.
fn narrow(
    units: &[String],
    attempt: &mut dyn FnMut(&BTreeSet<String>) -> Result<bool, Error>,
    progress: &dyn Fn(&str),
) -> Result<BTreeSet<String>, Error> {
    let all: BTreeSet<String> = units.iter().cloned().collect();
    if attempt(&all)? {
        return Ok(all);
    }
    if units.len() <= 1 {
        return Ok(BTreeSet::new());
    }
    progress(&format!("  verification failed, narrowing down {} removed features", units.len()));
    let (left, right) = units.split_at(units.len() / 2);
    let accepted = bisect(BTreeSet::new(), left, attempt)?;
    bisect(accepted, right, attempt)
}

/// Adds as many of `candidates` to `accepted` as `attempt` accepts, testing halves of the
/// candidates when the whole set fails.
fn bisect(
    accepted: BTreeSet<String>,
    candidates: &[String],
    attempt: &mut dyn FnMut(&BTreeSet<String>) -> Result<bool, Error>,
) -> Result<BTreeSet<String>, Error> {
    if candidates.is_empty() {
        return Ok(accepted);
    }
    let mut trial = accepted.clone();
    trial.extend(candidates.iter().cloned());
    if attempt(&trial)? {
        return Ok(trial);
    }
    if candidates.len() == 1 {
        return Ok(accepted);
    }
    let (left, right) = candidates.split_at(candidates.len() / 2);
    let accepted = bisect(accepted, left, attempt)?;
    bisect(accepted, right, attempt)
}

/// Runs the commands that decide whether a configuration is acceptable.
struct Verifier {
    root: PathBuf,
    offline: bool,
    run_tests: bool,
}

impl Verifier {
    /// `Ok(Err(message))` when the configuration fails, `Err` when cargo cannot run or the user interrupted.
    fn run(&self) -> Result<Result<(), String>, Error> {
        let mut steps: Vec<Vec<&str>> = vec![
            vec!["check", "--workspace", "--all-targets"],
            vec!["test", "--workspace", "--all-targets", "--no-run"],
        ];
        if self.run_tests {
            steps.push(vec!["test", "--workspace"]);
        }
        for step in steps {
            let mut command = cargo(&self.root);
            command.args(&step).args(["--color", "never"]);
            if self.offline {
                command.arg("--offline");
            }
            let output = command
                .output()
                .map_err(|source| Error::Io { context: "failed to run cargo".to_owned(), source })?;
            if interrupt::interrupted() {
                return Err(Error::Trim("interrupted, the manifests and Cargo.lock were restored".to_owned()));
            }
            if !output.status.success() {
                let message = first_error(&output.stderr).unwrap_or_else(|| "cargo failed".to_owned());
                return Ok(Err(format!("cargo {}: {message}", step[0])));
            }
        }
        Ok(Ok(()))
    }
}

/// Counts inserted and deleted lines between two texts by comparing line multisets.
// shortcut: moved lines count as unchanged, upgrade to a real diff if moves need to show up.
pub fn line_stat(before: &str, after: &str) -> (usize, usize) {
    let mut counts: HashMap<&str, isize> = HashMap::new();
    for line in before.lines() {
        *counts.entry(line).or_default() -= 1;
    }
    for line in after.lines() {
        *counts.entry(line).or_default() += 1;
    }
    let insertions = counts.values().filter(|count| **count > 0).map(|count| count.unsigned_abs()).sum();
    let deletions = counts.values().filter(|count| **count < 0).map(|count| count.unsigned_abs()).sum();
    (insertions, deletions)
}

#[cfg(unix)]
mod interrupt {
    use std::sync::atomic::{AtomicBool, Ordering};

    static INTERRUPTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn record(_signal: libc::c_int) {
        INTERRUPTED.store(true, Ordering::SeqCst);
    }

    /// Records SIGINT, SIGTERM and SIGHUP instead of exiting, so the backups can be restored.
    pub fn install() {
        let handler = record as extern "C" fn(libc::c_int);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
            unsafe {
                libc::signal(signal, handler as libc::sighandler_t);
            }
        }
    }

    pub fn interrupted() -> bool {
        INTERRUPTED.load(Ordering::SeqCst)
    }
}

#[cfg(not(unix))]
mod interrupt {
    // shortcut: Ctrl-C ends the process without restoring backups on this platform, upgrade with
    // a console control handler when Windows users run `--fix` interactively.
    pub fn install() {}

    pub fn interrupted() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{line_stat, narrow};

    #[test]
    fn narrows_down_to_the_removals_that_keep_the_build_working() {
        let units: Vec<String> = ["a", "b", "c", "d", "e"].iter().map(|unit| (*unit).to_owned()).collect();
        let mut tried = Vec::new();
        // Removing `c` or `e` breaks the build.
        let mut attempt = |remove: &BTreeSet<String>| {
            tried.push(remove.clone());
            Ok(!remove.contains("c") && !remove.contains("e"))
        };
        let kept = narrow(&units, &mut attempt, &|_| {}).unwrap();
        assert_eq!(kept, BTreeSet::from(["a".to_owned(), "b".to_owned(), "d".to_owned()]));
        assert!(tried.len() <= 2 * units.len(), "{tried:?}");

        let mut never = |_: &BTreeSet<String>| Ok(false);
        assert!(narrow(&units, &mut never, &|_| {}).unwrap().is_empty());
    }

    #[test]
    fn counts_changed_lines() {
        assert_eq!(line_stat("a\nb\nc\n", "a\nB\nc\nd\n"), (2, 1));
        assert_eq!(line_stat("same\n", "same\n"), (0, 0));
    }
}
