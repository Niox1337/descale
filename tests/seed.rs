mod common;

use std::process::Output;

use common::{
    git, repo_with_dependency, repo_with_git_dependency, repo_with_vendored_dependency, run,
    sample_repo,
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
    assert!(
        preview.contains("1 dependency build and 1 build of the packages of this worktree"),
        "{preview}"
    );
    assert!(!feature.join("target").exists());

    let seeded = descale(&feature, &["worktree", "seed", repo.to_str().unwrap()]);
    let seeded = String::from_utf8(seeded.stdout).unwrap();
    assert!(
        seeded.contains("1 dependency build and 1 build of the packages of this worktree"),
        "{seeded}"
    );
    assert!(seeded.contains("got its modification time"), "{seeded}");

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
    assert!(
        seeded.contains("2 builds of the packages of this worktree"),
        "{seeded}"
    );

    let build = run("cargo", &feature, &["build", "-v", "--offline"]);
    let log = String::from_utf8_lossy(&build.stderr);
    assert!(
        log.contains("Compiling foo"),
        "the changed vendored crate was not rebuilt:\n{log}"
    );
    let output = run("cargo", &feature, &["run", "-q", "--offline"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "value=2");
}

/// A workspace that keeps its path in what it compiles: the root package through code its
/// build script generates, a package below it through `env!`.
fn repo_that_embeds_its_path(root: &std::path::Path) -> std::path::PathBuf {
    let repo = root.join("repo");
    write(
        &repo,
        "Cargo.toml",
        "[workspace]\nmembers = [\"stamp\"]\n\n[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nstamp = { path = \"stamp\" }\n",
    );
    write(
        &repo,
        "build.rs",
        r##"fn main() {
    println!("cargo:rerun-if-changed=note.txt");
    let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    let code = format!(
        "pub const ROOT: &str = r\"{root}\";\npub const NOTE: &str = include_str!(r\"{root}/note.txt\");\n"
    );
    std::fs::write(format!("{out}/info.rs"), code).unwrap();
}
"##,
    );
    write(&repo, "note.txt", "note");
    write(
        &repo,
        "src/main.rs",
        "include!(concat!(env!(\"OUT_DIR\"), \"/info.rs\"));\nfn main() {\n    println!(\"{ROOT}|{NOTE}|{}\", stamp::DIR);\n}\n",
    );
    write(
        &repo,
        "stamp/Cargo.toml",
        "[package]\nname = \"stamp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &repo,
        "stamp/src/lib.rs",
        "pub const DIR: &str = env!(\"CARGO_MANIFEST_DIR\");\n",
    );
    write(&repo, ".gitignore", "target\n");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    repo
}

#[cfg(unix)]
#[test]
fn reuses_builds_that_embed_their_path_only_when_asked() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let repo = repo_that_embeds_its_path(&root);
    run("cargo", &repo, &["build", "-q", "--offline"]);
    let worktree = |name: &str| {
        let path = root.join(name);
        git(
            &repo,
            &["worktree", "add", "-q", path.to_str().unwrap(), "-b", name],
        );
        path
    };
    let seed = |dir: &std::path::Path, extra: &[&str]| {
        let mut args = vec!["worktree", "seed", repo.to_str().unwrap()];
        args.extend_from_slice(extra);
        String::from_utf8(descale(dir, &args).stdout).unwrap()
    };

    let careful = worktree("careful");
    let seeded = seed(&careful, &[]);
    assert!(seeded.contains("pass --reuse-embedded-paths"), "{seeded}");
    let build = run("cargo", &careful, &["build", "-v", "--offline"]);
    let log = String::from_utf8_lossy(&build.stderr);
    assert!(log.contains("Compiling stamp"), "{log}");

    let fast = worktree("fast");
    let seeded = seed(&fast, &["--reuse-embedded-paths"]);
    assert!(seeded.contains("Reused builds of app, stamp"), "{seeded}");
    let build = run("cargo", &fast, &["build", "-v", "--offline"]);
    let log = String::from_utf8_lossy(&build.stderr);
    assert!(!log.contains("Compiling"), "{log}");

    // A later compile reads the generated code, which has to name the new worktree.
    write(&repo, "note.txt", "changed in the source");
    let main = fast.join("src/main.rs");
    let code = std::fs::read_to_string(&main).unwrap();
    std::fs::write(&main, format!("{code}// edited\n")).unwrap();
    let output = run("cargo", &fast, &["run", "-q", "--offline"]);
    let output = String::from_utf8_lossy(&output.stdout);
    let expected = format!("{}|note|{}", fast.display(), repo.join("stamp").display());
    assert_eq!(output.trim(), expected);
}

