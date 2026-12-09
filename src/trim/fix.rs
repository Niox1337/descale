//! Applying proposals with verification and automatic rollback.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::backup::{Backup, write_atomic};
use super::features::{self, Confidence, Request};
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
    /// The proposal has medium confidence and `--apply-medium` was not given.
    Held,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Applied => "applied",
            Status::Partial => "partial",
            Status::Reverted => "reverted",
            Status::Skipped => "skipped",
            Status::Held => "not applied",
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
    /// The first failed verification, if any.
    pub failure: Option<Failure>,
    /// Number of configurations that were verified.
    pub checks: usize,
    pub before: Vec<String>,
    pub after: Vec<String>,
}

/// A verification command that failed.
#[derive(Debug, Clone)]
pub struct Failure {
    /// The command, such as `cargo check -p app`.
    pub step: String,
    /// The first error, or the names of the failing tests.
    pub message: String,
    /// What broke, for a sentence such as "kept x because the build broke without it".
    pub what: String,
    /// Cargo could not reach the network or an index while offline.
    network: bool,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.step, self.message)
    }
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
    /// The cargo target selection used for every verification.
    pub targets: Option<String>,
    /// `Cargo.lock` was out of date and cargo rewrote it while checking the unchanged workspace.
    pub lock_refreshed: bool,
}

impl Report {
    /// Some proposal could not be applied in full.
    pub fn unapplied(&self) -> bool {
        self.outcomes
            .iter()
            .any(|outcome| outcome.status != Status::Applied)
    }
}

/// Applies the proposals of `analysis` one dependency at a time.
pub fn apply(
    meta: &Metadata,
    analysis: &Analysis,
    options: &super::Options,
    quiet: bool,
) -> Result<Report, Error> {
    let mut report = Report::default();
    let held = |proposal: &Proposal| {
        if proposal.foreign_platform.is_some() {
            Some(Status::Skipped)
        } else if proposal.confidence == Confidence::Medium && !options.apply_medium {
            Some(Status::Held)
        } else {
            None
        }
    };
    let mut manifests: Vec<PathBuf> = Vec::new();
    for proposal in analysis
        .proposals
        .iter()
        .filter(|proposal| held(proposal).is_none())
    {
        let path = analysis.sites[proposal.site].manifest.clone();
        if !manifests.contains(&path) {
            manifests.push(path);
        }
    }
    if manifests.is_empty() {
        report.outcomes = analysis
            .proposals
            .iter()
            .enumerate()
            .map(|(index, proposal)| untouched(index, held(proposal).unwrap_or(Status::Held)))
            .collect();
        return Ok(report);
    }
    if let Some(outside) = manifests.iter().find(|path| !path.starts_with(&meta.root)) {
        return Err(Error::Trim(format!(
            "refusing to edit {}, it is outside the workspace root {}",
            outside.display(),
            meta.root.display()
        )));
    }
    if !options.allow_dirty {
        refuse_dirty(&meta.root, &manifests)?;
    }
    let lock = meta.root.join("Cargo.lock");
    let mut paths = manifests.clone();
    paths.push(lock.clone());
    let backup = Backup::journaled(&paths, &meta.root)?;
    interrupt::install();
    let progress = |message: &str| {
        if !quiet {
            eprintln!("{message}");
        }
    };
    let members: Vec<String> = meta
        .members
        .iter()
        .map(|&member| {
            format!(
                "{}@{}",
                meta.packages[member].name, meta.packages[member].version
            )
        })
        .collect();
    let mut verifier = Verifier {
        root: meta.root.clone(),
        offline: meta.offline,
        run_tests: options.run_tests,
        targets: Targets::All,
        single_member: members.len() <= 1,
    };

    progress("Checking the workspace before any change");
    let mut baseline = verifier.run(&[])?;
    if baseline.as_ref().is_err_and(|failure| failure.network) && verifier.offline {
        // Some crates are only missing from the local cache, so try once with network access.
        verifier.offline = false;
        baseline = verifier.run(&[])?;
    }
    if baseline.is_err() {
        // Benchmarks often need a nightly compiler, so try again without them.
        let all = std::mem::replace(&mut verifier.targets, Targets::NoBenches);
        if verifier.run(&[])?.is_ok() {
            progress("  benchmarks do not build, verifying without them");
            baseline = Ok(());
        } else {
            verifier.targets = all;
        }
    }
    if let Err(failure) = baseline {
        return Err(Error::Trim(format!(
            "the workspace does not pass verification before any change, fix that first: {failure}"
        )));
    }
    report.targets = Some(verifier.targets.label().to_owned());
    report.lock_refreshed = fs::read(&lock).ok().as_deref() != backup.original(&lock);
    let mut state = State {
        texts: HashMap::new(),
        lock: lock.clone(),
        lock_bytes: fs::read(&lock).ok(),
        verifier: &verifier,
    };
    for path in &manifests {
        let text = fs::read_to_string(path).map_err(|source| Error::Io {
            context: format!("failed to read {}", path.display()),
            source,
        })?;
        state.texts.insert(path.clone(), text);
    }

    for (index, proposal) in analysis.proposals.iter().enumerate() {
        let name = &meta.packages[proposal.pkg].name;
        if let Some(status) = held(proposal) {
            report.outcomes.push(untouched(index, status));
            continue;
        }
        progress(&format!("Trimming {name}"));
        let checked: Vec<String> = if verifier.single_member {
            Vec::new()
        } else {
            proposal
                .users
                .iter()
                .filter_map(|user| meta.members.iter().position(|member| member == user))
                .map(|at| members[at].clone())
                .collect()
        };
        let outcome = state.trim(meta, analysis, index, proposal, &checked, &progress)?;
        progress(&format!("  {}", outcome.status.label()));
        report.outcomes.push(outcome);
    }

    if interrupt::interrupted() {
        return Err(Error::Trim(
            "interrupted, the manifests and Cargo.lock were restored".to_owned(),
        ));
    }
    let changed = report
        .outcomes
        .iter()
        .any(|outcome| matches!(outcome.status, Status::Applied | Status::Partial));
    if !changed {
        // Nothing was trimmed, so even a lock file that cargo refreshed goes back to its bytes.
        backup.restore()?;
        report.lock_refreshed = false;
        return Ok(report);
    }
    for path in backup.paths() {
        let before = backup
            .original(path)
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default();
        let after = fs::read(path)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        if before != after {
            let (insertions, deletions) = line_stat(&before, &after);
            report.changes.push(FileChange {
                path: path.to_path_buf(),
                insertions,
                deletions,
            });
        }
    }
    backup.keep();
    Ok(report)
}

