use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Runs a command in `dir`, which must succeed, with the git settings of the host removed.
fn run(program: &str, dir: &Path, args: &[&str]) -> Output {
    let output = command(program, dir).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{program} {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn command(program: &str, dir: &Path) -> Command {
    let mut command = Command::new(program);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    command
        .current_dir(dir)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", empty_file());
    command
}

fn empty_file() -> PathBuf {
    let path = std::env::temp_dir().join("descale-test-empty-gitconfig");
    fs::write(&path, "").unwrap();
    path
}

fn git(dir: &Path, args: &[&str]) {
    let mut full = vec![
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@example.com",
        "-c",
        "commit.gpgsign=false",
    ];
    full.extend_from_slice(args);
    run("git", dir, &full);
}

/// Creates a repository with one dependency-free crate and a committed first revision.
fn sample_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    fs::write(repo.join(".gitignore"), "target\n.worktrees\n").unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    repo
}

fn report(dir: &Path) -> String {
    let output = run(env!("CARGO_BIN_EXE_descale"), dir, &["report"]);
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn reports_every_worktree_and_ignores_workspace_crates() {
    let temp = tempfile::tempdir().unwrap();
    let repo = sample_repo(temp.path());
    let feature = temp.path().join("repo-feature");
    git(&repo, &["worktree", "add", "-q", feature.to_str().unwrap(), "-b", "feature"]);
    run("cargo", &repo, &["build", "-q", "--offline"]);
    run("cargo", &feature, &["build", "-q", "--offline"]);

    let text = report(&feature);

    let headline = text.lines().next().unwrap();
    assert!(headline.contains(" in 2 worktrees, 0 B duplicated"), "headline was: {headline}");
    assert!(!headline.starts_with("0 B"), "headline was: {headline}");
    let rows: Vec<&str> = text.lines().filter(|line| line.contains("repo")).collect();
    assert!(rows.iter().any(|row| row.contains("repo-feature") && row.contains("feature")));
    assert!(rows.iter().any(|row| !row.contains("repo-feature") && row.contains("main")));
}

#[test]
fn skips_a_nested_worktree_without_its_own_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let repo = sample_repo(temp.path());
    let nested = repo.join(".worktrees/docs");
    git(&repo, &["worktree", "add", "-q", nested.to_str().unwrap(), "-b", "docs"]);
    fs::remove_file(nested.join("Cargo.toml")).unwrap();

    let text = report(&repo);

    let skipped = text.split("Skipped").nth(1).expect("a Skipped section");
    assert!(skipped.contains(".worktrees"), "skipped section was: {skipped}");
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
    assert!(stderr.contains("git failed"), "stderr was: {stderr}");
}
