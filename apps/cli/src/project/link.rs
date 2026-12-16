//! The synthetic link crate, which links every application package into one
//! library for each build, outside the application's source tree.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use anyhow::{Context, Result};
use bimetal_ir::hash;

use crate::cargo::{self, ConfigFiles, PathRemaps, Resolution, Toolchain};
use crate::literal;
use crate::output;
use crate::paths;

use super::Project;
use super::compile::CompileKind;
use super::packages::LocalPackage;
use super::unify::{PackageKey, TargetFeatures, UnifiedDependency};

/// The portable name of the directory that holds an application's link
/// crates.
const LINK_CRATES_NAME: &str = "/bimetal-link";

/// Resolved manifest and package ID for one build target of the link crate.
#[derive(Clone)]
pub(super) struct LinkTarget {
    pub(super) manifest: PathBuf,
    pub(super) package_id: String,
}

/// Synthetic Cargo package that links all selected application crates.
#[derive(Clone)]
pub(super) struct LinkCrate {
    targets: BTreeMap<CompileKind, LinkTarget>,
    pub(super) target_directory: PathBuf,
    /// Per-workspace link-crate directory under `target_directory`, used to
    /// isolate uplifted cdylib and `.d` outputs across git worktrees sharing
    /// `CARGO_TARGET_DIR` while sharing compiled dependency caches.
    pub(super) link_crates: PathBuf,
    pub(super) package_name: String,
    /// The host's target triple, which the host builds name, so that a
    /// configured `build.target` applies to none of them.
    pub(super) host: String,
    /// The portable names of local directories, which also turn the paths in
    /// diagnostics back into local ones.
    pub(super) remaps: PathRemaps,
    /// The flags that give rustc those names.
    pub(super) remap_flags: Vec<String>,
    /// The user's `RUSTC_WRAPPER`, which Bimetal's runs.
    pub(super) rustc_wrapper: Option<PathBuf>,
}

impl LinkCrate {
    /// Return the resolved manifest and package ID for `kind`.
    ///
    /// # Panics
    ///
    /// Panics if `kind` was not included in the `kinds` passed to
    /// [`prepare_link_crate`].
    #[must_use]
    pub(super) fn target(&self, kind: CompileKind) -> &LinkTarget {
        self.targets
            .get(&kind)
            .expect("every compiled kind was prepared by prepare_link_crate")
    }
}

/// Resolved member of a multi-app synthetic workspace.
pub(super) struct SharedWorkspaceMember {
    pub(super) package_name: String,
    pub(super) package_id: String,
}

/// One shared synthetic Cargo `[workspace]` containing link crates for several
/// applications compiling the same [`CompileKind`].
pub(super) struct SharedWorkspace {
    pub(super) manifest: PathBuf,
    pub(super) working_dir: PathBuf,
    pub(super) target_directory: PathBuf,
    pub(super) link_crates: PathBuf,
    pub(super) host: String,
    pub(super) remaps: PathRemaps,
    pub(super) remap_flags: Vec<String>,
    pub(super) rustc_wrapper: Option<PathBuf>,
    pub(super) members: Vec<SharedWorkspaceMember>,
}

/// Render the `src/lib.rs` of one application's link crate.
#[must_use]
fn render_link_source(project: &Project) -> String {
    use std::fmt::Write as _;

    let mut source = format!(
        "bimetal::application!(\n    name = {},\n    version = {};\n",
        literal::quoted(&project.package_name),
        literal::quoted(&project.package_version),
    );
    for index in 0..project.linked_packages.len() {
        let _ = writeln!(source, "    bimetal_application_{index},");
    }
    source.push_str(");\n");
    source
}

