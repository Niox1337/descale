mod common;

use std::fs;
use std::path::Path;

use common::{command, run};

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn library(dir: &Path, name: &str, version: &str, dependency: Option<&str>) {
    let mut manifest = format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n");
    if let Some(path) = dependency {
        manifest.push_str(&format!("\n[dependencies]\nshared = {{ path = \"{path}\" }}\n"));
    }
    write(&dir.join("Cargo.toml"), &manifest);
    write(&dir.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n");
}

#[test]
fn reports_a_crate_that_two_members_use_in_different_versions() {
    let temp = tempfile::tempdir().unwrap();
    library(&temp.path().join("shared-1"), "shared", "1.0.0", None);
    library(&temp.path().join("shared-2"), "shared", "2.0.0", None);
    let workspace = temp.path().join("ws");
    write(
        &workspace.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    );
    library(&workspace.join("a"), "a", "0.1.0", Some("../../shared-1"));
    library(&workspace.join("b"), "b", "0.1.0", Some("../../shared-2"));
    run("cargo", &workspace, &["build", "-q", "--offline"]);
    let lock = fs::read(workspace.join("Cargo.lock")).unwrap();

    let output = run(env!("CARGO_BIN_EXE_descale"), &workspace, &["deps", "--json"]);
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["command"], "deps");
    let duplicates = document["duplicates"].as_array().unwrap();
    assert_eq!(duplicates.len(), 1, "{document:#}");
    assert_eq!(duplicates[0]["name"], "shared");
    let versions = duplicates[0]["versions"].as_array().unwrap();
    let listed: Vec<&str> = versions.iter().map(|v| v["version"].as_str().unwrap()).collect();
    assert_eq!(listed, ["1.0.0", "2.0.0"]);
    for version in versions {
        assert!(version["bytes"].as_u64().unwrap() > 0, "unmeasured version: {version:#}");
    }
    assert_eq!(versions[0]["fix"], "workspace");
    assert_eq!(versions[0]["raise_requirement_in"][0]["name"], "a");
    assert_eq!(duplicates[0]["unmatched_bytes"], 0);

    let strict = command(env!("CARGO_BIN_EXE_descale"), &workspace)
        .args(["deps", "--strict"])
        .output()
        .unwrap();
    assert_eq!(strict.status.code(), Some(2));
    let text = String::from_utf8(strict.stdout).unwrap();
    assert!(text.starts_with("1 crate compiled in several versions"), "{text}");
    assert!(text.contains("a -> shared 1.0.0"), "{text}");
    assert_eq!(fs::read(workspace.join("Cargo.lock")).unwrap(), lock);
}