/// The outcome of a proposal that `--fix` leaves alone.
fn untouched(proposal: usize, status: Status) -> Outcome {
    Outcome {
        proposal,
        status,
        request: None,
        removed: BTreeSet::new(),
        restored: BTreeSet::new(),
        failure: None,
        checks: 0,
        before: Vec::new(),
        after: Vec::new(),
    }
}

fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(root);
    command
}

/// Refuses manifests with uncommitted changes and manifests git ignores, whose state git
/// cannot tell.
fn refuse_dirty(root: &Path, manifests: &[PathBuf]) -> Result<(), Error> {
    let output = git(root)
        .args(["status", "--porcelain", "--"])
        .args(manifests)
        .output()
        .map_err(|source| Error::Io {
            context: "failed to run git".to_owned(),
            source,
        })?;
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
    if !dirty.is_empty() {
        return Err(Error::Trim(format!(
            "refusing to edit manifests with uncommitted changes: {}. Commit or stash them, or pass --allow-dirty",
            dirty.join(", ")
        )));
    }
    let ignored = git(root)
        .args(["check-ignore", "--"])
        .args(manifests)
        .output()
        .map_err(|source| Error::Io {
            context: "failed to run git".to_owned(),
            source,
        })?;
    let ignored: Vec<String> = String::from_utf8_lossy(&ignored.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    if !ignored.is_empty() {
        return Err(Error::Trim(format!(
            "refusing to edit manifests that git ignores, so their changes cannot be reviewed: {}. Pass --allow-dirty to edit them anyway",
            ignored.join(", ")
        )));
    }
    Ok(())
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
        write_atomic(path, text.as_bytes()).map_err(|source| Error::Io {
            context: format!("failed to write {}", path.display()),
            source,
        })?;
        match &self.lock_bytes {
            Some(bytes) => write_atomic(&self.lock, bytes),
            None => fs::remove_file(&self.lock).or_else(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(err)
                }
            }),
        }
        .map_err(|source| Error::Io {
            context: format!("failed to write {}", self.lock.display()),
            source,
        })
    }

    /// Applies one proposal, narrowing it down until verification passes.
    fn trim(
        &mut self,
        meta: &Metadata,
        analysis: &Analysis,
        index: usize,
        proposal: &Proposal,
        members: &[String],
        progress: &dyn Fn(&str),
    ) -> Result<Outcome, Error> {
        let site = &analysis.sites[proposal.site];
        let table = &meta.packages[proposal.pkg].features;
        let accepted = self.texts.get(&site.manifest).cloned().unwrap_or_default();
        let units: Vec<String> = proposal
            .plan
            .removed
            .iter()
            .filter(|feature| !features::is_pure_preset(table, &proposal.statuses, feature))
            .cloned()
            .collect();
        let mut search = Search {
            proposal,
            table,
            units: &units,
            last_tested: None,
            first_failure: None,
            tests: 0,
        };
        let mut attempt = |remove: &BTreeSet<String>| -> Result<bool, Error> {
            let Some(plan) = search.plan_for(remove) else {
                return Ok(true);
            };
            let text = manifest::edit(&accepted, site, &plan.request).map_err(Error::Trim)?;
            self.write(&site.manifest, &text)?;
            search.tests += 1;
            let result = self.verifier.run(members)?;
            search.last_tested = Some(remove.clone());
            match result {
                Ok(()) => Ok(true),
                Err(failure) => {
                    search.first_failure.get_or_insert(failure);
                    Ok(false)
                }
            }
        };
        let kept_removals = narrow(&units, &mut attempt, progress)?;

        let plan = search.plan_for(&kept_removals);
        let reverted = |failure: Option<Failure>, checks: usize| Outcome {
            proposal: index,
            status: Status::Reverted,
            request: None,
            removed: BTreeSet::new(),
            restored: proposal.plan.removed.clone(),
            failure,
            checks,
            before: Vec::new(),
            after: Vec::new(),
        };
        let Some(plan) = plan.filter(|_| !kept_removals.is_empty()) else {
            self.write(&site.manifest, &accepted)?;
            return Ok(reverted(search.first_failure, search.tests));
        };
        let text = manifest::edit(&accepted, site, &plan.request).map_err(Error::Trim)?;
        let retest = search.last_tested.as_ref() != Some(&kept_removals);
        if retest {
            self.write(&site.manifest, &text)?;
            if let Err(failure) = self.verifier.run(members)? {
                self.write(&site.manifest, &accepted)?;
                return Ok(reverted(Some(failure), search.tests + 1));
            }
        }
        self.lock_bytes = fs::read(&self.lock).ok();
        self.texts.insert(site.manifest.clone(), text.clone());
        let (_, before, after) = manifest::changed_lines(&accepted, &text);
        let restored: BTreeSet<String> = proposal
            .plan
            .removed
            .difference(&plan.removed)
            .cloned()
            .collect();
        let status = if restored.is_empty() {
            Status::Applied
        } else {
            Status::Partial
        };
        Ok(Outcome {
            proposal: index,
            status,
            request: Some(plan.request),
            removed: plan.removed,
            restored,
            failure: search.first_failure,
            checks: search.tests + usize::from(retest),
            before,
            after,
        })
    }
}

