//! End-to-end tests for `[workspace.metadata.bimetal]` `features = "workspace"`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("canonical repo root")
}

fn bimetal_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_bimetal"))
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent directory");
    }
    fs::write(path, content).expect("write file");
}

fn run_bimetal(workspace: &Path, args: &[&str]) -> Output {
    Command::new(bimetal_bin())
        .current_dir(workspace)
        .args(args)
        .output()
        .expect("run bimetal")
}

fn assert_ok(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed (status {:?})\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn count_rlibs(deps_dir: &Path, crate_name: &str) -> usize {
    let prefix = format!("lib{crate_name}-");
    fs::read_dir(deps_dir)
        .unwrap_or_else(|error| panic!("read {}: {error}", deps_dir.display()))
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with(&prefix) && name.ends_with(".rlib")
        })
        .count()
}

fn find_discovery_deps_dir(target_dir: &Path) -> PathBuf {
    for entry in fs::read_dir(target_dir).expect("read target dir").flatten() {
        let candidate = entry.path().join("bimetal-discovery").join("deps");
        if candidate.is_dir() {
            return candidate;
        }
    }
    panic!(
        "no `<host>/bimetal-discovery/deps` directory found under {}",
        target_dir.display()
    );
}

fn find_link_manifests(target_dir: &Path, app_name: &str) -> Vec<(String, String)> {
    let bimetal_dir = target_dir.join("bimetal");
    let mut found = Vec::new();
    for entry in fs::read_dir(&bimetal_dir)
        .expect("read target/bimetal")
        .flatten()
    {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("link-") {
            continue;
        }
        for app_dir in fs::read_dir(entry.path()).expect("read link dir").flatten() {
            if !app_dir.path().is_dir() || app_dir.file_name() == "unify" {
                continue;
            }
            let candidates = [
                ("base", app_dir.path().join("Cargo.toml")),
                (
                    "discovery",
                    app_dir.path().join("discovery").join("Cargo.toml"),
                ),
                ("wasm", app_dir.path().join("wasm").join("Cargo.toml")),
                ("node", app_dir.path().join("node").join("Cargo.toml")),
                ("python", app_dir.path().join("python").join("Cargo.toml")),
            ];
            for (kind, manifest_path) in candidates {
                if !manifest_path.is_file() {
                    continue;
                }
                let content = fs::read_to_string(&manifest_path).expect("read link Cargo.toml");
                if content.contains(&format!(
                    "bimetal_application_0 = {{ package = \"{app_name}\""
                )) {
                    found.push((kind.to_owned(), content));
                }
            }
        }
    }
    found
}

fn workspace_manifest(features_setting: Option<&str>) -> String {
    let mut manifest = String::from(
        "[workspace]\nresolver = \"3\"\nmembers = [\n    \"shared\",\n    \"extra_only\",\n    \"native_only\",\n    \"app-a\",\n    \"app-b\",\n    \"app-native\",\n]\n",
    );
    if let Some(setting) = features_setting {
        manifest.push_str(&format!(
            "\n[workspace.metadata.bimetal]\nfeatures = \"{setting}\"\n"
        ));
    }
    manifest
}

fn minimal_package_json(name: &str) -> String {
    format!(
        "{{\n  \"name\": \"{name}\",\n  \"version\": \"0.1.0\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"exports\": {{\n    \".\": {{\n      \"types\": \"./{name}/index.d.ts\",\n      \"default\": \"./{name}/index.js\"\n    }}\n  }},\n  \"files\": [\"{name}\"]\n}}\n"
    )
}

