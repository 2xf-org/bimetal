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
            "\n[workspace.metadata.bimetal]\nfeatures = \"{setting}\"\napplications = [\"app-a\", \"app-b\", \"app-native\"]\nwasm = [\"app-a\", \"app-b\"]\n"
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

    // Removing sibling bimetal.toml files and stubbing sibling sources (as in a
    // partial Docker build stage) must keep the same fingerprint and Wasm manifest.
    let saved_app_b_config =
        fs::read_to_string(root.join("app-b/bimetal.toml")).expect("read app-b/bimetal.toml");
    let saved_app_native_config = fs::read_to_string(root.join("app-native/bimetal.toml"))
        .expect("read app-native/bimetal.toml");
    fs::remove_file(root.join("app-b/bimetal.toml")).expect("remove app-b/bimetal.toml");
    fs::remove_file(root.join("app-native/bimetal.toml")).expect("remove app-native/bimetal.toml");
    write_file(&root.join("app-b/src/lib.rs"), "");
    write_file(&root.join("app-native/src/lib.rs"), "");

    let partial_target = tempfile::tempdir().expect("create fresh partial target");
    let partial_check = Command::new(bimetal_bin())
        .current_dir(root)
        .env("CARGO_TARGET_DIR", partial_target.path())
        .args(["check", "--config", "app-a"])
        .output()
        .expect("run bimetal check in partial checkout");
    assert_ok(&partial_check, "bimetal check app-a in partial checkout");

    let partial_rebuild = Command::new(bimetal_bin())
        .current_dir(root)
        .env("CARGO_TARGET_DIR", partial_target.path())
        .args(["check", "--rebuild", "--config", "app-a"])
        .output()
        .expect("run bimetal check --rebuild in partial checkout");
    assert_ok(
        &partial_rebuild,
        "bimetal check --rebuild app-a in partial checkout",
    );
    let partial_manifests = find_link_manifests(partial_target.path(), "app-a");
    let partial_wasm = partial_manifests
        .iter()
        .find(|(kind, _)| kind == "wasm")
        .map(|(_, content)| content.as_str())
        .expect("partial-checkout app-a wasm manifest");
    assert!(
        partial_wasm.contains("package = \"shared\"")
            && partial_wasm.contains("\"extra\"")
            && partial_wasm.contains("package = \"memchr\""),
        "partial checkout must produce identical unified Wasm manifest:\n{partial_wasm}"
    );

    write_file(&root.join("app-b/bimetal.toml"), &saved_app_b_config);
    write_file(
        &root.join("app-native/bimetal.toml"),
        &saved_app_native_config,
    );
    write_file(
        &root.join("app-b/src/lib.rs"),
        "#[bimetal::export]\npub fn status() -> String {\n    extra_only::label().to_owned()\n}\n",
    );
    write_file(
        &root.join("app-native/src/lib.rs"),
        "#[bimetal::export]\npub fn status() -> String {\n    native_only::label().to_owned()\n}\n",
    );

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

    // `features = "workspace"` requires explicit `applications` and consistent `wasm` declarations.
    let members_header = "[workspace]\nresolver = \"3\"\nmembers = [\n    \"shared\",\n    \"extra_only\",\n    \"native_only\",\n    \"app-a\",\n    \"app-b\",\n    \"app-native\",\n]\n";
    write_file(
        &root.join("Cargo.toml"),
        &format!("{members_header}\n[workspace.metadata.bimetal]\nfeatures = \"workspace\"\n"),
    );
    let missing_apps = run_bimetal(root, &["check", "--config", "app-a"]);
    assert!(!missing_apps.status.success());
    let stderr = String::from_utf8_lossy(&missing_apps.stderr);
    assert!(
        stderr.contains("Cargo.toml") && stderr.contains("without `applications`"),
        "unexpected error for missing applications:\n{stderr}"
    );

    write_file(
        &root.join("Cargo.toml"),
        &format!(
            "{members_header}\n[workspace.metadata.bimetal]\nfeatures = \"workspace\"\napplications = [\"app-a\", \"app-b\", \"app-native\"]\nwasm = [\"app-b\"]\n"
        ),
    );
    let missing_wasm = run_bimetal(root, &["check", "--config", "app-a"]);
    assert!(!missing_wasm.status.success());
    let stderr = String::from_utf8_lossy(&missing_wasm.stderr);
    assert!(
        stderr.contains("app-a")
            && stderr.contains("must also be listed in `[workspace.metadata.bimetal].wasm`"),
        "unexpected error for Wasm app missing from wasm list:\n{stderr}"
    );

    write_file(
        &root.join("Cargo.toml"),
        &format!(
            "{members_header}\n[workspace.metadata.bimetal]\nfeatures = \"workspace\"\napplications = [\"app-b\", \"app-native\"]\nwasm = [\"app-b\"]\n"
        ),
    );
    let unlisted_app = run_bimetal(root, &["check", "--config", "app-a"]);
    assert!(!unlisted_app.status.success());
    let stderr = String::from_utf8_lossy(&unlisted_app.stderr);
    assert!(
        stderr.contains("app-a")
            && stderr.contains("not listed in `[workspace.metadata.bimetal].applications`"),
        "unexpected error for unlisted application:\n{stderr}"
    );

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

