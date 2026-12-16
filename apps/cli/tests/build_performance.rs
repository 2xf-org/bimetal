//! End-to-end tests for multi-app builds/checks, shared jobserver concurrency,
//! native discovery reuse, `--only`, `--fast`, and `bimetal warmup`.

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

fn minimal_package_json(name: &str, peer_dep: Option<&str>) -> String {
    let peers = match peer_dep {
        Some(dep) => format!(",\n  \"peerDependencies\": {{ \"{dep}\": \"*\" }}"),
        None => String::new(),
    };
    format!(
        "{{\n  \"name\": \"{name}\",\n  \"version\": \"0.1.0\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"exports\": {{\n    \".\": {{\n      \"types\": \"./{name}/index.d.ts\",\n      \"default\": \"./{name}/index.js\"\n    }}\n  }},\n  \"files\": [\"{name}\"]{peers}\n}}\n"
    )
}

fn minimal_pyproject_toml(name: &str, package: &str, extra_dep: Option<&str>) -> String {
    let deps = match extra_dep {
        Some(dep) => format!("[\"pydantic>=2.7,<3\", \"{dep}>=0.1.0\"]"),
        None => "[\"pydantic>=2.7,<3\"]".to_owned(),
    };
    format!(
        "[build-system]\nrequires = [\"pdm-backend>=2.4.9,<3\"]\nbuild-backend = \"pdm.backend\"\n\n[project]\nname = \"{name}\"\nversion = \"0.1.0\"\nrequires-python = \">=3.11\"\ndependencies = {deps}\n\n[tool.pdm.build]\nincludes = [\"{package}\"]\nis-purelib = false\n"
    )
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

fn find_link_root(target_dir: &Path) -> PathBuf {
    let bimetal_dir = target_dir.join("bimetal");
    for entry in fs::read_dir(&bimetal_dir)
        .expect("read target/bimetal")
        .flatten()
    {
        if entry.file_name().to_string_lossy().starts_with("link-") && entry.path().is_dir() {
            return entry.path();
        }
    }
    panic!(
        "no `target/bimetal/link-*` directory found under {}",
        target_dir.display()
    );
}

#[test]
fn multi_app_build_check_native_discovery_and_target_filters() {
    let repo = repo_root();
    let runtime = serde_json::to_string(&repo.join("packages/runtime").to_string_lossy())
        .expect("quote runtime path");
    let temp = tempfile::tempdir().expect("create tempdir");
    let root = temp.path();

    write_file(
        &root.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\n    \"shared\",\n    \"extra_only\",\n    \"dep-app\",\n    \"app-a\",\n    \"app-b\",\n    \"py-only\",\n]\n\n[workspace.metadata.bimetal]\nfeatures = \"workspace\"\napplications = [\"dep-app\", \"app-a\", \"app-b\", \"py-only\"]\nwasm = [\"dep-app\", \"app-a\", \"app-b\"]\n",
    );
    fs::copy(
        repo.join("apps/examples/billing/Cargo.lock"),
        root.join("Cargo.lock"),
    )
    .expect("seed Cargo.lock");

    write_file(
        &root.join("shared/Cargo.toml"),
        "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[features]\nextra = []\n",
    );
    write_file(
        &root.join("shared/src/lib.rs"),
        "pub fn summary() -> &'static str {\n    if cfg!(feature = \"extra\") { \"extra\" } else { \"none\" }\n}\n",
    );

    write_file(
        &root.join("extra_only/Cargo.toml"),
        "[package]\nname = \"extra_only\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nmemchr = \"2\"\nshared = { path = \"../shared\", features = [\"extra\"] }\n",
    );
    write_file(
        &root.join("extra_only/src/lib.rs"),
        "pub fn label() -> &'static str {\n    let _ = memchr::memchr(b'a', b\"abc\");\n    shared::summary()\n}\n",
    );

    // Wave 0 dependency application (Wasm + Python).
    write_file(
        &root.join("dep-app/Cargo.toml"),
        &format!(
            "[package]\nname = \"dep-app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\nserde = {{ version = \"1\", features = [\"derive\"] }}\nshared = {{ path = \"../shared\" }}\n"
        ),
    );
    write_file(
        &root.join("dep-app/bimetal.toml"),
        "[python]\n\n[typescript]\n",
    );
    write_file(
        &root.join("dep-app/python/pyproject.toml"),
        &minimal_pyproject_toml("dep-app", "dep_app", None),
    );
    write_file(
        &root.join("dep-app/typescript/package.json"),
        &minimal_package_json("dep-app", None),
    );
    write_file(
        &root.join("dep-app/src/lib.rs"),
        "#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, bimetal::Model)]\npub struct Item {\n    pub id: u64,\n    pub name: String,\n}\n\n#[bimetal::export]\npub fn make_item(name: String) -> Item {\n    Item { id: 1, name }\n}\n",
    );

    // Wave 1 applications depending on `dep-app` (shared synthetic workspace).
    write_file(
        &root.join("app-a/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\ndep-app = {{ path = \"../dep-app\" }}\nshared = {{ path = \"../shared\" }}\n"
        ),
    );
    write_file(
        &root.join("app-a/bimetal.toml"),
        "[application]\ndependencies = [\"../dep-app\"]\n\n[python]\n\n[typescript]\n",
    );
    write_file(
        &root.join("app-a/python/pyproject.toml"),
        &minimal_pyproject_toml("app-a", "app_a", Some("dep-app")),
    );
    write_file(
        &root.join("app-a/typescript/package.json"),
        &minimal_package_json("app-a", Some("dep-app")),
    );
    write_file(
        &root.join("app-a/src/lib.rs"),
        "#[bimetal::export]\npub fn wrap_a(item: dep_app::Item) -> String {\n    format!(\"{}:{}\", item.name, shared::summary())\n}\n",
    );

    write_file(
        &root.join("app-b/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\ndep-app = {{ path = \"../dep-app\" }}\nshared = {{ path = \"../shared\" }}\nextra_only = {{ path = \"../extra_only\" }}\n"
        ),
    );
    write_file(
        &root.join("app-b/bimetal.toml"),
        "[application]\ndependencies = [\"../dep-app\"]\n\n[python]\n\n[typescript]\n",
    );
    write_file(
        &root.join("app-b/python/pyproject.toml"),
        &minimal_pyproject_toml("app-b", "app_b", Some("dep-app")),
    );
    write_file(
        &root.join("app-b/typescript/package.json"),
        &minimal_package_json("app-b", Some("dep-app")),
    );
    write_file(
        &root.join("app-b/src/lib.rs"),
        "#[bimetal::export]\npub fn wrap_b(item: dep_app::Item) -> String {\n    format!(\"{}:{}\", item.name, extra_only::label())\n}\n",
    );

    // Python-only application in wave 0.
    write_file(
        &root.join("py-only/Cargo.toml"),
        &format!(
            "[package]\nname = \"py-only\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\nshared = {{ path = \"../shared\" }}\n"
        ),
    );
    write_file(&root.join("py-only/bimetal.toml"), "[python]\n");
    write_file(
        &root.join("py-only/python/pyproject.toml"),
        &minimal_pyproject_toml("py-only", "py_only", None),
    );
    write_file(
        &root.join("py-only/src/lib.rs"),
        "#[bimetal::export]\npub fn py_status() -> String {\n    shared::summary().to_owned()\n}\n",
    );

    // 1. Multi-app workspace build runs in topological waves and reuses the
    // Python extension for contract discovery on Wasm+Python apps.
    let build_ws = run_bimetal(root, &["build", "--workspace", "--json"]);
    assert_ok(&build_ws, "bimetal build --workspace --json");
    let json: serde_json::Value =
        serde_json::from_slice(&build_ws.stdout).expect("parse workspace build JSON");
    assert_eq!(json["status"], "ok");
    let apps = json["applications"].as_array().expect("applications array");
    assert_eq!(apps.len(), 4);

    let stderr = String::from_utf8_lossy(&build_ws.stderr);
    // Wave 1 (`app-a`, `app-b`) builds both apps through one shared synthetic
    // workspace for Python and one for Wasm, without running `contract discovery`.
    let wave1_line = stderr
        .lines()
        .find(|line| {
            line.starts_with("Compiling app-a, app-b:")
                || line.starts_with("Compiling app-b, app-a:")
        })
        .unwrap_or_else(|| panic!("expected wave 1 compile announcement in stderr:\n{stderr}"));
    assert!(
        !wave1_line.contains("contract discovery"),
        "Wasm+Python wave should reuse Python extension for discovery:\n{wave1_line}"
    );
    assert!(
        wave1_line.contains("Python extension") && wave1_line.contains("WebAssembly module"),
        "expected Python and Wasm targets in wave 1:\n{wave1_line}"
    );

    let link_root = find_link_root(&root.join("target"));
    assert!(
        link_root.join("workspace/wasm/Cargo.toml").is_file()
            && link_root.join("workspace/python/Cargo.toml").is_file(),
        "expected shared synthetic workspaces under {}",
        link_root.display()
    );
    let wasm_deps = root.join("target/bimetal/wasm-2/wasm32-unknown-unknown/release/deps");
    for crate_name in ["shared", "memchr", "bimetal"] {
        assert_eq!(
            count_rlibs(&wasm_deps, crate_name),
            1,
            "expected one `{crate_name}` rlib across all Wasm apps"
        );
    }

    // 2. Multi-app `bimetal check --workspace` passes without compiling, and
    // single-app `bimetal check --rebuild` agrees byte-for-byte with the
    // shared-workspace multi-app build.
    let check_ws = run_bimetal(root, &["check", "--workspace", "--json"]);
    assert_ok(&check_ws, "bimetal check --workspace --json");
    assert!(
        !String::from_utf8_lossy(&check_ws.stderr).contains("Compiling"),
        "up-to-date workspace check must compile nothing:\n{}",
        String::from_utf8_lossy(&check_ws.stderr)
    );
    let check_json: serde_json::Value =
        serde_json::from_slice(&check_ws.stdout).expect("parse workspace check JSON");
    assert_eq!(check_json["status"], "ok");
    assert_eq!(check_json["applications"].as_array().unwrap().len(), 4);

    for app in ["dep-app", "app-a", "app-b", "py-only"] {
        let rebuild = run_bimetal(root, &["check", "--rebuild", "--config", app]);
        assert_ok(&rebuild, &format!("single-app check --rebuild {app}"));
    }

    // 3. Repeatable `--config` builds dependencies before dependents even when
    // listed in reverse order, and preserves the caller's order in `--json`.
    write_file(
        &root.join("dep-app/src/lib.rs"),
        "#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, bimetal::Model)]\npub struct Item {\n    pub id: u64,\n    pub name: String,\n}\n\n#[bimetal::export]\npub fn make_item(name: String) -> Item {\n    Item { id: 2, name }\n}\n",
    );
    let rev_build = run_bimetal(
        root,
        &[
            "build", "--config", "app-a", "--config", "dep-app", "--json",
        ],
    );
    assert_ok(
        &rev_build,
        "repeatable --config in reverse dependency order",
    );
    let rev_json: serde_json::Value =
        serde_json::from_slice(&rev_build.stdout).expect("parse repeatable --config JSON");
    let names: Vec<&str> = rev_json["applications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["application"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["app-a", "dep-app"]);

    // Rebuild `app-b` so the whole workspace is clean again before partial tests.
    assert_ok(
        &run_bimetal(root, &["build", "--config", "app-b"]),
        "rebuild app-b after dep-app edit",
    );

    // 4. `--only python` builds only the Python extension, updates Python
    // generated files, and leaves `bimetal.toml` untouched so `check` still fails.
    let manifest_before =
        fs::read_to_string(root.join("app-a/bimetal.toml")).expect("read app-a/bimetal.toml");
    write_file(
        &root.join("app-a/src/lib.rs"),
        "#[bimetal::export]\npub fn wrap_a(item: dep_app::Item) -> String {\n    format!(\"{}:{}\", item.name, shared::summary())\n}\n\n#[bimetal::export]\npub fn extra_ping() -> String {\n    \"pong\".to_owned()\n}\n",
    );
    let only_py = run_bimetal(
        root,
        &["build", "--config", "app-a", "--only", "python", "--json"],
    );
    assert_ok(&only_py, "bimetal build --only python");
    let only_py_stderr = String::from_utf8_lossy(&only_py.stderr);
    assert!(
        only_py_stderr.contains("Python extension")
            && !only_py_stderr.contains("WebAssembly module")
            && !only_py_stderr.contains("contract discovery"),
        "`--only python` should compile only the Python extension:\n{only_py_stderr}"
    );
    let only_py_json: serde_json::Value =
        serde_json::from_slice(&only_py.stdout).expect("parse --only python JSON");
    assert_eq!(only_py_json["partial"], true);
    let py_api = fs::read_to_string(root.join("app-a/python/app_a/api.py"))
        .expect("read generated python api.py");
    assert!(
        py_api.contains("def extra_ping"),
        "python api missing extra_ping:\n{py_api}"
    );
    assert_eq!(
        fs::read_to_string(root.join("app-a/bimetal.toml")).expect("re-read app-a/bimetal.toml"),
        manifest_before,
        "`--only python` must not modify bimetal.toml"
    );
    assert!(
        !run_bimetal(root, &["check", "--config", "app-a"])
            .status
            .success(),
        "`bimetal check` must still report drift after partial `--only python` build"
    );

    // 5. `--fast` compiles Wasm in the separate `wasm-fast-2` target dir
    // without modifying `bimetal.toml`.
    let fast_wasm = run_bimetal(root, &["build", "--config", "app-a", "--fast", "--json"]);
    assert_ok(&fast_wasm, "bimetal build --fast");
    let fast_json: serde_json::Value =
        serde_json::from_slice(&fast_wasm.stdout).expect("parse --fast JSON");
    assert_eq!(fast_json["partial"], true);
    assert!(
        root.join("target/bimetal/wasm-fast-2").is_dir(),
        "expected separate wasm-fast-2 build cache directory"
    );
    assert_eq!(
        fs::read_to_string(root.join("app-a/bimetal.toml")).expect("re-read app-a/bimetal.toml"),
        manifest_before,
        "`--fast` must not modify bimetal.toml"
    );
    assert!(
        !run_bimetal(root, &["check", "--config", "app-a"])
            .status
            .success(),
        "`bimetal check` must still report drift after `--fast` build"
    );

    // 6. Strict `--only wasm` fails on a Python-only app, while
    // `--workspace --only wasm` skips `py-only` and keeps ordering intact.
    let bad_only = run_bimetal(root, &["build", "--config", "py-only", "--only", "wasm"]);
    assert!(
        !bad_only.status.success(),
        "strict `--only wasm` should reject Python-only app"
    );
    let ws_wasm = run_bimetal(root, &["build", "--workspace", "--only", "wasm", "--json"]);
    assert_ok(&ws_wasm, "bimetal build --workspace --only wasm");
    let ws_wasm_json: serde_json::Value =
        serde_json::from_slice(&ws_wasm.stdout).expect("parse workspace --only wasm JSON");
    let wasm_names: Vec<&str> = ws_wasm_json["applications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["application"].as_str().unwrap())
        .collect();
    assert!(
        !wasm_names.contains(&"py-only") && wasm_names.len() == 3,
        "expected only the 3 Wasm apps, got {wasm_names:?}"
    );

    // 7. Full build updates `bimetal.toml` and passes `check`.
    assert_ok(
        &run_bimetal(root, &["build", "--config", "app-a"]),
        "full rebuild of app-a",
    );
    assert_ok(
        &run_bimetal(root, &["check", "--config", "app-a"]),
        "check app-a after full rebuild",
    );

    // 8. Native-artifact discovery still catches contract errors.
    write_file(
        &root.join("app-a/src/lib.rs"),
        "#[bimetal::export]\npub fn then() -> u32 {\n    1\n}\n",
    );
    let bad_contract = run_bimetal(root, &["build", "--config", "app-a", "--only", "python"]);
    assert!(
        !bad_contract.status.success(),
        "invalid contract export `then` should fail"
    );
    let bad_stderr = String::from_utf8_lossy(&bad_contract.stderr);
    assert!(
        bad_stderr.contains("then"),
        "expected error mentioning `then`:\n{bad_stderr}"
    );
}

#[cfg(unix)]
fn write_logging_rustc_wrapper(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let script = r#"#!/bin/sh
if [ -n "$BIMETAL_TEST_RUSTC_LOG" ]; then
    crate=""
    prev=""
    for arg in "$@"; do
        if [ "$prev" = "--crate-name" ]; then
            crate="$arg"
            break
        fi
        case "$arg" in
            --crate-name=*) crate="${arg#--crate-name=}"; break ;;
        esac
        prev="$arg"
    done
    if [ -n "$crate" ]; then
        printf '%s\n' "$crate" >> "$BIMETAL_TEST_RUSTC_LOG"
    fi
fi
exec "$@"
"#;
    let path = dir.join("log-rustc.sh");
    write_file(&path, script);
    let mut perms = fs::metadata(&path).expect("stat wrapper").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).expect("chmod wrapper");
    path
}

#[cfg(unix)]
#[test]
fn warmup_precompiles_only_third_party_crates_and_hits_build_cache() {
    let repo = repo_root();
    let runtime = serde_json::to_string(&repo.join("packages/runtime").to_string_lossy())
        .expect("quote runtime path");
    let temp = tempfile::tempdir().expect("create tempdir");
    let root = temp.path();

    // Docker dependency-layer layout: workspace Cargo.toml + Cargo.lock + stub
    // sources, with NO `bimetal.toml` files on disk yet.
    write_file(
        &root.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\"shared\", \"app-a\", \"app-b\"]\n\n[workspace.metadata.bimetal]\nfeatures = \"workspace\"\napplications = [\"app-a\", \"app-b\"]\nwasm = [\"app-a\", \"app-b\"]\n",
    );
    fs::copy(
        repo.join("apps/examples/billing/Cargo.lock"),
        root.join("Cargo.lock"),
    )
    .expect("seed Cargo.lock");

    write_file(
        &root.join("shared/Cargo.toml"),
        "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write_file(&root.join("shared/src/lib.rs"), "");

    write_file(
        &root.join("app-a/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\nserde = {{ version = \"1\", features = [\"derive\"] }}\nshared = {{ path = \"../shared\" }}\n"
        ),
    );
    write_file(&root.join("app-a/src/lib.rs"), "");

    write_file(
        &root.join("app-b/Cargo.toml"),
        &format!(
            "[package]\nname = \"app-b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\nmemchr = \"2\"\nshared = {{ path = \"../shared\" }}\n"
        ),
    );
    write_file(&root.join("app-b/src/lib.rs"), "");

    // Ensure the workspace Cargo.lock includes the workspace members before
    // running `--locked` warmup.
    let gen_lock = Command::new("cargo")
        .current_dir(root)
        .args(["generate-lockfile", "--offline"])
        .output()
        .expect("update workspace Cargo.lock");
    assert_ok(&gen_lock, "cargo generate-lockfile --offline");

    let wrapper_dir = tempfile::tempdir().expect("create wrapper tempdir");
    let wrapper = write_logging_rustc_wrapper(wrapper_dir.path());
    let warmup_log = wrapper_dir.path().join("warmup.log");
    let build_log = wrapper_dir.path().join("build.log");

    let warmup = Command::new(bimetal_bin())
        .current_dir(root)
        .env("RUSTC_WRAPPER", &wrapper)
        .env("BIMETAL_TEST_RUSTC_LOG", &warmup_log)
        .args([
            "warmup", "--locked", "--only", "python", "--only", "wasm", "--json",
        ])
        .output()
        .expect("run bimetal warmup");
    assert_ok(&warmup, "bimetal warmup --locked");

    let warmup_json: serde_json::Value =
        serde_json::from_slice(&warmup.stdout).expect("parse warmup JSON");
    assert_eq!(warmup_json["status"], "ok");
    assert_eq!(
        warmup_json["targets"],
        serde_json::json!(["python", "wasm"])
    );
    assert!(warmup_json["packages"].as_u64().unwrap() > 0);

    let warmed_crates: Vec<String> = fs::read_to_string(&warmup_log)
        .expect("read warmup log")
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        warmed_crates.iter().any(|name| name == "bimetal")
            && warmed_crates.iter().any(|name| name == "serde")
            && warmed_crates.iter().any(|name| name == "memchr"),
        "expected warmup to compile bimetal, serde, and memchr:\n{warmed_crates:?}"
    );
    assert!(
        !warmed_crates
            .iter()
            .any(|name| matches!(name.as_str(), "app_a" | "app_b" | "shared")),
        "warmup must not compile workspace member crates:\n{warmed_crates:?}"
    );

    // Copy real sources and `bimetal.toml` files (application Docker stage)
    // and verify `bimetal build --locked --workspace` reuses warmed deps.
    write_file(
        &root.join("shared/src/lib.rs"),
        "pub fn tag() -> &'static str { \"ok\" }\n",
    );
    write_file(
        &root.join("app-a/bimetal.toml"),
        "[python]\n\n[typescript]\n",
    );
    write_file(
        &root.join("app-a/python/pyproject.toml"),
        &minimal_pyproject_toml("app-a", "app_a", None),
    );
    write_file(
        &root.join("app-a/typescript/package.json"),
        &minimal_package_json("app-a", None),
    );
    write_file(
        &root.join("app-a/src/lib.rs"),
        "#[bimetal::export]\npub fn status_a() -> String {\n    shared::tag().to_owned()\n}\n",
    );

    write_file(
        &root.join("app-b/bimetal.toml"),
        "[python]\n\n[typescript]\n",
    );
    write_file(
        &root.join("app-b/python/pyproject.toml"),
        &minimal_pyproject_toml("app-b", "app_b", None),
    );
    write_file(
        &root.join("app-b/typescript/package.json"),
        &minimal_package_json("app-b", None),
    );
    write_file(
        &root.join("app-b/src/lib.rs"),
        "#[bimetal::export]\npub fn status_b() -> String {\n    let _ = memchr::memchr(b'o', shared::tag().as_bytes());\n    shared::tag().to_owned()\n}\n",
    );

    let build = Command::new(bimetal_bin())
        .current_dir(root)
        .env("RUSTC_WRAPPER", &wrapper)
        .env("BIMETAL_TEST_RUSTC_LOG", &build_log)
        .args(["build", "--locked", "--workspace"])
        .output()
        .expect("run bimetal build after warmup");
    assert_ok(&build, "bimetal build --locked --workspace after warmup");

    let built_crates: Vec<String> = fs::read_to_string(&build_log)
        .expect("read build log")
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        built_crates.iter().any(|name| name == "app_a")
            && built_crates.iter().any(|name| name == "app_b"),
        "expected workspace crates to compile:\n{built_crates:?}"
    );
    assert!(
        !built_crates
            .iter()
            .any(|name| matches!(name.as_str(), "bimetal" | "serde" | "memchr")),
        "warmed third-party crates must hit Cargo cache instead of recompiling:\n{built_crates:?}"
    );
}

