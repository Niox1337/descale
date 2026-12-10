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
    let dir = root.join(format!("registry/src/local-0123456789abcdef/dep-{version}"));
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
        format!("{manifest}\n[dependencies]\ndep = {{ path = \"../registry/src/local-0123456789abcdef/dep-{version}\" }}\n"),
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
fn keeps_optional_dependencies_and_recently_used_builds_and_checks_beside_a_docs_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    registry_like_dependency(root, "0.1.0");
    let repo = sample_repo(root);
    let manifest = "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    fs::write(
        repo.join("Cargo.toml"),
        format!("{manifest}\n[dependencies]\ndep = {{ path = \"../registry/src/local-0123456789abcdef/dep-0.1.0\", optional = true }}\n"),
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
    fs::remove_dir_all(&moved).unwrap();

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

/// Points the builds of `worktree` at one build directory, like a global `CARGO_TARGET_DIR`.
fn shared_target(worktree: &Path, target: &Path) {
    fs::create_dir_all(worktree.join(".cargo")).unwrap();
    fs::write(
        worktree.join(".cargo/config.toml"),
        format!("[build]\ntarget-dir = {:?}\n", target.display().to_string()),
    )
    .unwrap();
}

/// Counts the files below `dir` whose name `matches`, in whichever layout Cargo uses.
fn count_files(dir: &Path, matches: &dyn Fn(&str) -> bool) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                count_files(&path, matches)
            } else {
                usize::from(matches(&entry.file_name().to_string_lossy()))
            }
        })
        .sum()
}

fn dry_run(repo: &Path) -> serde_json::Value {
    let plan = descale(
        repo,
        &["cache", "sweep", "--dry-run", "--json", "--max-age", "0"],
    );
    serde_json::from_str(&plan).unwrap()
}

fn category_items(plan: &serde_json::Value, name: &str) -> Vec<serde_json::Value> {
    plan["categories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap()["items"]
        .as_array()
        .unwrap()
        .clone()
}

fn obsolete_versions(plan: &serde_json::Value) -> Vec<String> {
    category_items(plan, "obsolete_dependencies")
        .iter()
        .map(|item| item["version"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn keeps_the_builds_of_a_clone_that_shares_the_build_directory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    registry_like_dependency(root, "0.1.0");
    registry_like_dependency(root, "0.2.0");
    let repo = sample_repo(root);
    let shared = root.join("shared-target");
    shared_target(&repo, &shared);
    use_dependency(&repo, "0.1.0");
    git(&repo, &["commit", "-q", "-a", "-m", "use dep 0.1.0"]);
    let clone = root.join("clone");
    git(
        root,
        &[
            "clone",
            "-q",
            repo.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    shared_target(&clone, &shared);
    run("cargo", &clone, &["build", "-q", "--offline"]);
    // The repository builds last, so its final artifacts are the only ones left to look at.
    use_dependency(&repo, "0.2.0");
    run("cargo", &repo, &["build", "-q", "--offline"]);

    let plan = dry_run(&repo);
    assert_eq!(plan["categories"].as_array().unwrap().len(), 3, "{plan:#}");
    assert!(obsolete_versions(&plan).is_empty(), "{plan:#}");

    // Once the clone moves on, the old build is stale.
    use_dependency(&clone, "0.2.0");
    run("cargo", &clone, &["build", "-q", "--offline"]);
    let plan = dry_run(&repo);
    assert!(
        obsolete_versions(&plan)
            .iter()
            .all(|version| version == "0.1.0"),
        "{plan:#}"
    );
    assert!(!obsolete_versions(&plan).is_empty(), "{plan:#}");
}

#[test]
fn keeps_the_builds_of_a_nested_workspace_that_shares_the_build_directory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    registry_like_dependency(root, "0.1.0");
    registry_like_dependency(root, "0.2.0");
    let repo = sample_repo(root);
    shared_target(&repo, &root.join("shared-target"));
    use_dependency(&repo, "0.2.0");
    let tool = repo.join("tools/gen");
    fs::create_dir_all(tool.join("src")).unwrap();
    fs::write(
        tool.join("Cargo.toml"),
        "[package]\nname = \"gen\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n\n\
         [dependencies]\ndep = { path = \"../../../registry/src/local-0123456789abcdef/dep-0.1.0\" }\n",
    )
    .unwrap();
    fs::write(
        tool.join("src/lib.rs"),
        "pub fn value() -> u32 { dep::value() }\n",
    )
    .unwrap();
    // Only the dependency of the tool stays behind, nothing names the tool or its sources.
    run("cargo", &tool, &["check", "-q", "--offline"]);
    run("cargo", &tool, &["clean", "-q", "-p", "gen"]);
    run("cargo", &repo, &["build", "-q", "--offline"]);

    let plan = dry_run(&repo);
    assert!(obsolete_versions(&plan).is_empty(), "{plan:#}");
}

#[test]
fn keeps_everything_of_a_worktree_that_was_moved_with_mv() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    registry_like_dependency(root, "0.1.0");
    registry_like_dependency(root, "0.2.0");
    let repo = sample_repo(root);
    let shared = root.join("targets/shared");
    shared_target(&repo, &shared);
    use_dependency(&repo, "0.2.0");
    run("cargo", &repo, &["build", "-q", "--offline"]);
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
    shared_target(&feature, &shared);
    use_dependency(&feature, "0.1.0");
    run("cargo", &feature, &["build", "-q", "--offline"]);
    let separate = root.join("repo-separate");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            separate.to_str().unwrap(),
            "-b",
            "separate",
        ],
    );
    target_dir(&separate, "separate");
    run("cargo", &separate, &["build", "-q", "--offline"]);

    let elsewhere = root.join("moved/deeper");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::rename(&feature, elsewhere.join("repo-feature")).unwrap();
    fs::rename(&separate, root.join("moved/repo-separate")).unwrap();

    let plan = dry_run(&repo);
    assert!(obsolete_versions(&plan).is_empty(), "{plan:#}");
    assert!(
        category_items(&plan, "removed_worktrees").is_empty(),
        "{plan:#}"
    );
    let skipped = plan["skipped"].to_string();
    assert!(skipped.contains("git worktree repair"), "{plan:#}");

    descale(&repo, &["cache", "sweep", "--yes", "--max-age", "0"]);
    assert!(root.join("targets/separate").is_dir());
    let builds = count_files(&root.join("targets/shared"), &|name| {
        name.starts_with("libdep-") && name.ends_with(".rlib")
    });
    assert_eq!(builds, 2, "both builds of dep must stay");
}

#[test]
fn strict_fails_only_for_what_a_sweep_would_remove() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let repo = sample_repo(root);
    target_dir(&repo, "main");
    let gone = root.join("repo-gone");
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
    target_dir(&gone, "gone");
    run("cargo", &repo, &["build", "-q", "--offline"]);
    run("cargo", &gone, &["build", "-q", "--offline"]);
    fs::remove_dir_all(&gone).unwrap();
    let status = |args: &[&str]| {
        let mut full = vec!["cache", "sweep", "--dry-run", "--strict"];
        full.extend_from_slice(args);
        command(env!("CARGO_BIN_EXE_descale"), &repo)
            .args(full)
            .output()
            .unwrap()
            .status
            .code()
    };

    // The leftover was used a moment ago, so it is kept and no finding.
    assert_eq!(status(&["--max-age", "1"]), Some(0));
    assert_eq!(status(&["--max-age", "0"]), Some(2));
}