/// Writes a file below `root`, creating its directory.
fn write(root: &std::path::Path, relative: &str, text: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn age(path: &std::path::Path) {
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    std::fs::File::open(path)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

#[cfg(unix)]
/// A workspace whose crates each read something from outside their own directory. The
/// `feature` branch changes all of those files.
fn repo_with_crates_that_read_outside_files(root: &std::path::Path) -> std::path::PathBuf {
    let repo = root.join("repo");
    write(
        &repo,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\", \"app\"]\nresolver = \"2\"\n",
    );
    for name in [
        "plain", "outside", "watcher", "linked", "manifest", "testuse",
    ] {
        write(
            &repo,
            &format!("crates/{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        );
    }
    write(
        &repo,
        "crates/plain/src/lib.rs",
        "pub const V: &str = \"plain\";\n",
    );
    write(
        &repo,
        "crates/outside/src/lib.rs",
        "pub const V: &str = include_str!(\"../../../docs/note.md\");\n",
    );
    write(
        &repo,
        "crates/watcher/Cargo.toml",
        "[package]\nname = \"watcher\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    );
    write(
        &repo,
        "crates/watcher/build.rs",
        "fn main() {\n    println!(\"cargo:rerun-if-changed=../../templates\");\n    let mut names: Vec<_> = std::fs::read_dir(\"../../templates\").unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();\n    names.sort();\n    println!(\"cargo:rustc-env=TEMPLATES={}\", names.join(\",\"));\n}\n",
    );
    write(
        &repo,
        "crates/watcher/src/lib.rs",
        "pub const V: &str = env!(\"TEMPLATES\");\n",
    );
    write(
        &repo,
        "crates/linked/src/lib.rs",
        "pub const V: &str = include_str!(\"data.txt\");\n",
    );
    write(
        &repo,
        "crates/testuse/src/lib.rs",
        "pub const V: &str = \"testuse\";\n#[cfg(test)]\nmod tests {\n    const ROOT: &str = env!(\"CARGO_MANIFEST_DIR\");\n}\n",
    );
    write(
        &repo,
        "crates/manifest/src/lib.rs",
        "pub const V: &str = env!(\"CARGO_MANIFEST_DIR\");\n",
    );
    write(&repo, "docs/note.md", "note one");
    write(&repo, "templates/a.txt", "a");
    write(&repo, "templates/b.txt", "b");
    write(&repo, "shared/data.txt", "data one");
    std::os::unix::fs::symlink(
        "../../../shared/data.txt",
        repo.join("crates/linked/src/data.txt"),
    )
    .unwrap();
    write(
        &repo,
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nplain = { path = \"../crates/plain\" }\noutside = { path = \"../crates/outside\" }\nwatcher = { path = \"../crates/watcher\" }\nlinked = { path = \"../crates/linked\" }\nmanifest = { path = \"../crates/manifest\" }\ntestuse = { path = \"../crates/testuse\" }\n",
    );
    write(
        &repo,
        "app/src/main.rs",
        "fn main() {\n    println!(\"{}|{}|{}|{}|{}|{}\", plain::V, outside::V, watcher::V, linked::V, manifest::V, testuse::V);\n}\n",
    );
    write(&repo, ".gitignore", "target\n");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    git(&repo, &["checkout", "-q", "-b", "feature"]);
    write(&repo, "docs/note.md", "note two");
    std::fs::remove_file(repo.join("templates/b.txt")).unwrap();
    write(&repo, "shared/data.txt", "data two");
    git(
        &repo,
        &["commit", "-q", "-a", "-m", "change what the crates read"],
    );
    git(&repo, &["checkout", "-q", "main"]);
    repo
}

#[cfg(unix)]
#[test]
fn rebuilds_crates_that_read_files_of_the_source_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repo_with_crates_that_read_outside_files(temp.path());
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
    // The edits of the new worktree are older than the build of the source, so only a
    // seed that looks at the contents can tell that the builds are out of date.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    run("cargo", &repo, &["build", "-q", "--offline"]);
    for name in ["docs/note.md", "templates", "shared/data.txt"] {
        age(&feature.join(name));
    }

    let seeded = descale(&feature, &["worktree", "seed", repo.to_str().unwrap()]);
    let seeded = String::from_utf8(seeded.stdout).unwrap();
    assert!(seeded.contains("Left out 3 packages"), "{seeded}");
    for name in ["outside", "linked", "manifest"] {
        assert!(seeded.contains(&format!("    {name} ")), "{seeded}");
    }

    let build = run("cargo", &feature, &["build", "-v", "--offline"]);
    let log = String::from_utf8_lossy(&build.stderr);
    for name in ["plain", "testuse"] {
        assert!(
            log.contains(&format!("Fresh {name}")),
            "{name} was rebuilt:\n{log}"
        );
    }
    for name in ["outside", "watcher", "linked", "manifest"] {
        assert!(
            log.contains(&format!("Compiling {name}")),
            "{name} was not rebuilt:\n{log}"
        );
    }
    let output = run("cargo", &feature, &["run", "-q", "--offline"]);
    let output = String::from_utf8_lossy(&output.stdout);
    let manifest = feature.canonicalize().unwrap().join("crates/manifest");
    assert_eq!(
        output.trim(),
        format!(
            "plain|note two|a.txt|data two|{}|testuse",
            manifest.display()
        )
    );
}

#[cfg(unix)]
#[test]
fn leaves_a_worktree_that_has_its_own_builds_alone() {
    let temp = tempfile::tempdir().unwrap();
    let repo = repo_with_crates_that_read_outside_files(temp.path());
    run("cargo", &repo, &["build", "-q", "--offline"]);
    let feature = temp.path().join("repo-feature");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            feature.to_str().unwrap(),
            "-b",
            "other",
            "main",
        ],
    );
    run("cargo", &feature, &["build", "-q", "--offline"]);
    let file = feature.join("crates/plain/src/lib.rs");
    let before = std::fs::metadata(&file).unwrap().modified().unwrap();

    let seeded = descale(&feature, &["worktree", "seed", repo.to_str().unwrap()]);
    let seeded = String::from_utf8(seeded.stdout).unwrap();

    assert!(seeded.contains("already has builds of them"), "{seeded}");
    assert_eq!(
        std::fs::metadata(&file).unwrap().modified().unwrap(),
        before
    );
    let build = run("cargo", &feature, &["build", "-v", "--offline"]);
    let log = String::from_utf8_lossy(&build.stderr);
    assert!(!log.contains("Compiling"), "{log}");
}

#[test]
fn refuses_while_cargo_builds_in_the_destination() {
    let temp = tempfile::tempdir().unwrap();
    let repo = sample_repo(temp.path());
    write(
        &repo,
        "build.rs",
        "fn main() {\n    println!(\"cargo:rerun-if-changed=build.rs\");\n    let dir = std::path::PathBuf::from(std::env::var(\"CARGO_MANIFEST_DIR\").unwrap());\n    if dir.join(\"slow\").exists() {\n        std::fs::write(dir.join(\"started\"), \"\").unwrap();\n        std::thread::sleep(std::time::Duration::from_secs(20));\n    }\n}\n",
    );
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "add a build script"]);
    run("cargo", &repo, &["build", "-q", "--offline"]);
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
    write(&feature, "slow", "");
    let mut building = common::command("cargo", &feature)
        .args(["build", "-q", "--offline"])
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let started = feature.join("started");
    for _ in 0..300 {
        if started.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        started.exists(),
        "the build in the destination never started"
    );

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_descale"))
        .current_dir(&feature)
        .args(["worktree", "seed", repo.to_str().unwrap()])
        .output()
        .unwrap();
    building.kill().unwrap();
    let _ = building.wait();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Cargo is using the build directory of the destination worktree"),
        "{stderr}"
    );
}

#[test]
fn explains_that_the_workspace_must_be_at_the_root_of_the_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    write(&repo, "rust/Cargo.toml", "[workspace]\n");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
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

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_descale"))
        .current_dir(feature.join("rust"))
        .args(["worktree", "seed", repo.to_str().unwrap()])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("has no Cargo.toml at its root"), "{stderr}");
}