#[cfg(unix)]
#[test]
fn shared_jobserver_caps_concurrent_rustc_processes() {
    use std::os::unix::fs::PermissionsExt as _;

    let repo = repo_root();
    let runtime = serde_json::to_string(&repo.join("packages/runtime").to_string_lossy())
        .expect("quote runtime path");
    let temp = tempfile::tempdir().expect("create tempdir");
    let root = temp.path();

    write_file(
        &root.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"jobcap\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\nresolver = \"3\"\n\n[dependencies]\nbimetal = {{ path = {runtime} }}\n"
        ),
    );
    fs::copy(
        repo.join("apps/examples/billing/Cargo.lock"),
        root.join("Cargo.lock"),
    )
    .expect("seed Cargo.lock");
    write_file(&root.join("bimetal.toml"), "[python]\n\n[typescript]\n");
    write_file(
        &root.join("python/pyproject.toml"),
        &minimal_pyproject_toml("jobcap", "jobcap", None),
    );
    write_file(
        &root.join("typescript/package.json"),
        &minimal_package_json("jobcap", None),
    );
    write_file(
        &root.join("src/lib.rs"),
        "#[bimetal::export]\npub fn ping() -> u32 {\n    42\n}\n",
    );

    let probe_dir = tempfile::tempdir().expect("create probe tempdir");
    let active_dir = probe_dir.path().join("active");
    let peak_file = probe_dir.path().join("peak.txt");
    fs::create_dir_all(&active_dir).expect("create active dir");
    write_file(&peak_file, "0\n");

    let wrapper = probe_dir.path().join("measure-rustc.sh");
    let script = r#"#!/bin/sh
