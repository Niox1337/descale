#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Runs a command in `dir`, which must succeed, with the git settings of the host removed.
pub fn run(program: &str, dir: &Path, args: &[&str]) -> Output {
    let output = command(program, dir).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{program} {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

pub fn command(program: &str, dir: &Path) -> Command {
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

pub fn git(dir: &Path, args: &[&str]) {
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
pub fn sample_repo(root: &Path) -> PathBuf {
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

/// Creates a repository like `sample_repo` whose crate depends on a crate that lives next to
/// the repository, outside of every worktree.
pub fn repo_with_dependency(root: &Path) -> PathBuf {
    let dependency = root.join("dep");
    fs::create_dir_all(dependency.join("src")).unwrap();
    fs::write(
        dependency.join("Cargo.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(dependency.join("src/lib.rs"), "pub fn value() -> u32 { 7 }\n").unwrap();

    let repo = sample_repo(root);
    let manifest = fs::read_to_string(repo.join("Cargo.toml")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        format!("{manifest}\n[dependencies]\ndep = {{ path = \"../dep\" }}\n"),
    )
    .unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn answer() -> u32 { dep::value() + 35 }\n").unwrap();
    git(&repo, &["commit", "-q", "-a", "-m", "use the dependency"]);
    repo
}