struct Search<'a> {
    proposal: &'a Proposal,
    table: &'a features::FeatureTable,
    units: &'a [String],
    last_tested: Option<BTreeSet<String>>,
    first_failure: Option<Failure>,
    tests: usize,
}

impl Search<'_> {
    /// The plan that removes only the features in `remove`.
    fn plan_for(&self, remove: &BTreeSet<String>) -> Option<features::Plan> {
        let mut force: BTreeSet<String> = self
            .units
            .iter()
            .filter(|unit| !remove.contains(*unit))
            .cloned()
            .collect();
        force.extend(self.proposal.forced.iter().cloned());
        features::plan(
            self.table,
            &self.proposal.original,
            &self.proposal.base,
            &self.proposal.statuses,
            &force,
        )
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
    progress(&format!(
        "  verification failed, narrowing down {} removed features",
        units.len()
    ));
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

/// Which targets verification builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Targets {
    All,
    /// Every target except benchmarks, for workspaces whose benchmarks need a nightly compiler.
    NoBenches,
}

impl Targets {
    fn args(self) -> &'static [&'static str] {
        match self {
            Targets::All => &["--all-targets"],
            Targets::NoBenches => &["--lib", "--bins", "--tests", "--examples"],
        }
    }

    fn label(self) -> &'static str {
        match self {
            Targets::All => "all targets",
            Targets::NoBenches => {
                "all targets except benchmarks, which do not build before any change"
            }
        }
    }
}