is_compile=0
for arg in "$@"; do
    case "$arg" in
        --crate-name|--crate-name=*) is_compile=1; break ;;
    esac
done
if [ "$is_compile" = "1" ] && [ -n "$BIMETAL_TEST_ACTIVE_DIR" ]; then
    marker="$BIMETAL_TEST_ACTIVE_DIR/$$"
    : > "$marker"
    count=$(ls -1 "$BIMETAL_TEST_ACTIVE_DIR" | wc -l)
    printf '%s\n' "$count" >> "$BIMETAL_TEST_PEAK_FILE"
    "$@"
    rc=$?
    rm -f "$marker"
    exit "$rc"
fi
exec "$@"
"#;
    write_file(&wrapper, script);
    let mut perms = fs::metadata(&wrapper).expect("stat wrapper").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&wrapper, perms).expect("chmod wrapper");

    // With CARGO_BUILD_JOBS=2, Python + Wasm run concurrently under one shared
    // jobserver and never exceed 2 live rustc processes.
    let output = Command::new(bimetal_bin())
        .current_dir(root)
        .env("CARGO_BUILD_JOBS", "2")
        .env_remove("CARGO_MAKEFLAGS")
        .env_remove("MAKEFLAGS")
        .env("RUSTC_WRAPPER", &wrapper)
        .env("BIMETAL_TEST_ACTIVE_DIR", &active_dir)
        .env("BIMETAL_TEST_PEAK_FILE", &peak_file)
        .args(["build"])
        .output()
        .expect("run bimetal build with CARGO_BUILD_JOBS=2");
    assert_ok(&output, "bimetal build with CARGO_BUILD_JOBS=2");

    let peak: usize = fs::read_to_string(&peak_file)
        .expect("read peak concurrency")
        .lines()
        .filter_map(|line| line.trim().parse::<usize>().ok())
        .max()
        .unwrap_or(0);
    assert!(
        (1..=2).contains(&peak),
        "expected peak concurrent rustc <= 2 under CARGO_BUILD_JOBS=2, observed {peak}"
    );
}
