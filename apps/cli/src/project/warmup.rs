//! Pre-compiling third-party dependencies for Bimetal's synthetic link crates.
//!
//! `bimetal warmup` compiles external (non-workspace) crates with the exact
//! `RUSTC_WRAPPER`, path remaps, target/profile flags, and unified features
//! that `bimetal build` uses, leaving workspace crates unbuilt and `bimetal.toml`
//! untouched for Docker dependency layer caching.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use anyhow::{Context, Result, bail};

use crate::cargo::{self, ConfigFiles, Jobserver, Package as CargoPackage, Resolution};
use crate::config::{Config, WorkspaceFeatures, WorkspaceSettings};
use crate::literal;
use crate::output;

use super::compile::{Compilation, CompileKind, CompileRequest, Warnings, WasmOptimization};
use super::link;
use super::packages::{self, BimetalDependency, MetadataIndex};
use super::reports::WarmupReport;
use super::snapshot::{Project, WorkspaceSession};
use super::unify::{self, PackageKey, TargetFeatures, UnifiedDependency};

/// Options controlling `bimetal warmup`.
#[derive(Clone, Debug, Default)]
pub(crate) struct WarmupOptions {
    /// Specific Cargo workspace package names to narrow warmup to (from
    /// `-p`/`--package`) without requiring `bimetal.toml`.
    pub(crate) packages: Vec<String>,
    /// Specific build targets to warm (`python`, `wasm`, `node`, `discovery`).
    /// When empty, Bimetal infers targets from the resolved applications or
    /// `[workspace.metadata.bimetal]`.
    pub(crate) only: Vec<CompileKind>,
    /// Warm the `--fast` WebAssembly cache instead of the release Wasm cache.
    pub(crate) fast: bool,
}

/// Target scope resolved for one warmup compilation.
struct WarmupScope<'meta> {
    kind: CompileKind,
    /// Workspace packages whose Cargo graph resolves unified features.
    unify_roots: Vec<&'meta CargoPackage>,
    /// Subset of workspace packages whose reachable third-party crates are
    /// warmed.
    filter_roots: Vec<&'meta CargoPackage>,
}

