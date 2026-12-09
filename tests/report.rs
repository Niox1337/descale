use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn run(program: &str, dir: &Path, args: &[&str]) -> Output {
    let output = Command::new(program)
        .current_dir(dir)
        .args(args)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .env_remove("CARGO_BUILD_DIR")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{program} {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git(dir: &Path, args: &[&str]) {
    let mut full = vec!["-c", "user.name=test", "-c", "user.email=test@example.com"];
    full.extend_from_slice(args);
    run("git", dir, &full);
}

#[test]
fn reports_every_worktree_of_a_repository() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    fs::write(repo.join(".gitignore"), "target\n").unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    let feature = temp.path().join("repo-feature");
    git(&repo, &["worktree", "add", "-q", feature.to_str().unwrap(), "-b", "feature"]);
    run("cargo", &repo, &["build", "-q", "--offline"]);
    run("cargo", &feature, &["build", "-q", "--offline"]);

    let output = run(env!("CARGO_BIN_EXE_descale"), &feature, &["report"]);
    let text = String::from_utf8(output.stdout).unwrap();

    let first = text.lines().next().unwrap();
    assert!(first.contains(" in 2 worktrees, "), "unexpected headline: {first}");
    assert!(text.contains("repo-feature"));
    assert!(text.contains("feature"));
    assert!(text.contains("main"));
}

#[test]
fn fails_outside_a_git_repository() {
    let temp = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_descale"))
        .current_dir(temp.path())
        .env("GIT_CEILING_DIRECTORIES", temp.path().parent().unwrap())
        .arg("report")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("git failed"), "stderr was: {stderr}");
}