/// Runs the commands that decide whether a configuration is acceptable.
struct Verifier {
    root: PathBuf,
    offline: bool,
    run_tests: bool,
    targets: Targets,
    /// The workspace has one member, so the workspace build is the build of that member.
    single_member: bool,
}

impl Verifier {
    /// Checks the whole workspace, then each package in `members` on its own, since a member
    /// built alone does not get the features its siblings enable.
    /// `Ok(Err(failure))` when the configuration fails, `Err` when cargo cannot run or the user
    /// interrupted.
    fn run(&self, members: &[String]) -> Result<Result<(), Failure>, Error> {
        let mut steps: Vec<(Vec<&str>, &str)> = vec![
            (vec!["check", "--workspace"], "the build broke"),
            (
                vec!["test", "--workspace", "--no-run"],
                "the test build broke",
            ),
        ];
        for member in members {
            steps.push((vec!["check", "-p", member], "the build broke"));
            steps.push((
                vec!["test", "-p", member, "--no-run"],
                "the test build broke",
            ));
        }
        if self.run_tests {
            steps.push((vec!["test", "--workspace"], "tests failed"));
        }
        for (step, what) in steps {
            let mut command = cargo(&self.root);
            command.args(&step);
            if step.first() != Some(&"test") || step.contains(&"--no-run") {
                command.args(self.targets.args());
            }
            command.args(["--color", "never"]);
            if self.offline {
                command.arg("--offline");
            }
            let output = interrupt::output(&mut command).map_err(|source| Error::Io {
                context: "failed to run cargo".to_owned(),
                source,
            })?;
            if interrupt::interrupted() {
                return Err(Error::Trim(
                    "interrupted, the manifests and Cargo.lock were restored".to_owned(),
                ));
            }
            if !output.status.success() {
                let shown = step
                    .iter()
                    .map(|arg| arg.split('@').next().unwrap_or(arg))
                    .collect::<Vec<_>>()
                    .join(" ");
                return Ok(Err(failure(
                    &format!("cargo {shown}"),
                    what,
                    &output.stdout,
                    &output.stderr,
                )));
            }
        }
        Ok(Ok(()))
    }
}

/// Describes a failed cargo command, naming failing tests when there are some.
fn failure(step: &str, what: &str, stdout: &[u8], stderr: &[u8]) -> Failure {
    let raw_stderr = stderr;
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);
    let failed: Vec<&str> = stdout
        .lines()
        .filter_map(|line| {
            line.strip_prefix("test ")
                .and_then(|rest| rest.strip_suffix(" ... FAILED"))
        })
        .collect();
    let (message, what) = if failed.is_empty() {
        (
            first_error(raw_stderr).unwrap_or_else(|| "cargo failed".to_owned()),
            what.to_owned(),
        )
    } else {
        let shown = failed
            .iter()
            .take(3)
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        let more = if failed.len() > 3 {
            format!(" and {} more", failed.len() - 3)
        } else {
            String::new()
        };
        (
            format!("failing tests: {shown}{more}"),
            format!("test {} failed", failed[0]),
        )
    };
    let network = stderr.contains("offline mode")
        || stderr.contains("--offline")
        || stderr.contains("failed to download");
    Failure {
        step: step.to_owned(),
        message,
        what,
        network,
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
    let insertions = counts
        .values()
        .filter(|count| **count > 0)
        .map(|count| count.unsigned_abs())
        .sum();
    let deletions = counts
        .values()
        .filter(|count| **count < 0)
        .map(|count| count.unsigned_abs())
        .sum();
    (insertions, deletions)
}

