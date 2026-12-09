mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::{command, git, run};

fn descale(dir: &Path, args: &[&str]) -> Output {
    command(env!("CARGO_BIN_EXE_descale"), dir)
        .args(args)
        .output()
        .unwrap()
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Creates a crate next to the repository, outside of the workspace.
fn local_crate(root: &Path, name: &str, manifest_tail: &str, lib: &str) {
    write(
        &root.join(name).join("Cargo.toml"),
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{manifest_tail}"
        ),
    );
    write(&root.join(name).join("src/lib.rs"), lib);
}

/// Creates a committed repository whose crate has `dependencies` and the library `lib`.
fn repo(root: &Path, dependencies: &str, lib: &str) -> PathBuf {
    let repo = root.join("repo");
    write(
        &repo.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{dependencies}"
        ),
    );
    write(&repo.join("src/lib.rs"), lib);
    write(&repo.join(".gitignore"), "target\n");
    run("cargo", &repo, &["generate-lockfile", "--offline"]);
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    repo
}

/// `kit` gates one module per feature behind a `full` preset. `gamma` also pulls in `extra`.
fn kit(root: &Path) {
    local_crate(root, "extra", "", "pub fn value() -> u32 { 3 }\n");
    local_crate(
        root,
        "kit",
        "\n[features]\nfull = [\"alpha\", \"beta\", \"gamma\"]\nalpha = []\nbeta = []\ngamma = [\"dep:extra\"]\n\n\
         [dependencies]\nextra = { path = \"../extra\", optional = true }\n",
        "#[cfg(feature = \"alpha\")]\npub mod alpha {\n    pub fn value() -> u32 { 1 }\n}\n\n\
         #[cfg(feature = \"beta\")]\npub mod beta {\n    pub fn value() -> u32 { 2 }\n}\n\n\
         #[cfg(feature = \"gamma\")]\npub mod gamma {\n    pub fn value() -> u32 { extra::value() }\n}\n",
    );
}

const KIT_LINE: &str = "kit = { path = \"../kit\", features = [\"full\"] } # trimmed by descale\n";

/// `lean` turns on its optional dependency `spare` by default without using it.
fn lean(root: &Path) {
    local_crate(root, "spare", "", "pub fn value() -> u32 { 4 }\n");
    local_crate(
        root,
        "lean",
        "\n[features]\ndefault = [\"spare\"]\n\n[dependencies]\nspare = { path = \"../spare\", optional = true }\n",
        "pub fn value() -> u32 { 5 }\n",
    );
}

#[test]
fn proposes_and_applies_a_smaller_feature_set() {
    let temp = tempfile::tempdir().unwrap();
    kit(temp.path());
    lean(temp.path());
    let repo = repo(
        temp.path(),
        &format!("# local toolkit\n{KIT_LINE}lean = {{ path = \"../lean\" }}\n"),
        "pub fn answer() -> u32 { kit::alpha::value() + lean::value() }\n",
    );
    let manifest = repo.join("Cargo.toml");
    let original = fs::read_to_string(&manifest).unwrap();

    let dry = descale(&repo, &["trim"]);
    assert!(dry.status.success());
    let text = String::from_utf8(dry.stdout).unwrap();
    assert!(
        text.starts_with("2 dependencies enable features nothing seems to use, trimming them would stop compiling 2 crates on "),
        "{text}"
    );
    assert!(text.contains("Cargo.toml:8 [dependencies]"), "{text}");
    assert!(
        text.contains(
            "proposed   kit = { path = \"../kit\", features = [\"alpha\"] } # trimmed by descale"
        ),
        "{text}"
    );
    assert!(
        text.contains("removes    beta, gamma (replaces full)"),
        "{text}"
    );
    assert!(text.contains("drops      1 crate: extra 0.1.0"), "{text}");
    assert!(text.contains("confidence high"), "{text}");
    assert!(
        text.contains("proposed   lean = { path = \"../lean\", default-features = false }"),
        "{text}"
    );
    assert!(
        text.contains("removes    spare (replaces default)"),
        "{text}"
    );
    assert!(text.contains("drops      1 crate: spare 0.1.0"), "{text}");
    assert_eq!(
        fs::read_to_string(&manifest).unwrap(),
        original,
        "a dry run writes nothing"
    );

    let strict = descale(&repo, &["trim", "--json", "--strict"]);
    assert_eq!(strict.status.code(), Some(2));
    let json: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
    assert_eq!(json["command"], "trim");
    assert_eq!(json["schema"], 1);
    let proposal = &json["proposals"][0];
    assert_eq!(
        proposal["proposed"]["features"],
        serde_json::json!(["alpha"])
    );
    assert_eq!(
        proposal["removed_features"],
        serde_json::json!(["beta", "gamma"])
    );
    assert_eq!(
        proposal["dropped_crates"],
        serde_json::json!(["extra 0.1.0"])
    );

    fs::write(&manifest, format!("{original}# uncommitted\n")).unwrap();
    let refused = descale(&repo, &["trim", "--fix"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("uncommitted changes"));
    fs::write(&manifest, &original).unwrap();

    let fixed = descale(&repo, &["trim", "--fix"]);
    let text = String::from_utf8_lossy(&fixed.stdout);
    assert!(
        fixed.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&fixed.stderr)
    );
    assert!(text.contains("applied"), "{text}");
    assert!(text.contains("Trimmed 2 of 2 dependencies"), "{text}");
    assert!(text.contains("removed    spare\n"), "{text}");
    assert!(text.contains("Cargo.toml | 4 ++--"), "{text}");
    let expected = original
        .replace("features = [\"full\"]", "features = [\"alpha\"]")
        .replace(
            "lean = { path = \"../lean\" }",
            "lean = { path = \"../lean\", default-features = false }",
        );
    assert_eq!(fs::read_to_string(&manifest).unwrap(), expected);
    run("cargo", &repo, &["check", "--offline", "-q"]);

    let again = descale(&repo, &["trim"]);
    assert!(String::from_utf8_lossy(&again.stdout).contains("No unused feature pulls in a crate"));
}

