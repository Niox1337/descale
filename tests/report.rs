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
        headline.contains(" in 2 worktrees, 0 B duplicated"),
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
