mod common;

use std::fs;
use std::path::Path;

use common::{command, git, run, sample_repo};

fn descale(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(run(env!("CARGO_BIN_EXE_descale"), dir, args).stdout).unwrap()
}

/// Writes a package `dep` of `version` below a directory laid out like the registry cache,
/// so the dep-info files of its builds name the version the way registry crates do.
fn registry_like_dependency(root: &Path, version: &str) {
    let dir = root.join(format!("registry/src/local/dep-{version}"));
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"dep\"\nversion = \"{version}\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    fs::write(dir.join("src/lib.rs"), "pub fn value() -> u32 { 7 }\n").unwrap();
}

fn use_dependency(worktree: &Path, version: &str) {
    let manifest = "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    fs::write(
        worktree.join("Cargo.toml"),
        format!("{manifest}\n[dependencies]\ndep = {{ path = \"../registry/src/local/dep-{version}\" }}\n"),
    )
    .unwrap();
    fs::write(
        worktree.join("src/lib.rs"),
        "pub fn answer() -> u32 { dep::value() + 35 }\n",
    )
    .unwrap();
}

fn target_dir(worktree: &Path, name: &str) {
    fs::create_dir_all(worktree.join(".cargo")).unwrap();
    fs::write(
        worktree.join(".cargo/config.toml"),
        format!("[build]\ntarget-dir = \"../targets/{name}\"\n"),
    )
    .unwrap();
}

#[test]
fn sweeps_old_builds_and_keeps_every_worktree_fresh() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    registry_like_dependency(root, "0.1.0");
    registry_like_dependency(root, "0.2.0");
    let repo = sample_repo(root);
    let feature = root.join("repo-feature");
    let gone = root.join("repo-gone");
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
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            gone.to_str().unwrap(),
            "-b",
            "gone",
        ],
    );
    target_dir(&repo, "main");
    target_dir(&gone, "gone");
    for worktree in [&repo, &feature, &gone] {
        use_dependency(worktree, "0.1.0");
        run("cargo", worktree, &["build", "-q", "--offline"]);
    }
    for worktree in [&repo, &feature] {
        use_dependency(worktree, "0.2.0");
        run("cargo", worktree, &["build", "-q", "--offline"]);
    }
    fs::remove_dir_all(&gone).unwrap();

    let plan = descale(
        &repo,
        &["cache", "sweep", "--dry-run", "--json", "--max-age", "0"],
    );
    let plan: serde_json::Value = serde_json::from_str(&plan).unwrap();
    let items = |name: &str| -> Vec<serde_json::Value> {
        let category = plan["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap();
        category["items"].as_array().unwrap().clone()
    };
    let obsolete = items("obsolete_dependencies");
    assert_eq!(obsolete.len(), 2, "{plan:#}");
    assert!(
        obsolete
            .iter()
            .all(|item| item["crate"] == "dep" && item["version"] == "0.1.0")
    );
    let leftovers = items("removed_worktrees");
    assert_eq!(leftovers.len(), 1, "{plan:#}");
    assert!(leftovers[0]["path"].as_str().unwrap().ends_with("gone"));
    assert!(!items("incremental").is_empty());
    assert_eq!(plan["removed_bytes"], 0);
    assert!(root.join("targets/gone").is_dir());

    let refused = command(env!("CARGO_BIN_EXE_descale"), &repo)
        .args(["cache", "sweep"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--yes"));
    assert!(root.join("targets/gone").is_dir());

    let text = descale(&repo, &["cache", "sweep", "--yes", "--max-age", "0"]);
    assert!(text.starts_with("Sweep found "), "{text}");
    let removed = obsolete.len() + leftovers.len() + items("incremental").len();
    assert!(text.contains(&format!("Removed {removed} items")), "{text}");
    assert!(!root.join("targets/gone").exists());

    for worktree in [&repo, &feature] {
        let build = run("cargo", worktree, &["build", "-v", "--offline"]);
        let log = String::from_utf8_lossy(&build.stderr);
        assert!(log.contains("Fresh dep v0.2.0"), "{log}");
        assert!(!log.contains("Compiling"), "{log}");
    }
    let again = descale(&repo, &["cache", "sweep", "--yes"]);
    assert!(
        again.starts_with("Nothing to sweep in 2 worktrees"),
        "{again}"
    );
}

#[test]
fn keeps_optional_dependencies_moved_worktrees_and_checks_beside_a_docs_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    registry_like_dependency(root, "0.1.0");
    let repo = sample_repo(root);
    let manifest = "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    fs::write(
        repo.join("Cargo.toml"),
        format!("{manifest}\n[dependencies]\ndep = {{ path = \"../registry/src/local/dep-0.1.0\", optional = true }}\n"),
    )
    .unwrap();
    target_dir(&repo, "main");
    run(
        "cargo",
        &repo,
        &["build", "-q", "--offline", "--features", "dep"],
    );

    let moved = root.join("repo-moved");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            moved.to_str().unwrap(),
            "-b",
            "moved",
        ],
    );
    target_dir(&moved, "moved");
    run("cargo", &moved, &["build", "-q", "--offline"]);
    fs::rename(&moved, root.join("repo-moved-elsewhere")).unwrap();

    let docs = root.join("repo-docs");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            docs.to_str().unwrap(),
            "-b",
            "docs",
        ],
    );
    fs::remove_file(docs.join("Cargo.toml")).unwrap();

    let plan = descale(
        &repo,
        &["cache", "sweep", "--dry-run", "--json", "--max-age", "1"],
    );
    let plan: serde_json::Value = serde_json::from_str(&plan).unwrap();
    let category = |name: &str| {
        plan["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()
            .clone()
    };
    let obsolete = category("obsolete_dependencies");
    assert_eq!(obsolete["checked"], true, "{plan:#}");
    assert!(obsolete["items"].as_array().unwrap().is_empty(), "{plan:#}");
    let leftovers = category("removed_worktrees")["items"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(leftovers.len(), 1, "{plan:#}");
    assert_eq!(leftovers[0]["state"], "worktree_missing");
    assert_eq!(leftovers[0]["recently_used"], true);
    assert_eq!(leftovers[0]["selected"], false);
    let skipped = plan["skipped"].as_array().unwrap();
    assert!(
        skipped
            .iter()
            .any(|entry| entry["path"].as_str().unwrap().ends_with("repo-docs")),
        "{plan:#}"
    );

    let text = descale(&repo, &["cache", "sweep", "--yes", "--max-age", "1"]);
    assert!(text.contains("recently used, kept"), "{text}");
    assert!(root.join("targets/moved").is_dir());
}