/// Pre-compile third-party dependencies for the workspace or selected
/// applications without compiling workspace crates or modifying `bimetal.toml`.
pub(crate) fn warmup(
    session: &mut WorkspaceSession,
    configs: &[Config],
    options: &WarmupOptions,
) -> Result<WarmupReport> {
    let resolution = session.resolution();
    let configuration = session.configuration().clone();
    let working_dir = session.root().to_path_buf();
    let toolchain = session.toolchain()?;
    let host = toolchain.host().to_owned();

    let workspace_root = session.metadata().workspace_root.clone();
    let target_directory = session.metadata().target_directory.clone();
    let workspace_manifest = link::read_workspace_manifest(&workspace_root)?;
    let workspace_settings =
        WorkspaceSettings::from_manifest(&workspace_root, &workspace_manifest)?;

    // Resolve projects when explicit configs were given or when the workspace
    // does not declare `[workspace.metadata.bimetal]` `features = "workspace"`.
    let projects: Vec<Project> = if !configs.is_empty() {
        let mut resolved = Vec::with_capacity(configs.len());
        for config in configs {
            resolved.push(session.resolve_config(config.clone())?);
        }
        resolved
    } else {
        Vec::new()
    };

    let index = MetadataIndex::new(session.metadata());
    let scopes = select_warmup_scopes(
        &index,
        &workspace_settings,
        &projects,
        &options.packages,
        &options.only,
    )?;
    if scopes.is_empty() {
        bail!("no build targets selected to warm up");
    }

    // Collect every participating root package to resolve the shared `bimetal`
    // dependency once.
    let all_roots: Vec<&CargoPackage> = {
        let mut seen = BTreeSet::new();
        let mut list = Vec::new();
        for scope in &scopes {
            for package in &scope.unify_roots {
                if seen.insert(package.id.as_str()) {
                    list.push(*package);
                }
            }
        }
        list
    };
    let (bimetal_dependency, bimetal_id) = resolve_warmup_bimetal(&index, &all_roots)?;

    // Resolve external dependency graphs in parallel across the selected kinds.
    let resolved_targets: Vec<(CompileKind, TargetFeatures)> =
        thread::scope(|scope| -> Result<_> {
            let handles: Vec<_> = scopes
                .iter()
                .map(|warmup_scope| {
                    let index = &index;
                    let workspace_manifest = &workspace_manifest;
                    let configuration = &configuration;
                    let bimetal_dependency = &bimetal_dependency;
                    let bimetal_id = bimetal_id.as_str();
                    let host = host.as_str();
                    let kind = warmup_scope.kind;
                    let unify_roots = &warmup_scope.unify_roots;
                    let filter_roots = &warmup_scope.filter_roots;
                    scope.spawn(move || {
                        let features = unify::resolve_external_dependencies(
                            index,
                            workspace_manifest,
                            configuration,
                            bimetal_dependency,
                            bimetal_id,
                            host,
                            unify_roots,
                            filter_roots,
                            kind,
                            resolution,
                        )?;
                        Ok::<_, anyhow::Error>((kind, features))
                    })
                })
                .collect();
            let mut out = Vec::with_capacity(handles.len());
            for handle in handles {
                out.push(
                    handle
                        .join()
                        .expect("warmup dependency resolution thread panicked")?,
                );
            }
            Ok(out)
        })?;

    let link_crates = link::link_crates_directory(&target_directory, &workspace_root);
    let local_packages = index.local_packages().to_vec();
    let remaps = link::workspace_remaps(
        &workspace_root,
        &target_directory,
        &local_packages,
        cargo::home(&working_dir),
        &toolchain,
        link_crates.clone(),
    )?;
    let remap_flags = remaps.flags()?;
    let rustc_wrapper = configuration
        .tool(&working_dir, "rustc-wrapper")
        .filter(|wrapper| !wrapper.as_os_str().is_empty());

    let mut distinct_packages = BTreeSet::new();
    let mut manifests: Vec<(CompileKind, PathBuf)> = Vec::with_capacity(resolved_targets.len());
    for (kind, features) in &resolved_targets {
        for dep in features.normal.iter().chain(&features.build) {
            distinct_packages.insert(dep.package_id.clone());
        }
        let manifest = prepare_warmup_manifest(
            &workspace_root,
            &workspace_manifest,
            &link_crates,
            &working_dir,
            &configuration,
            resolution,
            &bimetal_dependency,
            &bimetal_id,
            *kind,
            features,
        )?;
        manifests.push((*kind, manifest));
    }

    let labels: Vec<&str> = manifests.iter().map(|(kind, _)| kind.label()).collect();
    eprintln!(
        "Warming {} third-party crates: {}",
        distinct_packages.len(),
        labels.join(", ")
    );

    let wasm_opt = if options.fast {
        WasmOptimization::Fast
    } else {
        WasmOptimization::Release
    };
    let budget = cargo::jobserver::resolve_budget(&configuration).max(1);
    let mut warnings = Warnings::default();

    for chunk in manifests.chunks(budget) {
        let jobserver = Jobserver::for_batch(&configuration, chunk.len())?;
        let mut running = Vec::with_capacity(chunk.len());
        for (kind, manifest) in chunk {
            let compilation = Compilation::start_request(
                CompileRequest {
                    manifest,
                    working_dir: &working_dir,
                    target_directory: &target_directory,
                    link_crates: &link_crates,
                    host: &host,
                    resolution,
                    remaps: remaps.clone(),
                    remap_flags: &remap_flags,
                    rustc_wrapper: rustc_wrapper.as_deref(),
                    kind: *kind,
                    wasm_opt,
                    targets: Vec::new(),
                },
                &jobserver,
            )?;
            running.push(compilation);
        }
        for compilation in running {
            compilation.finish_warmup(&mut warnings)?;
        }
    }

    Ok(WarmupReport {
        targets: manifests.iter().map(|(kind, _)| kind.cli_name()).collect(),
        packages: distinct_packages.len(),
    })
}

