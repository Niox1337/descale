mod common;

use std::fs;
use std::path::Path;

use common::{command, git, run, sample_repo};

fn report(dir: &Path) -> String {
    let output = run(env!("CARGO_BIN_EXE_descale"), dir, &["report"]);
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn reports_every_worktree_and_ignores_workspace_crates() {
    let temp = tempfile::tempdir().unwrap();
    let repo = sample_repo(temp.path());
    let feature = temp.path().join("repo-feature");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            feature.to_str().unwrap(),
            "-b",
            "feature",
        ],
    );
    run("cargo", &repo, &["build", "-q", "--offline"]);
    run("cargo", &feature, &["build", "-q", "--offline"]);

    let text = report(&feature);

    let headline = text.lines().next().unwrap();
    assert!(
        headline.contains(" in 2 worktrees, nothing duplicated"),
        "headline was: {headline}"
    );
    assert!(!headline.starts_with("0 B"), "headline was: {headline}");
    let rows: Vec<&str> = text.lines().filter(|line| line.contains("repo")).collect();
    assert!(
        rows.iter()
            .any(|row| row.contains("repo-feature") && row.contains("feature"))
    );
    assert!(
        rows.iter()
            .any(|row| !row.contains("repo-feature") && row.contains("main"))
    );
}

#[test]
fn skips_a_nested_worktree_without_its_own_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let repo = sample_repo(temp.path());
    let nested = repo.join(".worktrees/docs");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            nested.to_str().unwrap(),
            "-b",
            "docs",
        ],
    );
    fs::remove_file(nested.join("Cargo.toml")).unwrap();

    let text = report(&repo);

    let skipped = text.split("Skipped").nth(1).expect("a Skipped section");
    assert!(
        skipped.contains(".worktrees"),
        "skipped section was: {skipped}"
    );
    assert!(!text.contains("shares a directory"));
}

#[test]
fn fails_outside_a_git_repository() {
    let temp = tempfile::tempdir().unwrap();
    let output = command(env!("CARGO_BIN_EXE_descale"), temp.path())
        .env("GIT_CEILING_DIRECTORIES", temp.path().parent().unwrap())
        .arg("report")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("audits the worktrees of a git repository"),
        "stderr was: {stderr}"
    );
}

#[test]
fn a_worktree_moved_with_mv_did_not_leave_its_build_directory_behind() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = sample_repo(root);
    let gone = root.join("repo-gone");
    let moved = root.join("repo-moved");
    for (path, branch) in [(&gone, "gone"), (&moved, "moved")] {
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                path.to_str().unwrap(),
                "-b",
                branch,
            ],
        );
    }
    for (path, name) in [(&repo, "main"), (&gone, "gone"), (&moved, "moved")] {
        fs::create_dir_all(path.join(".cargo")).unwrap();
        fs::write(
            path.join(".cargo/config.toml"),
            format!("[build]\ntarget-dir = \"../targets/{name}\"\n"),
        )
        .unwrap();
        run("cargo", path, &["build", "-q", "--offline"]);
    }
    fs::remove_dir_all(&gone).unwrap();
    fs::rename(&moved, root.join("repo-renamed")).unwrap();

    let output = run(env!("CARGO_BIN_EXE_descale"), &repo, &["report", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();

    let left_behind: Vec<&Path> = report["stale_directories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| Path::new(entry["path"].as_str().unwrap()))
        .collect();
    assert!(
        left_behind
            .iter()
            .any(|path| path.ends_with("targets/gone")),
        "{report:#}"
    );
    assert!(
        !left_behind
            .iter()
            .any(|path| path.ends_with("targets/moved")),
        "{report:#}"
    );
}

/// A repository with two built worktrees that both compiled the same git dependency.
fn duplicated_repo(root: &Path) -> std::path::PathBuf {
    let repo = common::repo_with_git_dependency(root);
    let feature = root.join("repo-feature");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            feature.to_str().unwrap(),
            "-b",
            "feature",
        ],
    );
    run("cargo", &repo, &["build", "-q"]);
    run("cargo", &feature, &["build", "-q"]);
    feature
}

#[test]
fn a_strict_run_names_the_limit_and_exits_with_status_2() {
    let temp = tempfile::tempdir().unwrap();
    let feature = duplicated_repo(temp.path());
    let descale = env!("CARGO_BIN_EXE_descale");

    let failing = command(descale, &feature)
        .args(["report", "--strict", "--max-duplicated", "0"])
        .output()
        .unwrap();
    let relaxed = command(descale, &feature)
        .args(["report", "--strict", "--max-duplicated", "1GB"])
        .output()
        .unwrap();

    assert_eq!(failing.status.code(), Some(2));
    let text = String::from_utf8(failing.stdout).unwrap();
    assert!(text.contains("Limits (--strict)"), "{text}");
    assert!(text.contains("raise it with --max-duplicated"), "{text}");
    assert_eq!(relaxed.status.code(), Some(0));
    let text = String::from_utf8(relaxed.stdout).unwrap();
    assert!(text.contains("ok"), "{text}");
}

#[test]
fn the_json_document_keeps_its_field_names() {
    let temp = tempfile::tempdir().unwrap();
    let feature = duplicated_repo(temp.path());

    let output = run(
        env!("CARGO_BIN_EXE_descale"),
        &feature,
        &["--json", "report", "--max-duplicated", "0"],
    );
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();

    let keys = |value: &serde_json::Value| -> Vec<String> {
        let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    assert_eq!(document["command"], "report");
    assert_eq!(document["schema"], 1);
    assert_eq!(
        keys(&document),
        [
            "command",
            "dependency_bloat",
            "duplicated_bytes",
            "duplicated_crates",
            "findings",
            "incremental_bytes",
            "limits",
            "notes",
            "schema",
            "skipped",
            "stale_bytes",
            "stale_directories",
            "strict",
            "total_bytes",
            "unreadable_entries",
            "worktrees"
        ]
    );
    assert_eq!(
        keys(&document["worktrees"][0]),
        [
            "branch",
            "build_dir",
            "detached",
            "duplicated_bytes",
            "incremental_bytes",
            "layouts",
            "locked",
            "path",
            "prunable",
            "shares_directory_with",
            "target_dir",
            "total_bytes"
        ]
    );
    assert_eq!(
        keys(&document["limits"]),
        ["max_duplicated_bytes", "max_stale_bytes"]
    );
    assert_eq!(document["strict"], false);
    let finding = &document["findings"][0];
    assert_eq!(finding["kind"], "duplicated");
    assert_eq!(keys(finding), ["kind", "limit_bytes", "measured_bytes"]);
    assert_eq!(finding["limit_bytes"], 0);
}
