mod common;

use std::process::Output;

use common::{
    git, repo_with_dependency, repo_with_git_dependency, repo_with_vendored_dependency, run,
};

fn descale(dir: &std::path::Path, args: &[&str]) -> Output {
    run(env!("CARGO_BIN_EXE_descale"), dir, args)
}

#[test]
fn seeded_worktree_reuses_dependencies_and_identical_workspace_crates() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repo_with_git_dependency(temp.path());
    run("cargo", &repo, &["build", "-q"]);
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

    let preview = descale(
        &feature,
        &["worktree", "seed", repo.to_str().unwrap(), "--dry-run"],
    );
    let preview = String::from_utf8(preview.stdout).unwrap();
    assert!(preview.contains("Would seed"), "{preview}");
    assert!(preview.contains("2 dependency builds"), "{preview}");
    assert!(!feature.join("target").exists());

    let seeded = descale(&feature, &["worktree", "seed", repo.to_str().unwrap()]);
    let seeded = String::from_utf8(seeded.stdout).unwrap();
    assert!(seeded.contains("2 dependency builds"), "{seeded}");
    assert!(seeded.contains("Reused 1 of them"), "{seeded}");

    let build = run("cargo", &feature, &["build", "-v", "--offline"]);
    let log = String::from_utf8_lossy(&build.stderr);
    assert!(log.contains("Fresh dep"), "dependency was rebuilt:\n{log}");
    assert!(
        log.contains("Fresh sample") && !log.contains("Compiling"),
        "identical workspace crate was compiled:\n{log}"
    );

    let again = descale(&feature, &["worktree", "seed", repo.to_str().unwrap()]);
    let again = String::from_utf8(again.stdout).unwrap();
    assert!(again.contains("Nothing to clone"), "{again}");
}

#[test]
fn no_workspace_leaves_the_crates_of_the_worktree_to_cargo() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repo_with_git_dependency(temp.path());
    run("cargo", &repo, &["build", "-q"]);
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

    let seeded = descale(
        &feature,
        &["worktree", "seed", repo.to_str().unwrap(), "--no-workspace"],
    );
    let seeded = String::from_utf8(seeded.stdout).unwrap();
    assert!(seeded.contains("1 dependency build"), "{seeded}");
    assert!(seeded.contains("Left out 1 package"), "{seeded}");

    let build = run("cargo", &feature, &["build", "-v", "--offline"]);
    let log = String::from_utf8_lossy(&build.stderr);
    assert!(log.contains("Fresh dep"), "dependency was rebuilt:\n{log}");
    assert!(
        log.contains("Compiling sample"),
        "workspace crate was not compiled:\n{log}"
    );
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

#[test]
fn rebuilds_a_crate_of_the_worktree_whose_sources_differ() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repo_with_vendored_dependency(temp.path());
    let feature = temp.path().join("repo-feature");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            feature.to_str().unwrap(),
            "feature",
        ],
    );
    std::thread::sleep(std::time::Duration::from_millis(1500));
    run("cargo", &repo, &["build", "-q", "--offline"]);

    let seeded = descale(&feature, &["worktree", "seed", repo.to_str().unwrap()]);
    let seeded = String::from_utf8(seeded.stdout).unwrap();
    assert!(seeded.contains("Reused 2 of them"), "{seeded}");

    let build = run("cargo", &feature, &["build", "-v", "--offline"]);
    let log = String::from_utf8_lossy(&build.stderr);
    assert!(
        log.contains("Compiling foo"),
        "the changed vendored crate was not rebuilt:\n{log}"
    );
    let output = run("cargo", &feature, &["run", "-q", "--offline"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "value=2");
}