/// Determine which [`CompileKind`]s, feature-unification roots, and narrowed
/// filter roots to warm up.
fn select_warmup_scopes<'meta>(
    index: &MetadataIndex<'meta>,
    workspace_settings: &WorkspaceSettings,
    projects: &[Project],
    packages: &[String],
    only: &[CompileKind],
) -> Result<Vec<WarmupScope<'meta>>> {
    let members_by_name: HashMap<&str, &'meta CargoPackage> = index
        .metadata
        .workspace_members
        .iter()
        .filter_map(|id| index.package_by_id(id))
        .map(|package| (package.name.as_str(), package))
        .collect();

    if workspace_settings.features == WorkspaceFeatures::Workspace {
        let native_unify = resolve_named_members(
            &members_by_name,
            &workspace_settings.applications,
            &index.metadata.workspace_root,
        )?;
        let wasm_unify = resolve_named_members(
            &members_by_name,
            &workspace_settings.wasm,
            &index.metadata.workspace_root,
        )?;

        let apps_set: BTreeSet<&str> = workspace_settings
            .applications
            .iter()
            .map(String::as_str)
            .collect();
        let wasm_set: BTreeSet<&str> = workspace_settings.wasm.iter().map(String::as_str).collect();
        let root_manifest = index.metadata.workspace_root.join("Cargo.toml");

        if !packages.is_empty() {
            let selected =
                resolve_cli_packages(&members_by_name, packages, &index.metadata.workspace_root)?;
            for package in &selected {
                if !apps_set.contains(package.name.as_str()) {
                    bail!(
                        "package `{}` is not listed in `[workspace.metadata.bimetal].applications` of {}",
                        package.name,
                        root_manifest.display()
                    );
                }
            }
            let selected_wasm: Vec<&'meta CargoPackage> = selected
                .iter()
                .copied()
                .filter(|package| wasm_set.contains(package.name.as_str()))
                .collect();
            let kinds = if !only.is_empty() {
                dedup_kinds(only)
            } else {
                let mut inferred = vec![CompileKind::Python];
                if !selected_wasm.is_empty() {
                    inferred.push(CompileKind::Wasm);
                }
                inferred
            };
            let mut scopes = Vec::with_capacity(kinds.len());
            for kind in kinds {
                let (unify_roots, filter_roots) = match kind {
                    CompileKind::Wasm => {
                        if wasm_unify.is_empty() {
                            bail!(
                                "`bimetal warmup --only wasm` requires `[workspace.metadata.bimetal].wasm` to list at least one package"
                            );
                        }
                        if selected_wasm.is_empty() {
                            bail!(
                                "none of the selected `--package` crates are listed in `[workspace.metadata.bimetal].wasm`"
                            );
                        }
                        (wasm_unify.clone(), selected_wasm.clone())
                    }
                    CompileKind::Discovery | CompileKind::Python | CompileKind::Native => {
                        (native_unify.clone(), selected.clone())
                    }
                };
                scopes.push(WarmupScope {
                    kind,
                    unify_roots,
                    filter_roots,
                });
            }
            return Ok(scopes);
        }

        if !projects.is_empty() {
            let kinds = if !only.is_empty() {
                dedup_kinds(only)
            } else {
                inferred_project_kinds(projects)
            };
            let mut scopes = Vec::new();
            for kind in kinds {
                let filter_roots = project_packages_for_kind(index, projects, kind);
                if filter_roots.is_empty() {
                    if !only.is_empty() {
                        bail!(
                            "no selected application enables the {} target",
                            kind.label()
                        );
                    }
                    continue;
                }
                let unify_roots = match kind {
                    CompileKind::Wasm => {
                        if wasm_unify.is_empty() {
                            bail!(
                                "`bimetal warmup --only wasm` requires `[workspace.metadata.bimetal].wasm` to list at least one package"
                            );
                        }
                        for package in &filter_roots {
                            if !wasm_set.contains(package.name.as_str()) {
                                bail!(
                                    "package `{}` is not listed in `[workspace.metadata.bimetal].wasm` of {}",
                                    package.name,
                                    root_manifest.display()
                                );
                            }
                        }
                        wasm_unify.clone()
                    }
                    CompileKind::Discovery | CompileKind::Python | CompileKind::Native => {
                        for package in &filter_roots {
                            if !apps_set.contains(package.name.as_str()) {
                                bail!(
                                    "package `{}` is not listed in `[workspace.metadata.bimetal].applications` of {}",
                                    package.name,
                                    root_manifest.display()
                                );
                            }
                        }
                        native_unify.clone()
                    }
                };
                scopes.push(WarmupScope {
                    kind,
                    unify_roots,
                    filter_roots,
                });
            }
            return Ok(scopes);
        }

        let kinds: Vec<CompileKind> = if !only.is_empty() {
            dedup_kinds(only)
        } else {
            let mut inferred = vec![CompileKind::Python];
            if !wasm_unify.is_empty() {
                inferred.push(CompileKind::Wasm);
            }
            inferred
        };
        let mut scopes = Vec::with_capacity(kinds.len());
        for kind in kinds {
            let roots = match kind {
                CompileKind::Wasm => {
                    if wasm_unify.is_empty() {
                        bail!(
                            "`bimetal warmup --only wasm` requires `[workspace.metadata.bimetal].wasm` to list at least one package"
                        );
                    }
                    wasm_unify.clone()
                }
                CompileKind::Discovery | CompileKind::Python | CompileKind::Native => {
                    native_unify.clone()
                }
            };
            scopes.push(WarmupScope {
                kind,
                unify_roots: roots.clone(),
                filter_roots: roots,
            });
        }
        return Ok(scopes);
    }

    if !packages.is_empty() {
        let selected =
            resolve_cli_packages(&members_by_name, packages, &index.metadata.workspace_root)?;
        let kinds = if !only.is_empty() {
            dedup_kinds(only)
        } else {
            vec![CompileKind::Python]
        };
        let scopes = kinds
            .into_iter()
            .map(|kind| WarmupScope {
                kind,
                unify_roots: selected.clone(),
                filter_roots: selected.clone(),
            })
            .collect();
        return Ok(scopes);
    }

    if projects.is_empty() {
        bail!(
            "cannot determine packages to warm up: pass `--config`, `--workspace`, or `--package`, or configure `[workspace.metadata.bimetal]` with `features = \"workspace\"`"
        );
    }

    let kinds = if !only.is_empty() {
        dedup_kinds(only)
    } else {
        inferred_project_kinds(projects)
    };
    let mut scopes = Vec::new();
    for kind in kinds {
        let roots = project_packages_for_kind(index, projects, kind);
        if roots.is_empty() {
            if !only.is_empty() {
                bail!(
                    "no selected application enables the {} target",
                    kind.label()
                );
            }
            continue;
        }
        scopes.push(WarmupScope {
            kind,
            unify_roots: roots.clone(),
            filter_roots: roots,
        });
    }
    Ok(scopes)
}

