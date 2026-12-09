mod common;

use std::path::Path;
use std::process::Output;

use common::{command, repo_with_dependency};

fn cargo_build(dir: &Path, rustflags: Option<&str>) {
    let mut build = command("cargo", dir);
    build
        .args(["build", "-q", "--offline"])
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_RUSTFLAGS");
    if let Some(flags) = rustflags {
        build.env("RUSTFLAGS", flags);
    }
    let output = build.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn descale(dir: &Path, args: &[&str]) -> Output {
    command(env!("CARGO_BIN_EXE_descale"), dir)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn names_rustflags_that_differ_between_two_builds() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repo_with_dependency(temp.path());

    cargo_build(&repo, None);
    let once = descale(&repo, &["cache", "why", "--strict"]);
    assert_eq!(once.status.code(), Some(0));
    let once = String::from_utf8(once.stdout).unwrap();
    assert!(
        once.starts_with("No package is compiled more than once in 1 worktree"),
        "{once}"
    );

    cargo_build(&repo, Some("--cfg descale_why"));
    let text = descale(&repo, &["cache", "why", "--strict"]);
    assert_eq!(text.status.code(), Some(2));
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(
        text.starts_with("2 packages are compiled more than once in 1 worktree"),
        "{text}"
    );
    assert!(text.contains("\n  dep  2 builds"), "{text}");
    assert!(text.contains("RUSTFLAGS: "), "{text}");
    assert!(text.contains("\"--cfg descale_why\""), "{text}");
    assert!(text.contains("RUSTFLAGS differ for "), "{text}");

    let json = descale(&repo, &["cache", "why", "--json", "--package", "dep"]);
    let document: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(document["command"], "cache why");
    let packages = document["worktrees"][0]["packages"].as_array().unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0]["name"], "dep");
    assert!(packages[0]["wasted_bytes"].as_u64().unwrap() > 0);
    let difference = &packages[0]["comparisons"][0]["differences"][0];
    assert_eq!(difference["field"], "rustflags");
    let values = [&difference["old"], &difference["new"]];
    assert!(
        values.contains(&&serde_json::json!(["--cfg", "descale_why"])),
        "{difference}"
    );
    assert!(values.contains(&&serde_json::json!([])), "{difference}");
}

#[test]
fn says_that_nothing_was_analyzed_without_a_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repo_with_dependency(temp.path());
    std::fs::remove_file(repo.join("Cargo.toml")).unwrap();
    let output = descale(&repo, &["cache", "why", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("nothing to analyze"), "{stderr}");
}