/// Materialize the stable synthetic link crate under Cargo's target tree for
/// every build in `kinds`.
pub(super) fn prepare_link_crate(project: &Project, kinds: &[CompileKind]) -> Result<LinkCrate> {
    let link_crates = link_crates_directory(&project.target_directory, &project.workspace_root);
    let key = link_crate_key(&project.workspace_root, project.config_path())?;
    let base_root = link_crates.join(format!("{key:016x}"));
    // The package name is part of the artifacts, so it depends only on where
    // bimetal.toml is inside its workspace, never on where the checkout is.
    let package_name = format!("bimetal-link-{key:016x}");
    let source = render_link_source(project);

    let workspace = read_workspace_manifest(&project.workspace_root)?;
    let empty_features = TargetFeatures::default();

    // Kinds with unified features get per-target manifests so features never
    // leak across Discovery, Python, Node, and Wasm; others share the base crate.
    let mut base_kinds = Vec::new();
    let mut unified_kinds = Vec::new();
    for &kind in kinds {
        if project.unified_features.for_kind(kind).is_empty() {
            base_kinds.push(kind);
        } else {
            unified_kinds.push(kind);
        }
    }

    let mut tasks: Vec<(Option<CompileKind>, PathBuf, &TargetFeatures)> = Vec::new();
    if !base_kinds.is_empty() {
        tasks.push((None, base_root.clone(), &empty_features));
    }
    for &kind in &unified_kinds {
        tasks.push((
            Some(kind),
            base_root.join(kind_subdir(kind)),
            project.unified_features.for_kind(kind),
        ));
    }

    let prepared: Vec<Result<(Option<CompileKind>, LinkTarget)>> = thread::scope(|scope| {
        let handles: Vec<_> = tasks
            .into_iter()
            .map(|(kind, root, features)| {
                let package_name = &package_name;
                let source = &source;
                let workspace = &workspace;
                scope.spawn(move || {
                    let target = prepare_target_manifest(
                        project,
                        workspace,
                        package_name,
                        source,
                        &root,
                        features,
                    )?;
                    Ok((kind, target))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("prepare link crate thread panicked"))
            .collect()
    });

    let mut targets = BTreeMap::new();
    for result in prepared {
        let (kind, target) = result?;
        match kind {
            Some(kind) => {
                targets.insert(kind, target);
            }
            None => {
                for &base_kind in &base_kinds {
                    targets.insert(
                        base_kind,
                        LinkTarget {
                            manifest: target.manifest.clone(),
                            package_id: target.package_id.clone(),
                        },
                    );
                }
            }
        }
    }

    let remaps = path_remaps(
        project,
        cargo::home(&project.root),
        &project.toolchain,
        link_crates.clone(),
        key,
    )?;
    // An empty `RUSTC_WRAPPER` turns a configured one off, as in Cargo.
    let rustc_wrapper = project
        .configuration
        .tool(&project.root, "rustc-wrapper")
        .filter(|wrapper| !wrapper.as_os_str().is_empty());
    Ok(LinkCrate {
        targets,
        target_directory: project.target_directory.clone(),
        link_crates,
        package_name,
        host: project.toolchain.host().to_owned(),
        remap_flags: remaps.flags()?,
        remaps,
        rustc_wrapper,
    })
}

/// Materialize one shared synthetic Cargo `[workspace]` holding the link crates
/// of `projects` for `kind`, so Cargo compiles shared dependencies once and
/// links every application's `cdylib` in a single build graph.
///
/// Callers must pass only projects from the same Cargo workspace that use
/// workspace-wide feature unification (`features = "workspace"`), so the shared
/// workspace matches single-application builds byte for byte.
pub(super) fn prepare_shared_workspace(
    projects: &[&Project],
    kind: CompileKind,
) -> Result<SharedWorkspace> {
    use std::fmt::Write as _;

    let first = projects
        .first()
        .copied()
        .context("shared synthetic workspace requires at least one application")?;
    let link_crates = link_crates_directory(&first.target_directory, &first.workspace_root);
    let root = link_crates.join("workspace").join(kind_subdir(kind));
    let workspace = read_workspace_manifest(&first.workspace_root)?;

    let mut keyed: Vec<(&Project, u64, String)> = Vec::with_capacity(projects.len());
    for project in projects {
        let key = link_crate_key(&project.workspace_root, project.config_path())?;
        let package_name = format!("bimetal-link-{key:016x}");
        keyed.push((project, key, package_name));
    }

    let mut member_dirs: Vec<String> = keyed
        .iter()
        .map(|(_, key, _)| format!("{key:016x}"))
        .collect();
    member_dirs.sort();
    member_dirs.dedup();

    let mut root_manifest = String::from("[workspace]\nmembers = [\n");
    for member in &member_dirs {
        let _ = writeln!(root_manifest, "    {},", literal::quoted(member));
    }
    let _ = writeln!(
        root_manifest,
        "]\nresolver = {}",
        literal::quoted(&resolver(&workspace))
    );
    let settings = workspace_settings(&workspace, &first.workspace_root)?;
    if !settings.is_empty() {
        root_manifest.push('\n');
        root_manifest.push_str(
            &toml::to_string(&settings).context("failed to render the workspace settings")?,
        );
    }

    let manifest_path = root.join("Cargo.toml");
    output::persist(&manifest_path, root_manifest.as_bytes())?;

    let mut rendered_members: BTreeMap<String, String> = BTreeMap::new();
    let mut remaps = workspace_remaps(
        &first.workspace_root,
        &first.target_directory,
        &first.local_packages,
        cargo::home(&first.root),
        &first.toolchain,
        link_crates.clone(),
    )?;
    for (project, key, package_name) in &keyed {
        let member_dir = root.join(format!("{key:016x}"));
        let source = render_link_source(project);
        output::persist(&member_dir.join("src").join("lib.rs"), source.as_bytes())?;
        let features = project.unified_features.for_kind(kind);
        let member_manifest = render_package_manifest(project, package_name, features)?;
        output::persist(&member_dir.join("Cargo.toml"), member_manifest.as_bytes())?;
        rendered_members.insert(package_name.clone(), member_manifest);
        // Match single-app link-crate portable paths and metadata hashes so
        // multi-app builds reproduce single-app WebAssembly bytes identically.
        let portable_dir = if features.is_empty() {
            format!("{LINK_CRATES_NAME}/{key:016x}")
        } else {
            format!("{LINK_CRATES_NAME}/{key:016x}/{}", kind_subdir(kind))
        };
        remaps.insert_alias(member_dir, portable_dir);
        remaps.insert_alias(PathBuf::from(format!("{key:016x}/src")), "src".to_owned());
    }

    let workspace_lock = first.workspace_root.join("Cargo.lock");
    let link_lock = root.join("Cargo.lock");
    let stamp_path = root.join(".bimetal-resolved");
    let stamp = if workspace_lock.is_file() {
        Some(shared_resolution_stamp(
            &root_manifest,
            &rendered_members,
            &workspace_lock,
            first,
        )?)
    } else {
        None
    };
    let package_ids = match (
        &stamp,
        cached_workspace_package_ids(&stamp_path, &link_lock, stamp.as_deref()),
    ) {
        (Some(_), Some(cached)) => cached,
        _ => {
            let _ = fs::remove_file(&stamp_path);
            if workspace_lock.is_file() {
                fs::copy(&workspace_lock, &link_lock)
                    .context("failed to seed the shared Bimetal workspace lockfile")?;
            }
            let resolution = Resolution {
                locked: false,
                ..first.resolution
            };
            let metadata = cargo::metadata(&manifest_path, &first.root, resolution)
                .context("failed to resolve the shared Bimetal link workspace")?;
            let member_set: HashMap<&str, &str> = metadata
                .packages
                .iter()
                .map(|pkg| (pkg.name.as_str(), pkg.id.as_str()))
                .collect();
            let mut ids = BTreeMap::new();
            for (_, _, package_name) in &keyed {
                let id = member_set
                    .get(package_name.as_str())
                    .copied()
                    .with_context(|| {
                        format!("shared Bimetal link workspace omitted `{package_name}`")
                    })?;
                ids.insert(package_name.clone(), id.to_owned());
            }
            if let Some(stamp) = &stamp {
                let mut record = format!("{stamp}\n");
                for (name, id) in &ids {
                    let _ = writeln!(record, "{name}\t{id}");
                }
                output::persist(&stamp_path, record.as_bytes())?;
            }
            ids
        }
    };

    let members = keyed
        .into_iter()
        .map(|(_, _, package_name)| {
            let package_id = package_ids
                .get(&package_name)
                .cloned()
                .with_context(|| format!("missing package ID for `{package_name}`"))?;
            Ok(SharedWorkspaceMember {
                package_name,
                package_id,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let rustc_wrapper = first
        .configuration
        .tool(&first.root, "rustc-wrapper")
        .filter(|wrapper| !wrapper.as_os_str().is_empty());

    Ok(SharedWorkspace {
        manifest: manifest_path,
        working_dir: first.root.clone(),
        target_directory: first.target_directory.clone(),
        link_crates,
        host: first.toolchain.host().to_owned(),
        remap_flags: remaps.flags()?,
        remaps,
        rustc_wrapper,
        members,
    })
}

pub(super) const fn kind_subdir(kind: CompileKind) -> &'static str {
    match kind {
        CompileKind::Discovery => "discovery",
        CompileKind::Python => "python",
        CompileKind::Native => "node",
        CompileKind::Wasm => "wasm",
    }
}

/// Write and resolve one link crate directory (`src/lib.rs`, `Cargo.toml`, and
/// cached `Cargo.lock` + package ID).
fn prepare_target_manifest(
    project: &Project,
    workspace: &toml::Table,
    package_name: &str,
    source: &str,
    root: &Path,
    features: &TargetFeatures,
) -> Result<LinkTarget> {
    let source_root = root.join("src");
    output::persist(&source_root.join("lib.rs"), source.as_bytes())?;

    let link_manifest = root.join("Cargo.toml");
    let rendered_manifest = render_manifest(project, package_name, workspace, features)?;
    output::persist(&link_manifest, rendered_manifest.as_bytes())?;

    // The application's lockfile pins every dependency of the link crate's
    // own workspace, and resolving it here lets every build run `--locked`.
    // When neither the link manifest, the workspace lockfile, nor Cargo's
    // configuration changed, reuse the already-resolved link lockfile and
    // package ID to skip a redundant `cargo metadata` invocation.
    let workspace_lock = project.workspace_root.join("Cargo.lock");
    let link_lock = root.join("Cargo.lock");
    let stamp_path = root.join(".bimetal-resolved");
    let stamp = if workspace_lock.is_file() {
        Some(resolution_stamp(
            &rendered_manifest,
            &workspace_lock,
            &project.configuration,
            project.resolution,
        )?)
    } else {
        None
    };
    let package_id = match (
        &stamp,
        cached_package_id(&stamp_path, &link_lock, stamp.as_deref()),
    ) {
        (Some(_), Some(cached)) => cached,
        _ => {
            let _ = fs::remove_file(&stamp_path);
            if workspace_lock.is_file() {
                fs::copy(&workspace_lock, &link_lock)
                    .context("failed to seed the Bimetal link crate lockfile")?;
            }
            // The link crate's lockfile gains the link crate itself, so only
            // the application's own lockfile can be locked.
            let resolution = Resolution {
                locked: false,
                ..project.resolution
            };
            let package_id = cargo::metadata(&link_manifest, &project.root, resolution)
                .context("failed to resolve the generated Bimetal link crate")?
                .workspace_members
                .first()
                .context("generated Bimetal link crate metadata has no package")?
                .clone();
            if let Some(stamp) = &stamp {
                let record = format!("{stamp}\n{package_id}\n");
                output::persist(&stamp_path, record.as_bytes())?;
            }
            package_id
        }
    };
    Ok(LinkTarget {
        manifest: link_manifest,
        package_id,
    })
}

/// Fingerprint all inputs that determine a synthetic link crate's resolved
/// `Cargo.lock` and package ID.
pub(super) fn resolution_stamp(
    rendered_manifest: &str,
    workspace_lock: &Path,
    configuration: &ConfigFiles,
    resolution: Resolution,
) -> Result<String> {
    let mut fingerprint = output::Fingerprint::new();
    let mut buffer = [0_u8; 64 * 1024];
    fingerprint.add_bytes(b"manifest:");
    fingerprint.add_bytes(rendered_manifest.as_bytes());
    fingerprint.add_bytes(&[0]);
    fingerprint.add_bytes(b"lock:");
    fingerprint.add_file_with_buffer(workspace_lock, &mut buffer)?;
    fingerprint.add_bytes(&[0]);
    for path in configuration.paths() {
        fingerprint.add_input_with_buffer("config:", &path.to_string_lossy(), path, &mut buffer)?;
    }
    fingerprint.add_bytes(&[u8::from(resolution.offline), u8::from(resolution.locked)]);
    Ok(fingerprint.finish())
}

/// Fingerprint all inputs that determine a shared synthetic workspace's
/// resolved `Cargo.lock` and member package IDs.
fn shared_resolution_stamp(
    root_manifest: &str,
    members: &BTreeMap<String, String>,
    workspace_lock: &Path,
    project: &Project,
) -> Result<String> {
    let mut fingerprint = output::Fingerprint::new();
    let mut buffer = [0_u8; 64 * 1024];
    fingerprint.add_bytes(b"workspace:");
    fingerprint.add_bytes(root_manifest.as_bytes());
    fingerprint.add_bytes(&[0]);
    for (name, manifest) in members {
        fingerprint.add_bytes(b"member:");
        fingerprint.add_bytes(name.as_bytes());
        fingerprint.add_bytes(&[0]);
        fingerprint.add_bytes(manifest.as_bytes());
        fingerprint.add_bytes(&[0]);
    }
    fingerprint.add_bytes(b"lock:");
    fingerprint.add_file_with_buffer(workspace_lock, &mut buffer)?;
    fingerprint.add_bytes(&[0]);
    for path in project.configuration.paths() {
        fingerprint.add_input_with_buffer("config:", &path.to_string_lossy(), path, &mut buffer)?;
    }
    fingerprint.add_bytes(&[
        u8::from(project.resolution.offline),
        u8::from(project.resolution.locked),
    ]);
    Ok(fingerprint.finish())
}

/// Return the cached link-crate `package_id` when `link_lock` exists and
/// `stamp_path` matches `expected_stamp`.
#[must_use]
fn cached_package_id(
    stamp_path: &Path,
    link_lock: &Path,
    expected_stamp: Option<&str>,
) -> Option<String> {
    let expected = expected_stamp?;
    if !link_lock.is_file() {
        return None;
    }
    let contents = fs::read_to_string(stamp_path).ok()?;
    let (stamp, rest) = contents.split_once('\n')?;
    if stamp != expected {
        return None;
    }
    let package_id = rest.trim();
    (!package_id.is_empty()).then(|| package_id.to_owned())
}

/// Return the cached member package IDs of a shared synthetic workspace when
/// `link_lock` exists and `stamp_path` matches `expected_stamp`.
#[must_use]
fn cached_workspace_package_ids(
    stamp_path: &Path,
    link_lock: &Path,
    expected_stamp: Option<&str>,
) -> Option<BTreeMap<String, String>> {
    let expected = expected_stamp?;
    if !link_lock.is_file() {
        return None;
    }
    let contents = fs::read_to_string(stamp_path).ok()?;
    let (stamp, rest) = contents.split_once('\n')?;
    if stamp != expected {
        return None;
    }
    let mut ids = BTreeMap::new();
    for line in rest.lines() {
        if line.is_empty() {
            continue;
        }
        let (name, id) = line.split_once('\t')?;
        ids.insert(name.to_owned(), id.to_owned());
    }
    (!ids.is_empty()).then_some(ids)
}

/// Parse the `Cargo.toml` at the root of the workspace.
pub(super) fn read_workspace_manifest(workspace_root: &Path) -> Result<toml::Table> {
    let path = workspace_root.join("Cargo.toml");
    let source =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    toml::from_str(&source).with_context(|| format!("failed to parse {}", path.display()))
}

/// Render the `[package]`, `[lib]`, `[dependencies]`, and
/// `[build-dependencies]` sections of one application's synthetic link crate.
fn render_package_manifest(
    project: &Project,
    package_name: &str,
    features: &TargetFeatures,
) -> Result<String> {
    use std::fmt::Write as _;

    let normal_by_id: HashMap<&str, &UnifiedDependency> = features
        .normal
        .iter()
        .map(|dep| (dep.package_id.as_str(), dep))
        .collect();
    // Cargo forbids declaring the same package ID under two different aliases
    // in one manifest, so normal and build dependencies share one alias per ID.
    let mut alias_by_id: HashMap<&str, String> = HashMap::new();
    alias_by_id.insert(project.bimetal_id.as_str(), "bimetal".to_owned());
    for (index, package) in project.linked_packages.iter().enumerate() {
        alias_by_id.insert(package.id.as_str(), format!("bimetal_application_{index}"));
    }

    let mut manifest = format!(
        "[package]\nname = {}\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[dependencies]\n",
        literal::quoted(package_name)
    );
    match normal_by_id.get(project.bimetal_id.as_str()) {
        Some(unified) => {
            let _ = writeln!(
                manifest,
                "bimetal = {}",
                unified.manifest_table(PackageKey::Omit)
            );
        }
        None => {
            let _ = writeln!(
                manifest,
                "bimetal = {}",
                project.bimetal_dependency.manifest_value()
            );
        }
    }
    for (index, package) in project.linked_packages.iter().enumerate() {
        match normal_by_id.get(package.id.as_str()) {
            Some(unified) => {
                let _ = writeln!(
                    manifest,
                    "bimetal_application_{index} = {}",
                    unified.manifest_table(PackageKey::Include)
                );
            }
            None => {
                let root = package
                    .manifest
                    .parent()
                    .context("linked Cargo manifest has no parent")?;
                let _ = writeln!(
                    manifest,
                    "bimetal_application_{index} = {{ package = {}, path = {} }}",
                    literal::quoted(&package.name),
                    literal::quoted(&root.to_string_lossy())
                );
            }
        }
    }
    let mut unify_index = 0_usize;
    for dep in &features.normal {
        if alias_by_id.contains_key(dep.package_id.as_str()) {
            continue;
        }
        let alias = format!("bimetal_unify_{unify_index}");
        unify_index += 1;
        let _ = writeln!(
            manifest,
            "{alias} = {}",
            dep.manifest_table(PackageKey::Include)
        );
        alias_by_id.insert(dep.package_id.as_str(), alias);
    }
    if !features.build.is_empty() {
        manifest.push_str("\n[build-dependencies]\n");
        let mut build_index = 0_usize;
        for dep in &features.build {
            let alias = match alias_by_id.get(dep.package_id.as_str()) {
                Some(existing) => existing.clone(),
                None => {
                    let alias = format!("bimetal_unify_build_{build_index}");
                    build_index += 1;
                    alias_by_id.insert(dep.package_id.as_str(), alias.clone());
                    alias
                }
            };
            let key_mode = if alias == dep.package {
                PackageKey::Omit
            } else {
                PackageKey::Include
            };
            let _ = writeln!(manifest, "{alias} = {}", dep.manifest_table(key_mode));
        }
    }
    Ok(manifest)
}

/// Render a standalone link crate's manifest: its dependencies, any
/// workspace-unified feature edges for this build kind, and the settings of
/// the application's workspace manifest that decide how they resolve and
/// compile. Cargo reads those only from the root manifest of the workspace it
/// builds, which for a standalone link crate is the link crate's own.
fn render_manifest(
    project: &Project,
    package_name: &str,
    workspace: &toml::Table,
    features: &TargetFeatures,
) -> Result<String> {
    use std::fmt::Write as _;

    let mut manifest = render_package_manifest(project, package_name, features)?;
    let _ = writeln!(
        manifest,
        "\n[workspace]\nresolver = {}",
        literal::quoted(&resolver(workspace))
    );
    let settings = workspace_settings(workspace, &project.workspace_root)?;
    if !settings.is_empty() {
        manifest.push('\n');
        manifest.push_str(
            &toml::to_string(&settings).context("failed to render the workspace settings")?,
        );
    }
    Ok(manifest)
}

/// Return the dependency resolver of a workspace manifest: the configured
/// one, or the default that Cargo derives from the root package's edition.
#[must_use]
pub(super) fn resolver(workspace: &toml::Table) -> String {
    let configured = workspace
        .get("workspace")
        .and_then(|table| table.get("resolver"))
        .or_else(|| workspace.get("package")?.get("resolver"))
        .and_then(toml::Value::as_str);
    if let Some(resolver) = configured {
        return resolver.to_owned();
    }
    // A virtual workspace without a resolver uses the first one.
    let Some(package) = workspace.get("package") else {
        return "1".to_owned();
    };
    let edition = match package.get("edition") {
        Some(toml::Value::String(edition)) => edition.as_str(),
        Some(toml::Value::Table(_)) => workspace
            .get("workspace")
            .and_then(|table| table.get("package")?.get("edition")?.as_str())
            .unwrap_or("2015"),
        _ => "2015",
    };
    match edition {
        "2015" | "2018" => "1",
        "2021" => "2",
        _ => "3",
    }
    .to_owned()
}

/// Copy `[patch]`, `[replace]`, and `[profile]` from the application's
/// workspace manifest. The link crate lives elsewhere, so the relative paths
/// of patches and replacements become absolute.
pub(super) fn workspace_settings(
    workspace: &toml::Table,
    workspace_root: &Path,
) -> Result<toml::Table> {
    let mut settings = toml::Table::new();
    if let Some(toml::Value::Table(patches)) = workspace.get("patch") {
        let mut patches = patches.clone();
        for (_, source) in patches.iter_mut() {
            if let toml::Value::Table(dependencies) = source {
                for (_, dependency) in dependencies.iter_mut() {
                    rebase_path(dependency, workspace_root)?;
                }
            }
        }
        settings.insert("patch".to_owned(), toml::Value::Table(patches));
    }
    if let Some(toml::Value::Table(replacements)) = workspace.get("replace") {
        let mut replacements = replacements.clone();
        for (_, dependency) in replacements.iter_mut() {
            rebase_path(dependency, workspace_root)?;
        }
        settings.insert("replace".to_owned(), toml::Value::Table(replacements));
    }
    if let Some(profiles) = workspace.get("profile") {
        settings.insert("profile".to_owned(), profiles.clone());
    }
    Ok(settings)
}

/// Make a dependency's relative `path` absolute against the workspace root,
/// with `..` resolved the way Cargo resolves it, without following symlinks.
fn rebase_path(dependency: &mut toml::Value, workspace_root: &Path) -> Result<()> {
    let Some(path) = dependency.get_mut("path") else {
        return Ok(());
    };
    let Some(relative) = path.as_str() else {
        return Ok(());
    };
    let absolute = paths::normalized(&workspace_root.join(relative));
    let absolute = absolute
        .to_str()
        .with_context(|| format!("{} is not a UTF-8 path", absolute.display()))?;
    *path = toml::Value::String(absolute.to_owned());
    Ok(())
}

/// Identify a link crate by its checkout-independent workspace-relative config path.
fn link_crate_key(workspace_root: &Path, config_path: &Path) -> Result<u64> {
    let relative = config_path.strip_prefix(workspace_root).with_context(|| {
        format!(
            "bimetal configuration {} is outside Cargo workspace {}",
            config_path.display(),
            workspace_root.display()
        )
    })?;
    let identity = paths::portable(relative)?;
    Ok(hash::fnv1a(identity.as_bytes()))
}

/// Return the directory of a workspace's link crates. Its name hashes the
/// workspace's location, so applications that share a target directory never
/// share a link crate. Every build names it [`LINK_CRATES_NAME`], so the
/// location never reaches an artifact, and every application of a workspace
/// gives its dependencies the same flags.
#[must_use]
pub(super) fn link_crates_directory(target_directory: &Path, workspace_root: &Path) -> PathBuf {
    let key = hash::fnv1a(workspace_root.as_os_str().as_encoded_bytes());
    target_directory
        .join("bimetal")
        .join(format!("link-{key:016x}"))
}

/// Build the workspace-level `--remap-path-prefix` mappings shared by link
/// crates, shared synthetic workspaces, and warmup builds.
pub(super) fn workspace_remaps(
    workspace_root: &Path,
    target_directory: &Path,
    local_packages: &[LocalPackage],
    cargo_home: Option<PathBuf>,
    toolchain: &Toolchain,
    link_crates: PathBuf,
) -> Result<PathRemaps> {
    // Every flag depends only on the workspace, so that its applications
    // share their dependencies' builds.
    let mut remaps = PathRemaps::default();
    // The workspace's files keep their paths relative to it, such as
    // `src/lib.rs`, which panic messages show.
    remaps.insert(workspace_root.to_path_buf(), String::new());
    if let Some(home) = cargo_home {
        remaps.insert(home, "/cargo".to_owned());
    }
    remaps.insert(target_directory.to_path_buf(), "/target".to_owned());
    // With `rust-src` installed, code that the standard library inlines names
    // its local copy of the sources instead of the name it was built with.
    remaps.insert(
        toolchain.library_source_directory()?,
        toolchain.library_source_name(),
    );
    // Path dependencies outside the workspace, such as a Bimetal checkout, by
    // the path that Cargo passes to rustc.
    let mut names = BTreeSet::new();
    for package in local_packages {
        if package.directory.starts_with(workspace_root) {
            continue;
        }
        let mut name = package.name.clone();
        let mut suffix = 1;
        while !names.insert(name.clone()) {
            suffix += 1;
            name = format!("{}-{suffix}", package.name);
        }
        remaps.insert(package.directory.clone(), format!("/source/{name}"));
    }
    remaps.insert(link_crates, LINK_CRATES_NAME.to_owned());
    Ok(remaps)
}

/// Name every local directory that can reach an artifact portably, so the
/// same commit builds the same bytes in any checkout on any machine.
fn path_remaps(
    project: &Project,
    cargo_home: Option<PathBuf>,
    toolchain: &Toolchain,
    link_crates: PathBuf,
    key: u64,
) -> Result<PathRemaps> {
    let mut remaps = workspace_remaps(
        &project.workspace_root,
        &project.target_directory,
        &project.local_packages,
        cargo_home,
        toolchain,
        link_crates,
    )?;
    // Cargo passes rustc the link crate's own sources relative to it, so
    // they need a name that no file of the workspace has.
    remaps.insert_alias(
        PathBuf::from("src"),
        format!("{LINK_CRATES_NAME}/{key:016x}/src"),
    );
    Ok(remaps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_crate_key_is_independent_of_checkout_root() {
        let relative = Path::new("packages/app/bimetal.toml");
        let first_root = Path::new("checkout-a");
        let second_root = Path::new("checkout-b");

        let first =
            link_crate_key(first_root, &first_root.join(relative)).expect("first link crate key");
        let second = link_crate_key(second_root, &second_root.join(relative))
            .expect("second link crate key");

        assert_eq!(first, second);
    }

    #[test]
    fn link_crate_directories_differ_between_workspaces() {
        let target = Path::new("/shared/target");

        let first = link_crates_directory(target, Path::new("/checkouts/first"));
        let second = link_crates_directory(target, Path::new("/checkouts/second"));

        assert_ne!(first, second);
        assert!(first.starts_with("/shared/target/bimetal"));
        assert_eq!(
            first,
            link_crates_directory(target, Path::new("/checkouts/first"))
        );
    }

    #[test]
    fn workspace_settings_keep_patches_profiles_and_the_resolver() {
        let workspace: toml::Table = toml::from_str(
            r#"
            [package]
            name = "app"
            edition = "2021"

            [workspace]

            [patch.crates-io]
            serde = { path = "vendor/serde" }
            itoa = { git = "https://example.com/itoa" }
            absolute = { path = "/elsewhere/absolute" }

            [patch."https://example.com/bimetal"]
            bimetal = { path = "../bimetal/packages/runtime" }

            [replace]
            "ryu:1.0.0" = { path = "vendor/ryu" }

            [profile.release]
            debug = true
            "#,
        )
        .expect("workspace manifest");
        let root = Path::new("/work/app");

        let settings = workspace_settings(&workspace, root).expect("workspace settings");

        assert_eq!(resolver(&workspace), "2");
        // Rebased paths are written with this platform's separators.
        let native = |path: &str| Some(paths::normalized(Path::new(path)).display().to_string());
        let path = |table: &str, source: &str, name: &str| {
            let mut value = &settings[table];
            if !source.is_empty() {
                value = &value[source];
            }
            value[name]
                .get("path")
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
        };
        assert_eq!(
            path("patch", "crates-io", "serde"),
            native("/work/app/vendor/serde")
        );
        assert_eq!(path("patch", "crates-io", "itoa"), None);
        assert_eq!(
            path("patch", "crates-io", "absolute"),
            native("/elsewhere/absolute")
        );
        assert_eq!(
            path("patch", "https://example.com/bimetal", "bimetal"),
            native("/work/bimetal/packages/runtime")
        );
        assert_eq!(
            path("replace", "", "ryu:1.0.0"),
            native("/work/app/vendor/ryu")
        );
        assert_eq!(
            settings["profile"]["release"]["debug"].as_bool(),
            Some(true)
        );
        let rendered = toml::to_string(&settings).expect("render settings");
        assert!(rendered.contains("[patch.crates-io.serde]"), "{rendered}");
    }

    #[test]
    fn resolvers_follow_cargo_defaults() {
        let resolver_of =
            |source: &str| resolver(&toml::from_str(source).expect("workspace manifest"));

        assert_eq!(resolver_of("[workspace]\nresolver = \"2\"\n"), "2");
        assert_eq!(resolver_of("[workspace]\nmembers = []\n"), "1");
        assert_eq!(resolver_of("[package]\nname = \"a\"\n"), "1");
        assert_eq!(resolver_of("[package]\nedition = \"2018\"\n"), "1");
        assert_eq!(resolver_of("[package]\nedition = \"2024\"\n"), "3");
        assert_eq!(
            resolver_of(
                "[package]\nedition.workspace = true\n[workspace.package]\nedition = \"2021\"\n"
            ),
            "2"
        );
        assert_eq!(
            resolver_of("[package]\nedition = \"2024\"\nresolver = \"1\"\n"),
            "1"
        );
        assert!(
            workspace_settings(&toml::Table::new(), Path::new("/a"))
                .expect("empty settings")
                .is_empty()
        );
    }
}