/// Collect the linked workspace Cargo packages of every project in `projects`
/// that enables `kind`.
fn project_packages_for_kind<'meta>(
    index: &MetadataIndex<'meta>,
    projects: &[Project],
    kind: CompileKind,
) -> Vec<&'meta CargoPackage> {
    let mut by_id: BTreeMap<&str, &'meta CargoPackage> = BTreeMap::new();
    for project in projects {
        let matches_kind = match kind {
            CompileKind::Discovery => true,
            CompileKind::Python => project.python.is_some(),
            CompileKind::Wasm => project.builds_wasm(),
            CompileKind::Native => project.native_kinds().contains(&CompileKind::Native),
        };
        if !matches_kind {
            continue;
        }
        for linked in &project.linked_packages {
            if let Some(package) = index.package_by_id(&linked.id) {
                by_id.insert(package.id.as_str(), package);
            }
        }
    }
    by_id.into_values().collect()
}

/// Resolve workspace member names passed to `--package`.
fn resolve_cli_packages<'meta>(
    members_by_name: &HashMap<&str, &'meta CargoPackage>,
    names: &[String],
    workspace_root: &Path,
) -> Result<Vec<&'meta CargoPackage>> {
    let mut seen = BTreeSet::new();
    let mut resolved = Vec::with_capacity(names.len());
    for name in names {
        let package = members_by_name
            .get(name.as_str())
            .copied()
            .with_context(|| {
                format!(
                    "`--package {name}` is not a member of the Cargo workspace at {}",
                    workspace_root.join("Cargo.toml").display()
                )
            })?;
        if seen.insert(package.id.as_str()) {
            resolved.push(package);
        }
    }
    Ok(resolved)
}

/// Resolve workspace member names from `[workspace.metadata.bimetal]`.
fn resolve_named_members<'meta>(
    members_by_name: &HashMap<&str, &'meta CargoPackage>,
    names: &[String],
    workspace_root: &Path,
) -> Result<Vec<&'meta CargoPackage>> {
    let mut resolved = Vec::with_capacity(names.len());
    for name in names {
        let package = members_by_name.get(name.as_str()).copied().with_context(|| {
            format!(
                "`{name}` in `[workspace.metadata.bimetal]` of {} is not a member of this Cargo workspace",
                workspace_root.join("Cargo.toml").display()
            )
        })?;
        resolved.push(package);
    }
    Ok(resolved)
}

/// Infer default warmup targets from resolved projects.
#[must_use]
fn inferred_project_kinds(projects: &[Project]) -> Vec<CompileKind> {
    let mut kinds = BTreeSet::new();
    for project in projects {
        if project.python.is_some() {
            kinds.insert(CompileKind::Python);
        }
        if project.builds_wasm() {
            kinds.insert(CompileKind::Wasm);
        }
        if project.native_kinds().contains(&CompileKind::Native) {
            kinds.insert(CompileKind::Native);
        }
    }
    if kinds.is_empty() {
        kinds.insert(CompileKind::Discovery);
    }
    kinds.into_iter().collect()
}

/// Preserve order while removing duplicate `CompileKind`s.
#[must_use]
fn dedup_kinds(kinds: &[CompileKind]) -> Vec<CompileKind> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(kinds.len());
    for &kind in kinds {
        if seen.insert(kind) {
            out.push(kind);
        }
    }
    out
}