#[cfg(unix)]
mod interrupt {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Output};
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    static INTERRUPTED: AtomicBool = AtomicBool::new(false);
    /// Process group of the running cargo command, 0 when none runs.
    static CHILD: AtomicI32 = AtomicI32::new(0);

    extern "C" fn record(_signal: libc::c_int) {
        INTERRUPTED.store(true, Ordering::SeqCst);
        let child = CHILD.load(Ordering::SeqCst);
        if child > 0 {
            // SAFETY: kill is async-signal-safe.
            unsafe {
                libc::kill(-child, libc::SIGTERM);
            }
        }
    }

    /// Records SIGINT, SIGTERM and SIGHUP instead of exiting, so the backups can be restored,
    /// and stops the running cargo command.
    pub fn install() {
        let handler = record as extern "C" fn(libc::c_int);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only uses atomics and kill, which are async-signal-safe.
            unsafe {
                libc::signal(signal, handler as libc::sighandler_t);
            }
        }
    }

    pub fn interrupted() -> bool {
        INTERRUPTED.load(Ordering::SeqCst)
    }

    /// Runs `command` in its own process group, which the signal handler can stop as a whole.
    pub fn output(command: &mut Command) -> io::Result<Output> {
        command.process_group(0);
        let child = command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let pid = i32::try_from(child.id()).unwrap_or(0);
        CHILD.store(pid, Ordering::SeqCst);
        if interrupted() && pid > 0 {
            // SAFETY: kill only sends a signal.
            unsafe {
                libc::kill(-pid, libc::SIGTERM);
            }
        }
        let output = child.wait_with_output();
        CHILD.store(0, Ordering::SeqCst);
        output
    }
}

#[cfg(not(unix))]
mod interrupt {
    use std::io;
    use std::process::{Command, Output};

    // shortcut: Ctrl-C ends the process without restoring backups on this platform, so the next
    // run restores them from the journal, upgrade with a console control handler when Windows
    // users run `--fix` interactively.
    pub fn install() {}

    pub fn interrupted() -> bool {
        false
    }

    pub fn output(command: &mut Command) -> io::Result<Output> {
        command.output()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{failure, line_stat, narrow};

    #[test]
    fn names_failing_tests_and_recognizes_offline_errors() {
        let stdout = b"running 2 tests\ntest parse::works ... ok\ntest parse::colors ... FAILED\n";
        let test = failure(
            "cargo test",
            "tests failed",
            stdout,
            b"error: test failed, to rerun pass `--lib`\n",
        );
        assert_eq!(test.what, "test parse::colors failed");
        assert_eq!(test.message, "failing tests: parse::colors");

        let offline = b"error: no matching package named `foo` found\nAs a reminder, you're using offline mode (--offline)\n";
        let fetch = failure("cargo check", "the build broke", b"", offline);
        assert!(fetch.network);
        assert_eq!(
            fetch.to_string(),
            "cargo check: no matching package named `foo` found"
        );
        assert!(
            !failure(
                "cargo check",
                "the build broke",
                b"",
                b"error[E0425]: cannot find value `x`\n"
            )
            .network
        );
    }

    #[test]
    fn narrows_down_to_the_removals_that_keep_the_build_working() {
        let units: Vec<String> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|unit| (*unit).to_owned())
            .collect();
        let mut tried = Vec::new();
        // Removing `c` or `e` breaks the build.
        let mut attempt = |remove: &BTreeSet<String>| {
            tried.push(remove.clone());
            Ok(!remove.contains("c") && !remove.contains("e"))
        };
        let kept = narrow(&units, &mut attempt, &|_| {}).unwrap();
        assert_eq!(
            kept,
            BTreeSet::from(["a".to_owned(), "b".to_owned(), "d".to_owned()])
        );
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