#[cfg(unix)]
fn find_unify_dir(target_dir: &Path) -> PathBuf {
    let bimetal_dir = target_dir.join("bimetal");
    for entry in fs::read_dir(&bimetal_dir)
        .expect("read target/bimetal")
        .flatten()
    {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("link-") {
            continue;
        }
        let unify = entry.path().join("unify");
        if unify.is_dir() {
            return unify;
        }
    }
    panic!(
        "no `target/bimetal/link-*/unify` directory found under {}",
        target_dir.display()
    );
}

#[cfg(unix)]
fn real_rustc_host() -> (String, String) {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let output = Command::new(&rustc)
        .arg("-vV")
        .output()
        .expect("run rustc -vV");
    assert_ok(&output, "rustc -vV");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let host = stdout
        .lines()
        .find_map(|line| line.strip_prefix("host:"))
        .map(str::trim)
        .expect("host line in rustc -vV")
        .to_owned();
    (rustc, host)
}

#[cfg(unix)]
fn write_fake_host_rustc(dir: &Path, real_rustc: &str, fake_host: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let cfg_awk = if fake_host.contains("apple-darwin") {
        r#"/^target_arch=/ { print "target_arch=\"aarch64\""; next }
/^target_os=/ { print "target_os=\"macos\""; next }
/^target_vendor=/ { print "target_vendor=\"apple\""; next }
/^target_env=/ { next }
{ print }"#
    } else {
        r#"/^target_arch=/ { print "target_arch=\"x86_64\""; next }
/^target_os=/ { print "target_os=\"linux\""; print "target_env=\"gnu\""; next }
/^target_vendor=/ { print "target_vendor=\"unknown\""; next }
/^target_env=/ { next }
{ print }"#
    };
    let script = format!(
        r#"#!/bin/sh
REAL_RUSTC="{real_rustc}"
has_target=0
for arg in "$@"; do
    case "$arg" in
        --target|--target=*) has_target=1 ;;
    esac
done
if [ "$1" = "-vV" ]; then
    "$REAL_RUSTC" -vV | awk '{{ sub(/^host: .*/, "host: {fake_host}"); print }}'
    exit $?
fi
if [ "$has_target" = "0" ]; then
    for arg in "$@"; do
        case "$arg" in
            --print=cfg|cfg)
                "$REAL_RUSTC" "$@" | awk '{cfg_awk}'
                exit $?
                ;;
        esac
    done
fi
exec "$REAL_RUSTC" "$@"
"#
    );
    let path = dir.join("fake-rustc.sh");
    write_file(&path, &script);
    let mut permissions = fs::metadata(&path).expect("stat wrapper").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).expect("chmod wrapper");
    path
}