fn setup_workspace(features_setting: Option<&str>) -> tempfile::TempDir {
    let repo = repo_root();
    let runtime = serde_json::to_string(&repo.join("packages/runtime").to_string_lossy())
        .expect("quote runtime path");
    let temp = tempfile::tempdir().expect("create tempdir");
    let root = temp.path();

    write_file(
        &root.join("Cargo.toml"),
        &workspace_manifest(features_setting),
    );
    fs::copy(
        repo.join("apps/examples/billing/Cargo.lock"),
        root.join("Cargo.lock"),
    )
    .expect("seed Cargo.lock");

    write_file(
        &root.join("shared/Cargo.toml"),
        "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[features]\nextra = []\nnative_only = []\n",
    );
    write_file(
        &root.join("shared/src/lib.rs"),
        "pub fn summary() -> &'static str {\n    if cfg!(feature = \"extra\") && cfg!(feature = \"native_only\") {\n        \"both\"\n    } else if cfg!(feature = \"extra\") {\n        \"extra\"\n    } else if cfg!(feature = \"native_only\") {\n        \"native_only\"\n    } else {\n        \"none\"\n    }\n}\n",
    );

    write_file(
        &root.join("extra_only/Cargo.toml"),
        "[package]\nname = \"extra_only\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nmemchr = \"2\"\nshared = { path = \"../shared\", features = [\"extra\"] }\n",
    );
    write_file(
        &root.join("extra_only/src/lib.rs"),
        "pub fn label() -> &'static str {\n    let _ = memchr::memchr(b'a', b\"abc\");\n    shared::summary()\n}\n",
    );

    write_file(
        &root.join("native_only/Cargo.toml"),
        "[package]\nname = \"native_only\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nshared = { path = \"../shared\", features = [\"native_only\"] }\n",
    );
    write_file(
        &root.join("native_only/src/lib.rs"),
        "pub fn label() -> &'static str {\n    shared::summary()\n}\n",
    );

    write_file(
        &root.join("app-a/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\nshared = {{ path = \"../shared\" }}\n"
        ),
    );
    write_file(&root.join("app-a/bimetal.toml"), "[typescript]\n");
    write_file(
        &root.join("app-a/typescript/package.json"),
        &minimal_package_json("app-a"),
    );
    write_file(
        &root.join("app-a/src/lib.rs"),
        "#[bimetal::export]\npub fn status() -> String {\n    shared::summary().to_owned()\n}\n",
    );

    write_file(
        &root.join("app-b/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\nshared = {{ path = \"../shared\" }}\nextra_only = {{ path = \"../extra_only\" }}\n"
        ),
    );
    write_file(&root.join("app-b/bimetal.toml"), "[typescript]\n");
    write_file(
        &root.join("app-b/typescript/package.json"),
        &minimal_package_json("app-b"),
    );
    write_file(
        &root.join("app-b/src/lib.rs"),
        "#[bimetal::export]\npub fn status() -> String {\n    extra_only::label().to_owned()\n}\n",
    );

    write_file(
        &root.join("app-native/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-native\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\nshared = {{ path = \"../shared\" }}\nnative_only = {{ path = \"../native_only\" }}\n"
        ),
    );
    write_file(
        &root.join("app-native/bimetal.toml"),
        "[typescript]\nbackend = \"node\"\n",
    );
    write_file(
        &root.join("app-native/typescript/package.json"),
        &minimal_package_json("app-native"),
    );
    write_file(
        &root.join("app-native/src/lib.rs"),
        "#[bimetal::export]\npub fn status() -> String {\n    native_only::label().to_owned()\n}\n",
    );

    temp
}