/// Resolve the shared `bimetal` runtime dependency and package ID across
/// `roots`.
fn resolve_warmup_bimetal(
    index: &MetadataIndex<'_>,
    roots: &[&CargoPackage],
) -> Result<(BimetalDependency, String)> {
    let bimetal_dependency = packages::resolve_bimetal_dependency(index, roots)?;
    let primary = roots
        .first()
        .copied()
        .context("warmup requires at least one participating Cargo package")?;
    let bimetal_id = packages::direct_bimetal_id(index, primary)?
        .context("participating Bimetal package has no direct `bimetal` dependency")?;
    Ok((bimetal_dependency, bimetal_id))
}

/// Materialize and resolve the synthetic warmup crate (`src/lib.rs`, optional
/// `build.rs`, `Cargo.toml`, and cached `Cargo.lock`) for `kind`.
#[allow(clippy::too_many_arguments)]
fn prepare_warmup_manifest(
    workspace_root: &Path,
    workspace_manifest: &toml::Table,
    link_crates: &Path,
    working_dir: &Path,
    configuration: &ConfigFiles,
    resolution: Resolution,
    bimetal_dependency: &BimetalDependency,
    bimetal_id: &str,
    kind: CompileKind,
    features: &TargetFeatures,
) -> Result<PathBuf> {
    use std::fmt::Write as _;

    let root = link_crates.join("warmup").join(link::kind_subdir(kind));
    output::persist(
        &root.join("src").join("lib.rs"),
        b"// Synthetic third-party warmup crate.\n",
    )?;
    let build_script = root.join("build.rs");
    if features.build.is_empty() {
        let _ = fs::remove_file(&build_script);
    } else {
        // Cargo compiles `[build-dependencies]` only when a package has a build script.
        output::persist(
            &build_script,
            b"fn main() {\n    println!(\"cargo:rerun-if-changed=build.rs\");\n}\n",
        )?;
    }

    let normal_by_id: HashMap<&str, &UnifiedDependency> = features
        .normal
        .iter()
        .map(|dep| (dep.package_id.as_str(), dep))
        .collect();
    let mut alias_by_id: HashMap<&str, String> = HashMap::new();
    alias_by_id.insert(bimetal_id, "bimetal".to_owned());

    let mut manifest = String::from(
        "[package]\nname = \"bimetal-warmup\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[lib]\ncrate-type = [\"rlib\"]\n\n[dependencies]\n",
    );
    match normal_by_id.get(bimetal_id) {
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
                bimetal_dependency.manifest_value()
            );
        }
    }
    let mut normal_index = 0_usize;
    for dep in &features.normal {
        if alias_by_id.contains_key(dep.package_id.as_str()) {
            continue;
        }
        let alias = format!("bimetal_warmup_{normal_index}");
        normal_index += 1;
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
                    let alias = format!("bimetal_warmup_build_{build_index}");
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
    let _ = writeln!(
        manifest,
        "\n[workspace]\nresolver = {}",
        literal::quoted(&link::resolver(workspace_manifest))
    );
    let settings = link::workspace_settings(workspace_manifest, workspace_root)?;
    if !settings.is_empty() {
        manifest.push('\n');
        manifest.push_str(
            &toml::to_string(&settings).context("failed to render the workspace settings")?,
        );
    }

    let manifest_path = root.join("Cargo.toml");
    output::persist(&manifest_path, manifest.as_bytes())?;

    let workspace_lock = workspace_root.join("Cargo.lock");
    let link_lock = root.join("Cargo.lock");
    let stamp_path = root.join(".bimetal-resolved");
    let stamp = if workspace_lock.is_file() {
        Some(link::resolution_stamp(
            &manifest,
            &workspace_lock,
            configuration,
            resolution,
        )?)
    } else {
        None
    };
    let cache_hit = stamp.as_deref().is_some_and(|expected| {
        link_lock.is_file()
            && fs::read_to_string(&stamp_path)
                .ok()
                .is_some_and(|stored| stored.trim() == expected)
    });
    if !cache_hit {
        let _ = fs::remove_file(&stamp_path);
        if workspace_lock.is_file() {
            fs::copy(&workspace_lock, &link_lock)
                .context("failed to seed the Bimetal warmup lockfile")?;
        }
        let seed_resolution = Resolution {
            locked: false,
            ..resolution
        };
        let _ = cargo::metadata(&manifest_path, working_dir, seed_resolution)
            .context("failed to resolve the Bimetal warmup manifest")?;
        if let Some(stamp) = &stamp {
            output::persist(&stamp_path, format!("{stamp}\n").as_bytes())?;
        }
    }
    Ok(manifest_path)
}
