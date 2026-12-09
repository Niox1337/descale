mod common;

use std::process::Output;

use common::{git, run, repo_with_dependency};

fn descale(dir: &std::path::Path, args: &[&str]) -> Output {
    run(env!("CARGO_BIN_EXE_descale"), dir, args)
}

#[test]
fn seeded_worktree_only_compiles_the_workspace_crate() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repo_with_dependency(temp.path());
    run("cargo", &repo, &["build", "-q", "--offline"]);
    let feature = temp.path().join("repo-feature");
    git(&repo, &["worktree", "add", "-q", feature.to_str().unwrap(), "-b", "feature"]);

    let preview = descale(&feature, &["worktree", "seed", repo.to_str().unwrap(), "--dry-run"]);
    let preview = String::from_utf8(preview.stdout).unwrap();
    assert!(preview.contains("Would seed"), "{preview}");
    assert!(preview.contains("1 dependency build"), "{preview}");
    assert!(!feature.join("target").exists());

    let seeded = descale(&feature, &["worktree", "seed", repo.to_str().unwrap()]);
    let seeded = String::from_utf8(seeded.stdout).unwrap();
    assert!(seeded.contains("1 dependency build"), "{seeded}");
    assert!(seeded.contains("Left out 1 workspace package"), "{seeded}");

    let build = run("cargo", &feature, &["build", "-v", "--offline"]);
    let log = String::from_utf8_lossy(&build.stderr);
    assert!(log.contains("Fresh dep"), "dependency was rebuilt:\n{log}");
    assert!(log.contains("Compiling sample"), "workspace crate was not compiled:\n{log}");

    let again = descale(&feature, &["worktree", "seed", repo.to_str().unwrap()]);
    let again = String::from_utf8(again.stdout).unwrap();
    assert!(again.contains("Nothing to clone"), "{again}");
}

#[test]
fn rejects_a_source_that_is_not_a_worktree_of_the_repository() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repo_with_dependency(temp.path());
    let stranger = temp.path().join("dep");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_descale"))
        .current_dir(&repo)
        .args(["worktree", "seed", stranger.to_str().unwrap()])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("not a worktree"), "{stderr}");
}