#[test]
fn workspace_features_unify_shared_crates_and_isolate_wasm_from_native() {
    let temp = setup_workspace(Some("workspace"));
    let root = temp.path();
    let target = root.join("target");

    for app in ["app-a", "app-b", "app-native"] {
        let output = run_bimetal(root, &["build", "--config", app]);
        assert_ok(&output, &format!("bimetal build {app}"));
    }

    // `shared`, `memchr`, and `bimetal` each compile once across all three
    // apps' discovery builds and once across the two Wasm apps.
    let discovery_deps = find_discovery_deps_dir(&target);
    for crate_name in ["shared", "memchr", "bimetal"] {
        assert_eq!(
            count_rlibs(&discovery_deps, crate_name),
            1,
            "expected one `{crate_name}` rlib in discovery deps"
        );
    }
    let wasm_deps = target
        .join("bimetal")
        .join("wasm-2")
        .join("wasm32-unknown-unknown")
        .join("release")
        .join("deps");
    for crate_name in ["shared", "memchr", "bimetal"] {
        assert_eq!(
            count_rlibs(&wasm_deps, crate_name),
            1,
            "expected one `{crate_name}` rlib in wasm deps"
        );
    }

    // `app-a` unifies both features in discovery, only `extra` in Wasm, and
    // never pulls `extra_only` or `native_only` into either manifest.
    let app_a_manifests = find_link_manifests(&target, "app-a");
    let discovery_manifest = app_a_manifests
        .iter()
        .find(|(kind, _)| kind == "discovery")
        .map(|(_, content)| content.as_str())
        .expect("app-a discovery manifest");
    assert!(
        discovery_manifest.contains("package = \"shared\"")
            && discovery_manifest.contains("\"extra\"")
            && discovery_manifest.contains("\"native_only\"")
            && discovery_manifest.contains("package = \"memchr\""),
        "discovery manifest should unify shared and memchr:\n{discovery_manifest}"
    );
    assert!(
        !discovery_manifest.contains("package = \"extra_only\"")
            && !discovery_manifest.contains("package = \"native_only\""),
        "discovery manifest must not pull unrelated sibling crates:\n{discovery_manifest}"
    );

    let wasm_manifest = app_a_manifests
        .iter()
        .find(|(kind, _)| kind == "wasm")
        .map(|(_, content)| content.as_str())
        .expect("app-a wasm manifest");
    assert!(
        wasm_manifest.contains("package = \"shared\"")
            && wasm_manifest.contains("\"extra\"")
            && wasm_manifest.contains("package = \"memchr\""),
        "wasm manifest should unify shared/extra and memchr:\n{wasm_manifest}"
    );
    assert!(
        !wasm_manifest.contains("\"native_only\"")
            && !wasm_manifest.contains("package = \"extra_only\""),
        "wasm manifest must not leak native_only features or sibling crates:\n{wasm_manifest}"
    );

    // Reproducibility check passes byte-for-byte on every app.
    for app in ["app-a", "app-b", "app-native"] {
        let output = run_bimetal(root, &["check", "--rebuild", "--config", app]);
        assert_ok(&output, &format!("bimetal check --rebuild {app}"));
    }

    // Editing `app-b`'s Rust implementation leaves `app-a` up-to-date.
    write_file(
        &root.join("app-b/src/lib.rs"),
        "// unrelated edit\n#[bimetal::export]\npub fn status() -> String {\n    extra_only::label().to_owned()\n}\n",
    );
    let check_a = run_bimetal(root, &["check", "--config", "app-a"]);
    assert_ok(&check_a, "app-a check after sibling src edit");

    // Removing `extra_only` from `app-b` changes `app-a`'s unified Wasm
    // features on `shared` and `memchr`, so `bimetal check` catches the drift.
    let runtime = serde_json::to_string(&repo_root().join("packages/runtime").to_string_lossy())
        .expect("quote runtime path");
    write_file(
        &root.join("app-b/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\nshared = {{ path = \"../shared\" }}\n"
        ),
    );
    write_file(
        &root.join("app-b/src/lib.rs"),
        "#[bimetal::export]\npub fn status() -> String {\n    shared::summary().to_owned()\n}\n",
    );
    let drift = run_bimetal(root, &["check", "--config", "app-a"]);
    assert!(
        !drift.status.success(),
        "app-a check should fail after sibling Wasm feature change"
    );

    // Rebuilding `app-a` succeeds and drops the removed `extra` feature from Wasm.
    let rebuild_a = run_bimetal(root, &["build", "--config", "app-a"]);
    assert_ok(&rebuild_a, "rebuild app-a after feature removal");

    // Restore `extra_only` on `app-b` and switch to default `features = "application"`:
    // `app-a` and `app-b` now compile `shared`, `memchr`, and `bimetal` separately for Wasm.
    write_file(
        &root.join("Cargo.toml"),
        &workspace_manifest(Some("application")),
    );
    write_file(
        &root.join("app-b/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\nshared = {{ path = \"../shared\" }}\nextra_only = {{ path = \"../extra_only\" }}\n"
        ),
    );
    write_file(
        &root.join("app-b/src/lib.rs"),
        "#[bimetal::export]\npub fn status() -> String {\n    extra_only::label().to_owned()\n}\n",
    );
    fs::remove_dir_all(&wasm_deps).expect("clear wasm deps");
    for app in ["app-a", "app-b"] {
        let output = run_bimetal(root, &["build", "--force", "--config", app]);
        assert_ok(
            &output,
            &format!("bimetal build --force {app} (application mode)"),
        );
    }
    for crate_name in ["shared", "memchr", "bimetal"] {
        assert_eq!(
            count_rlibs(&wasm_deps, crate_name),
            2,
            "expected two separate `{crate_name}` rlibs in application mode"
        );
    }

    // Invalid `[workspace.metadata.bimetal]` reports the workspace Cargo.toml.
    write_file(&root.join("Cargo.toml"), &workspace_manifest(Some("bogus")));
    let invalid = run_bimetal(root, &["check", "--config", "app-a"]);
    assert!(!invalid.status.success());
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(
        stderr.contains("Cargo.toml") && stderr.contains("unknown variant `bogus`"),
        "unexpected error for invalid workspace metadata:\n{stderr}"
    );
}