#[cfg(unix)]
#[test]
fn source_fingerprint_is_host_independent_and_wasm_cache_keys_include_host() {
    let (real_rustc, real_host) = real_rustc_host();
    let (fake_host, real_build_crate, fake_build_crate, real_local_feat, fake_local_feat) =
        if real_host.contains("apple-darwin") {
            (
                "x86_64-unknown-linux-gnu",
                "host_macos",
                "host_linux",
                "macos_only",
                "linux_only",
            )
        } else {
            (
                "aarch64-apple-darwin",
                "host_linux",
                "host_macos",
                "linux_only",
                "macos_only",
            )
        };

    let repo = repo_root();
    let runtime = serde_json::to_string(&repo.join("packages/runtime").to_string_lossy())
        .expect("quote runtime path");
    let temp = tempfile::tempdir().expect("create tempdir");
    let root = temp.path();

    write_file(
        &root.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\n    \"shared\",\n    \"host_linux\",\n    \"host_macos\",\n    \"build_shared\",\n    \"app-a\",\n    \"app-b\",\n]\n\n[workspace.metadata.bimetal]\nfeatures = \"workspace\"\napplications = [\"app-a\", \"app-b\"]\nwasm = [\"app-a\", \"app-b\"]\n",
    );
    fs::copy(
        repo.join("apps/examples/billing/Cargo.lock"),
        root.join("Cargo.lock"),
    )
    .expect("seed Cargo.lock");

    write_file(
        &root.join("shared/Cargo.toml"),
        "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[features]\nlinux_only = []\nmacos_only = []\n",
    );
    write_file(
        &root.join("shared/src/lib.rs"),
        "pub fn label() -> &'static str {\n    \"shared\"\n}\n",
    );

    write_file(
        &root.join("host_linux/Cargo.toml"),
        "[package]\nname = \"host_linux\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[features]\nlinux_b = []\n",
    );
    write_file(
        &root.join("host_linux/src/lib.rs"),
        "pub fn tag() -> &'static str { \"linux\" }\n",
    );

    write_file(
        &root.join("host_macos/Cargo.toml"),
        "[package]\nname = \"host_macos\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[features]\nmacos_b = []\n",
    );
    write_file(
        &root.join("host_macos/src/lib.rs"),
        "pub fn tag() -> &'static str { \"macos\" }\n",
    );

    write_file(
        &root.join("build_shared/Cargo.toml"),
        "[package]\nname = \"build_shared\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[target.'cfg(target_os = \"linux\")'.dependencies]\nhost_linux = { path = \"../host_linux\", features = [\"linux_b\"] }\n\n[target.'cfg(target_os = \"macos\")'.dependencies]\nhost_macos = { path = \"../host_macos\", features = [\"macos_b\"] }\n",
    );
    write_file(&root.join("build_shared/src/lib.rs"), "pub fn init() {}\n");

    write_file(
        &root.join("app-a/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\nshared = {{ path = \"../shared\" }}\n\n[build-dependencies]\nbuild_shared = {{ path = \"../build_shared\" }}\n"
        ),
    );
    write_file(
        &root.join("app-a/build.rs"),
        "fn main() { build_shared::init(); }\n",
    );
    write_file(&root.join("app-a/bimetal.toml"), "[typescript]\n");
    write_file(
        &root.join("app-a/typescript/package.json"),
        &minimal_package_json("app-a"),
    );
    write_file(
        &root.join("app-a/src/lib.rs"),
        "#[bimetal::export]\npub fn label() -> String {\n    shared::label().to_owned()\n}\n",
    );

    write_file(
        &root.join("app-b/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\nshared = {{ path = \"../shared\" }}\n\n[target.'cfg(target_os = \"linux\")'.dependencies]\nshared = {{ path = \"../shared\", features = [\"linux_only\"] }}\n\n[target.'cfg(target_os = \"macos\")'.dependencies]\nshared = {{ path = \"../shared\", features = [\"macos_only\"] }}\n\n[build-dependencies]\nbuild_shared = {{ path = \"../build_shared\" }}\n"
        ),
    );
    write_file(
        &root.join("app-b/build.rs"),
        "fn main() { build_shared::init(); }\n",
    );
    write_file(&root.join("app-b/bimetal.toml"), "[typescript]\n");
    write_file(
        &root.join("app-b/typescript/package.json"),
        &minimal_package_json("app-b"),
    );
    write_file(
        &root.join("app-b/src/lib.rs"),
        "#[bimetal::export]\npub fn label() -> String {\n    shared::label().to_owned()\n}\n",
    );

    let build_a = run_bimetal(root, &["build", "--config", "app-a"]);
    assert_ok(&build_a, "bimetal build app-a on real host");
    let manifest_before = fs::read_to_string(root.join("app-a/bimetal.toml"))
        .expect("read app-a/bimetal.toml after initial build");

    let unify_dir = find_unify_dir(&root.join("target"));
    let real_wasm_cache = fs::read_to_string(unify_dir.join(format!("wasm-{real_host}.json")))
        .expect("read real-host wasm cache");
    assert!(
        real_wasm_cache.contains(real_build_crate) && !real_wasm_cache.contains(fake_build_crate),
        "real-host wasm cache should hold {real_build_crate} only:\n{real_wasm_cache}"
    );
    let real_discovery_cache =
        fs::read_to_string(unify_dir.join(format!("discovery-{real_host}.json")))
            .expect("read real-host discovery cache");
    assert!(
        real_discovery_cache.contains(real_local_feat)
            && !real_discovery_cache.contains(fake_local_feat),
        "real-host discovery cache should hold {real_local_feat} only:\n{real_discovery_cache}"
    );
    assert!(
        unify_dir.join("portable-native.json").is_file()
            && unify_dir.join("portable-wasm.json").is_file(),
        "portable metadata caches should exist under {}",
        unify_dir.display()
    );

    let wrapper_dir = tempfile::tempdir().expect("create wrapper tempdir");
    let fake_rustc = write_fake_host_rustc(wrapper_dir.path(), &real_rustc, fake_host);

    // Sharing `target/` across hosts must pass `bimetal check` and populate
    // separate host-keyed caches instead of reusing the real host's Wasm graph.
    let shared_target_check = Command::new(bimetal_bin())
        .current_dir(root)
        .env("RUSTC", &fake_rustc)
        .args(["check", "--config", "app-a"])
        .output()
        .expect("run bimetal check on fake host with shared target");
    assert_ok(
        &shared_target_check,
        "bimetal check app-a on fake host (shared target)",
    );

    let fake_wasm_cache = fs::read_to_string(unify_dir.join(format!("wasm-{fake_host}.json")))
        .expect("read fake-host wasm cache");
    assert!(
        fake_wasm_cache.contains(fake_build_crate) && !fake_wasm_cache.contains(real_build_crate),
        "fake-host wasm cache must resolve {fake_build_crate} instead of reusing {real_host}'s graph:\n{fake_wasm_cache}"
    );
    let fake_discovery_cache =
        fs::read_to_string(unify_dir.join(format!("discovery-{fake_host}.json")))
            .expect("read fake-host discovery cache");
    assert!(
        fake_discovery_cache.contains(fake_local_feat)
            && !fake_discovery_cache.contains(real_local_feat),
        "fake-host discovery cache should hold {fake_local_feat} only:\n{fake_discovery_cache}"
    );

    // With a fresh `CARGO_TARGET_DIR` (no shared cache files), `bimetal check`
    // must still compute the exact same `source_fingerprint`.
    let fresh_target = tempfile::tempdir().expect("create fresh target dir");
    let fresh_target_check = Command::new(bimetal_bin())
        .current_dir(root)
        .env("RUSTC", &fake_rustc)
        .env("CARGO_TARGET_DIR", fresh_target.path())
        .args(["check", "--config", "app-a"])
        .output()
        .expect("run bimetal check on fake host with fresh target");
    assert_ok(
        &fresh_target_check,
        "bimetal check app-a on fake host (fresh target)",
    );

    // Removing a `cfg(target_os)` feature changes `source_fingerprint` on every host,
    // so `bimetal check` catches the drift and passes again after rebuilding `app-a`.
    write_file(
        &root.join("app-b/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\nshared = {{ path = \"../shared\" }}\n\n[target.'cfg(target_os = \"macos\")'.dependencies]\nshared = {{ path = \"../shared\", features = [\"macos_only\"] }}\n\n[build-dependencies]\nbuild_shared = {{ path = \"../build_shared\" }}\n"
        ),
    );
    let drift_real = run_bimetal(root, &["check", "--config", "app-a"]);
    assert!(
        !drift_real.status.success(),
        "real host should detect removed target_os feature"
    );
    let rebuild_a = run_bimetal(root, &["build", "--config", "app-a"]);
    assert_ok(&rebuild_a, "rebuild app-a after removing target_os feature");
    let manifest_after = fs::read_to_string(root.join("app-a/bimetal.toml"))
        .expect("read app-a/bimetal.toml after rebuild");
    assert_ne!(
        manifest_before, manifest_after,
        "removing a cfg(target_os) feature must update source_fingerprint"
    );
    let recheck_fake = Command::new(bimetal_bin())
        .current_dir(root)
        .env("RUSTC", &fake_rustc)
        .env("CARGO_TARGET_DIR", fresh_target.path())
        .args(["check", "--config", "app-a"])
        .output()
        .expect("run bimetal check after rebuild on fake host");
    assert_ok(
        &recheck_fake,
        "bimetal check app-a on fake host after rebuild",
    );
}