#[test]
fn rolls_back_a_proposal_that_breaks_the_build() {
    let temp = tempfile::tempdir().unwrap();
    local_crate(temp.path(), "extra", "", "pub fn value() -> u32 { 3 }\n");
    let hidden_lib = "#[cfg(feature = \"one\")]\npub mod one {\n    pub fn f() -> u32 { 1 }\n}\n\n\
                      #[cfg(feature = \"internal\")]\n#[allow(dead_code)]\nfn helper() {}\n";
    local_crate(
        temp.path(),
        "hidden",
        "\n[features]\nfull = [\"one\", \"internal\"]\none = []\ninternal = []\n",
        hidden_lib,
    );
    // The macro builds the path `hidden::one::f` from a fragment, which the analysis cannot see.
    let lib = "macro_rules! call {\n    ($module:ident) => { hidden::$module::f() };\n}\n\npub fn answer() -> u32 { call!(one) }\n";
    let repo = repo(
        temp.path(),
        "hidden = { path = \"../hidden\", features = [\"full\"] }\n",
        lib,
    );
    // `one` now pulls in `extra`, which the committed Cargo.lock does not know yet.
    local_crate(
        temp.path(),
        "hidden",
        "\n[features]\nfull = [\"one\", \"internal\"]\none = [\"dep:extra\"]\ninternal = []\n\n\
         [dependencies]\nextra = { path = \"../extra\", optional = true }\n",
        hidden_lib,
    );
    let manifest = fs::read(repo.join("Cargo.toml")).unwrap();
    let lock = fs::read(repo.join("Cargo.lock")).unwrap();

    let dry = descale(&repo, &["trim"]);
    let text = String::from_utf8_lossy(&dry.stdout);
    assert!(text.contains("features = [\"internal\"]"), "{text}");
    assert!(
        text.contains("keeps      internal (it only changes internal code)"),
        "{text}"
    );
    assert!(
        text.contains("confidence medium, the code names one without the crate path"),
        "{text}"
    );
    assert_eq!(
        fs::read(repo.join("Cargo.lock")).unwrap(),
        lock,
        "a dry run leaves even a stale lock file alone"
    );

    let held = descale(&repo, &["trim", "--fix"]);
    let text = String::from_utf8_lossy(&held.stdout);
    assert!(
        text.contains("Not applied, medium confidence: hidden"),
        "{text}"
    );
    assert_eq!(fs::read(repo.join("Cargo.toml")).unwrap(), manifest);

    let fixed = descale(&repo, &["trim", "--fix", "--apply-medium", "--json"]);
    assert!(
        fixed.status.success(),
        "{}",
        String::from_utf8_lossy(&fixed.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&fixed.stdout).unwrap();
    let outcome = &json["fix"]["outcomes"][0];
    assert_eq!(outcome["status"], "reverted");
    assert!(
        outcome["error"].as_str().unwrap().contains("cargo check"),
        "{outcome}"
    );
    assert_eq!(json["fix"]["changed_files"], serde_json::json!([]));
    assert_eq!(fs::read(repo.join("Cargo.toml")).unwrap(), manifest);
    assert_eq!(
        fs::read(repo.join("Cargo.lock")).unwrap(),
        lock,
        "the stale lock file is restored byte for byte"
    );
}

#[test]
fn refuses_to_edit_a_member_outside_the_workspace() {
    let temp = tempfile::tempdir().unwrap();
    lean(temp.path());
    local_crate(
        temp.path(),
        "outside",
        "workspace = \"../repo\"\n\n[dependencies]\nlean = { path = \"../lean\" }\n",
        "pub fn answer() -> u32 { lean::value() }\n",
    );
    let repo = temp.path().join("repo");
    write(
        &repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"../outside\"]\nresolver = \"2\"\n",
    );
    write(&repo.join(".gitignore"), "target\n");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);
    let manifest = temp.path().join("outside/Cargo.toml");
    let original = fs::read(&manifest).unwrap();

    let dry = descale(&repo, &["trim"]);
    assert!(String::from_utf8_lossy(&dry.stdout).contains("proposed   lean"));

    let fixed = descale(&repo, &["trim", "--fix", "--allow-dirty"]);
    assert!(!fixed.status.success());
    assert!(String::from_utf8_lossy(&fixed.stderr).contains("outside the workspace root"));
    assert_eq!(fs::read(&manifest).unwrap(), original);
}

#[test]
fn keeps_a_feature_that_re_exports_a_dependency_with_a_glob() {
    let temp = tempfile::tempdir().unwrap();
    local_crate(temp.path(), "extra", "", "pub fn value() -> u32 { 3 }\n");
    local_crate(
        temp.path(),
        "wrap",
        "\n[features]\ndefault = [\"macros\"]\nmacros = [\"dep:extra\"]\n\n\
         [dependencies]\nextra = { path = \"../extra\", optional = true }\n",
        "#[cfg(feature = \"macros\")]\npub use extra::*;\n",
    );
    let repo = repo(
        temp.path(),
        "wrap = { path = \"../wrap\" }\n",
        "pub fn answer() -> u32 { wrap::value() }\n",
    );
    let output = descale(&repo, &["trim", "--strict"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{text}");
    assert!(
        text.contains("No unused feature pulls in a crate"),
        "{text}"
    );
}
