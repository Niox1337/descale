mod common;

use std::fs;
use std::path::Path;

use common::{command, run};

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn library(dir: &Path, name: &str, version: &str, dependency: Option<&str>) {
    let mut manifest =
        format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n");
    if let Some(path) = dependency {
        manifest.push_str(&format!(
            "\n[dependencies]\nshared = {{ path = \"{path}\" }}\n"
        ));
    }
    write(&dir.join("Cargo.toml"), &manifest);
    write(&dir.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n");
}

/// Version 1 of `shared` is a path dependency outside the workspace with a build script,
/// version 2 is a workspace member. Both are measured, including the build script run.
#[test]
fn reports_a_crate_that_two_members_use_in_different_versions() {
    let temp = tempfile::tempdir().unwrap();
    library(&temp.path().join("shared-1"), "shared", "1.0.0", None);
    write(
        &temp.path().join("shared-1/build.rs"),
        "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    std::fs::write(format!(\"{out}/generated.bin\"), vec![7u8; 200_000]).unwrap();\n}\n",
    );
    let workspace = temp.path().join("ws");
    write(
        &workspace.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\", \"shared\"]\nresolver = \"2\"\n",
    );
    library(&workspace.join("shared"), "shared", "2.0.0", None);
    library(&workspace.join("a"), "a", "0.1.0", Some("../../shared-1"));
    library(&workspace.join("b"), "b", "0.1.0", Some("../shared"));
    run("cargo", &workspace, &["build", "-q", "--offline"]);
    let lock = fs::read(workspace.join("Cargo.lock")).unwrap();

    let output = run(
        env!("CARGO_BIN_EXE_descale"),
        &workspace,
        &["deps", "--json"],
    );
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["command"], "deps");
    let duplicates = document["duplicates"].as_array().unwrap();
    assert_eq!(duplicates.len(), 1, "{document:#}");
    assert_eq!(duplicates[0]["name"], "shared");
    let versions = duplicates[0]["versions"].as_array().unwrap();
    let listed: Vec<&str> = versions
        .iter()
        .map(|v| v["version"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["1.0.0", "2.0.0"]);
    for version in versions {
        assert!(
            version["bytes"].as_u64().unwrap() > 0,
            "unmeasured version: {version:#}"
        );
    }
    assert_eq!(versions[0]["fix"], "workspace");
    assert_eq!(versions[0]["path_dependency_of"][0]["name"], "a");
    assert_eq!(
        versions[0]["raise_requirement_in"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(duplicates[0]["unmatched_bytes"], 0);
    let script = &document["proc_macros_and_build_scripts"][0];
    assert_eq!(script["version"], "1.0.0", "{document:#}");
    assert!(
        script["bytes"].as_u64().unwrap() > 200_000,
        "build script run unmeasured: {script:#}"
    );

    let strict = command(env!("CARGO_BIN_EXE_descale"), &workspace)
        .args(["deps", "--strict"])
        .output()
        .unwrap();
    assert_eq!(strict.status.code(), Some(2));
    let text = String::from_utf8(strict.stdout).unwrap();
    assert!(
        text.starts_with("1 crate compiled in several versions"),
        "{text}"
    );
    assert!(text.contains("a -> shared 1.0.0"), "{text}");
    assert!(text.contains("path dependency of a"), "{text}");
    let profile = command(env!("CARGO_BIN_EXE_descale"), &workspace)
        .args(["deps", "--profile", "relase"])
        .output()
        .unwrap();
    assert_eq!(profile.status.code(), Some(1));
    let stderr = String::from_utf8(profile.stderr).unwrap();
    assert!(
        stderr.contains("`relase`") && stderr.contains("debug"),
        "{stderr}"
    );
    let target = command(env!("CARGO_BIN_EXE_descale"), &workspace)
        .args(["deps", "--target", "x86_64-unknown-linux-gnux"])
        .output()
        .unwrap();
    assert_eq!(target.status.code(), Some(1));
    let stderr = String::from_utf8(target.stderr).unwrap();
    assert!(stderr.contains("x86_64-unknown-linux-gnux"), "{stderr}");
    assert_eq!(fs::read(workspace.join("Cargo.lock")).unwrap(), lock);
}