fn minimal_pyproject_toml(name: &str, package: &str) -> String {
    format!(
        "[build-system]\nrequires = [\"pdm-backend>=2.4.9,<3\"]\nbuild-backend = \"pdm.backend\"\n\n[project]\nname = \"{name}\"\nversion = \"0.1.0\"\nrequires-python = \">=3.11\"\ndependencies = [\"pydantic>=2.7,<3\"]\n\n[tool.pdm.build]\nincludes = [\"{package}\"]\nis-purelib = false\n"
    )
}

#[test]
fn wasm_packages_can_also_be_used_by_native_only_applications() {
    let repo = repo_root();
    let runtime = serde_json::to_string(&repo.join("packages/runtime").to_string_lossy())
        .expect("quote runtime path");
    let temp = tempfile::tempdir().expect("create tempdir");
    let root = temp.path();

    let workspace_header = "[workspace]\nresolver = \"3\"\nmembers = [\n    \"shared_api\",\n    \"app-wasm\",\n    \"app-py\",\n]\n";
    write_file(
        &root.join("Cargo.toml"),
        &format!(
            "{workspace_header}\n[workspace.metadata.bimetal]\nfeatures = \"workspace\"\napplications = [\"app-wasm\", \"app-py\", \"shared_api\"]\nwasm = [\"app-wasm\", \"shared_api\"]\n"
        ),
    );
    fs::copy(
        repo.join("apps/examples/billing/Cargo.lock"),
        root.join("Cargo.lock"),
    )
    .expect("seed Cargo.lock");

    write_file(
        &root.join("shared_api/Cargo.toml"),
        &format!(
            "[package]\nname = \"shared_api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\n"
        ),
    );
    write_file(
        &root.join("shared_api/src/lib.rs"),
        "#[bimetal::export]\npub fn ping() -> String {\n    \"pong\".to_owned()\n}\n",
    );

    write_file(
        &root.join("app-wasm/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-wasm\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\n"
        ),
    );
    write_file(
        &root.join("app-wasm/bimetal.toml"),
        "[application]\nadditional_packages = [\"shared_api\"]\n\n[typescript]\n",
    );
    write_file(
        &root.join("app-wasm/typescript/package.json"),
        &minimal_package_json("app-wasm"),
    );
    write_file(
        &root.join("app-wasm/src/lib.rs"),
        "#[bimetal::export]\npub fn name() -> String {\n    \"wasm\".to_owned()\n}\n",
    );

    write_file(
        &root.join("app-py/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-py\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\n"
        ),
    );
    write_file(
        &root.join("app-py/bimetal.toml"),
        "[application]\nadditional_packages = [\"shared_api\"]\n\n[python]\n",
    );
    write_file(
        &root.join("app-py/python/pyproject.toml"),
        &minimal_pyproject_toml("app-py", "app_py"),
    );
    write_file(
        &root.join("app-py/src/lib.rs"),
        "#[bimetal::export]\npub fn name() -> String {\n    \"py\".to_owned()\n}\n",
    );

    // Both the Wasm app and the Python-only app share `shared_api` in
    // `additional_packages` while `shared_api` is listed in `wasm`.
    let build_wasm = run_bimetal(root, &["build", "--config", "app-wasm"]);
    assert_ok(&build_wasm, "bimetal build app-wasm");
    let build_py = run_bimetal(root, &["build", "--config", "app-py"]);
    assert_ok(
        &build_py,
        "bimetal build app-py sharing wasm additional_packages",
    );
    for app in ["app-wasm", "app-py"] {
        let recheck = run_bimetal(root, &["check", "--rebuild", "--config", app]);
        assert_ok(&recheck, &format!("bimetal check --rebuild {app}"));
    }

    // Docker dependency warm-up: building a Wasm package with a temporary
    // `[python]`-only `bimetal.toml` succeeds while it stays listed in `wasm`.
    let saved_wasm_config =
        fs::read_to_string(root.join("app-wasm/bimetal.toml")).expect("read app-wasm/bimetal.toml");
    write_file(
        &root.join("app-wasm/python/pyproject.toml"),
        &minimal_pyproject_toml("app-wasm", "app_wasm"),
    );
    write_file(
        &root.join("app-wasm/bimetal.toml"),
        "[application]\nadditional_packages = [\"shared_api\"]\n\n[python]\n",
    );
    let warmup = run_bimetal(root, &["build", "--config", "app-wasm"]);
    assert_ok(
        &warmup,
        "bimetal build app-wasm with temporary python-only bimetal.toml",
    );

    // Dropping a package linked by a Wasm app from `wasm` is still rejected.
    write_file(&root.join("app-wasm/bimetal.toml"), &saved_wasm_config);
    write_file(
        &root.join("Cargo.toml"),
        &format!(
            "{workspace_header}\n[workspace.metadata.bimetal]\nfeatures = \"workspace\"\napplications = [\"app-wasm\", \"app-py\", \"shared_api\"]\nwasm = [\"app-wasm\"]\n"
        ),
    );
    let missing_shared = run_bimetal(root, &["check", "--config", "app-wasm"]);
    assert!(!missing_shared.status.success());
    let stderr = String::from_utf8_lossy(&missing_shared.stderr);
    assert!(
        stderr.contains("shared_api")
            && stderr.contains("must also be listed in `[workspace.metadata.bimetal].wasm`"),
        "unexpected error for shared_api omitted from wasm:\n{stderr}"
    );
}
