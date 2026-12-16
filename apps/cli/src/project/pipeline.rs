//! The build and `check` steps for one or more applications.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::{iter, panic, slice, thread};

use anyhow::{Context, Result, bail};

use crate::cargo::dep_info::Reads;
use crate::cargo::{self, ConfigFiles, Jobserver};
use crate::config::{Backend, Config, Exports, Host, HostPackage, WorkspaceFeatures};
use crate::contract::Contract;
use crate::dependencies::HostDependencies;
use crate::namespaces::NamespaceRule;
use crate::output::{self, InstalledNative, LocalInputs, Sources, StagedTree};
use crate::problems::{self, Subject};
use crate::python;
use crate::typescript;

use super::checkout::{self, WorkspaceCache};
use super::compile::{
    Built, Compilation, CompileKind, CompileRequest, CompileTarget, Warnings, WasmOptimization,
};
use super::link::{self, LinkCrate, SharedWorkspace};
use super::packages::BimetalDependency;
use super::reports::{self, BuildReport, BuildStatus, CheckReport};
use super::snapshot::{self, Project, WorkspaceSession};
use super::{discovery, exports, validation};

/// Options controlling `bimetal build`.
#[derive(Clone, Debug, Default)]
pub(crate) struct BuildOptions {
    /// Compile everything even when fingerprints match.
    pub(crate) force: bool,
    /// Use fast local optimization (`opt-level = 1`, no LTO) for WebAssembly
    /// builds without updating `[generated]` in `bimetal.toml`.
    pub(crate) fast: bool,
    /// Optional subset of host targets to build (`python`, `wasm`, `node`).
    /// When empty, every target enabled by `bimetal.toml` is built.
    pub(crate) only: Vec<CompileKind>,
}

/// How `--only` filters apply when resolving one or many applications.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetFilterMode {
    /// Every requested `--only` target must be enabled by the application.
    Strict,
    /// Skip workspace applications that enable none of the requested targets,
    /// failing only when no application in the workspace matches.
    Workspace,
}

/// Generated packages staged in memory.
struct StagedOutput {
    /// The staged files for every rendered host.
    tree: StagedTree,
    /// The files of the checkout that the WebAssembly build, or discovery
    /// without one, read, which the source fingerprint covers.
    inputs: Vec<String>,
    /// What each build read.
    reads: Vec<Reads>,
    /// The packages that the generated code imports.
    dependencies: HostDependencies,
    /// What the applications that depend on this one import from it.
    exports: Exports,
}

/// Selected host targets for one application build.
struct SelectedTargets {
    hosts: Vec<Host>,
    native_kinds: Vec<CompileKind>,
    builds_wasm: bool,
    skipped_enabled_host: bool,
}

/// Compiled artifacts indexed by `(application index, build target)`.
type BuiltMap = HashMap<(usize, CompileKind), Built>;

/// Build plan computed for one application within a topological wave.
enum AppBuildPlan {
    /// Skipped under `--workspace --only ...` because no enabled host matched.
    Skipped,
    /// Fingerprints and native artifacts are already current.
    Unchanged(BuildReport),
    /// Generated files are current; only native artifacts need recompiling.
    NativeOnly {
        sources: Sources,
        native_features: Option<String>,
        native_kinds: Vec<CompileKind>,
        partial: bool,
    },
    /// Contract discovery, code generation, and target builds are needed.
    Full {
        config: Box<Config>,
        sources: Sources,
        native_features: Option<String>,
        selected: SelectedTargets,
        discovery_kind: CompileKind,
        partial: bool,
    },
}

/// Plan for one Cargo invocation within a wave (either one standalone link
/// crate or one shared synthetic workspace for several apps).
struct BatchJob {
    kind: CompileKind,
    app_indices: Vec<usize>,
    source: BatchSource,
}

enum BatchSource {
    Single { app_index: usize, link: LinkCrate },
    Shared { workspace: SharedWorkspace },
}

/// Generate, validate, and publish the packages of one application, and
/// install this platform's native artifacts.
pub(crate) fn build(project: &Project, options: &BuildOptions) -> Result<BuildReport> {
    let mut cache = WorkspaceCache::default();
    let mut reports = build_wave(
        slice::from_ref(project),
        &mut cache,
        options,
        TargetFilterMode::Strict,
    )?;
    reports
        .pop()
        .flatten()
        .context("single-application build produced no report")
}

/// Build multiple applications in topological dependency order, sharing one
/// [`WorkspaceSession`], one [`Jobserver`], and (when `features = "workspace"`
/// is enabled) one synthetic Cargo workspace per build kind within each wave.
pub(crate) fn build_many(
    session: &mut WorkspaceSession,
    configs: Vec<Config>,
    options: &BuildOptions,
    filter_mode: TargetFilterMode,
) -> Result<Vec<BuildReport>> {
    let order: HashMap<PathBuf, usize> = configs
        .iter()
        .enumerate()
        .map(|(index, config)| (config.path.clone(), index))
        .collect();
    let waves = snapshot::topological_waves(configs)?;
    let mut results: Vec<(usize, BuildReport)> = Vec::new();
    for (wave_index, wave_configs) in waves.into_iter().enumerate() {
        if wave_index > 0 {
            session.clear_resolved_dependencies();
        }
        let mut projects = Vec::with_capacity(wave_configs.len());
        for config in wave_configs {
            projects.push(session.resolve_config(config)?);
        }
        let wave_reports = build_wave(
            &projects,
            session.workspace_cache_mut(),
            options,
            filter_mode,
        )?;
        for (project, report) in projects.iter().zip(wave_reports) {
            if let Some(report) = report
                && let Some(&position) = order.get(project.config_path())
            {
                results.push((position, report));
            }
        }
    }
    if results.is_empty() && !options.only.is_empty() {
        let names: Vec<&str> = options.only.iter().map(|kind| kind.cli_name()).collect();
        bail!(
            "no workspace application enables any of the requested targets: {}",
            names.join(", ")
        );
    }
    results.sort_by_key(|(position, _)| *position);
    Ok(results.into_iter().map(|(_, report)| report).collect())
}

/// Verify that every owned output of one application matches its Rust sources.
pub(crate) fn check(project: &Project, rebuild: bool) -> Result<CheckReport> {
    let mut cache = WorkspaceCache::default();
    let mut reports = check_wave(slice::from_ref(project), &mut cache, rebuild)?;
    reports
        .pop()
        .context("single-application check produced no report")
}

/// Verify multiple applications sharing one [`WorkspaceSession`], one
/// [`WorkspaceCache`], and (when rebuilding dirty applications) one shared
/// [`Jobserver`] and synthetic Cargo workspace.
pub(crate) fn check_many(
    session: &mut WorkspaceSession,
    configs: Vec<Config>,
    rebuild: bool,
) -> Result<Vec<CheckReport>> {
    let mut projects = Vec::with_capacity(configs.len());
    for config in configs {
        projects.push(session.resolve_config(config)?);
    }
    check_wave(&projects, session.workspace_cache_mut(), rebuild)
}

/// Execute one topological wave of application builds, returning one entry per
/// project (`None` when skipped by `--workspace --only`).
fn build_wave(
    projects: &[Project],
    cache: &mut WorkspaceCache,
    options: &BuildOptions,
    filter_mode: TargetFilterMode,
) -> Result<Vec<Option<BuildReport>>> {
    let multi = projects.len() > 1;
    let _locks = lock_projects(projects)?;

    let mut plans: Vec<AppBuildPlan> = Vec::with_capacity(projects.len());
    for project in projects {
        let plan = with_app_context(
            plan_app_build(project, cache, options, filter_mode),
            project,
            multi,
        )?;
        plans.push(plan);
    }

    // Collect every `(app_index, CompileKind)` needed across the wave.
    let mut needed_by_kind: BTreeMap<CompileKind, Vec<usize>> = BTreeMap::new();
    for (index, plan) in plans.iter().enumerate() {
        match plan {
            AppBuildPlan::Skipped | AppBuildPlan::Unchanged(_) => {}
            AppBuildPlan::NativeOnly { native_kinds, .. } => {
                for &kind in native_kinds {
                    needed_by_kind.entry(kind).or_default().push(index);
                }
            }
            AppBuildPlan::Full {
                selected,
                discovery_kind,
                ..
            } => {
                let mut kinds = BTreeSet::new();
                kinds.insert(*discovery_kind);
                if selected.builds_wasm {
                    kinds.insert(CompileKind::Wasm);
                }
                for &kind in &selected.native_kinds {
                    kinds.insert(kind);
                }
                for kind in kinds {
                    needed_by_kind.entry(kind).or_default().push(index);
                }
            }
        }
    }

    if needed_by_kind.is_empty() {
        return Ok(plans
            .into_iter()
            .map(|plan| match plan {
                AppBuildPlan::Unchanged(report) => Some(report),
                _ => None,
            })
            .collect());
    }

    let wasm_opt = if options.fast {
        WasmOptimization::Fast
    } else {
        WasmOptimization::Release
    };
    let jobs = prepare_batch_jobs(projects, &needed_by_kind)?;
    announce_wave(projects, &needed_by_kind);

    let first_dirty = needed_by_kind
        .values()
        .flatten()
        .next()
        .copied()
        .expect("needed_by_kind is non-empty");
    let (mut built_map, (mut pre_staged, fallback_apps)) = run_wave_jobs(
        projects,
        &projects[first_dirty].configuration,
        &jobs,
        wasm_opt,
        |built_map| {
            let mut staged = HashMap::new();
            let mut fallbacks = Vec::new();
            for (index, (project, plan)) in projects.iter().zip(&plans).enumerate() {
                if let AppBuildPlan::Full {
                    config,
                    selected,
                    discovery_kind,
                    ..
                } = plan
                {
                    let discovery_built = built_map
                        .get(&(index, *discovery_kind))
                        .expect("discovery artifact finished before Wasm");
                    match with_app_context(
                        prepare_pre_wasm_stage(project, config, selected, discovery_built),
                        project,
                        multi,
                    )? {
                        PreWasmOutcome::Ready(stage) => {
                            staged.insert(index, stage);
                        }
                        PreWasmOutcome::FallbackDiscovery(error) => {
                            fallbacks.push((index, error));
                        }
                    }
                }
            }
            Ok((staged, fallbacks))
        },
    )?;

    if !fallback_apps.is_empty() {
        let mut fallback_indices = Vec::with_capacity(fallback_apps.len());
        for (index, error) in fallback_apps {
            eprintln!(
                "note: could not load {} Python extension for contract discovery ({error:#}); falling back to contract discovery",
                projects[index].package_name
            );
            fallback_indices.push(index);
        }
        let mut fallback_needed = BTreeMap::new();
        fallback_needed.insert(CompileKind::Discovery, fallback_indices.clone());
        let fallback_jobs = prepare_batch_jobs(projects, &fallback_needed)?;
        announce_wave(projects, &fallback_needed);
        let fallback_refs: Vec<&BatchJob> = fallback_jobs.iter().collect();
        let configuration = &projects[fallback_indices[0]].configuration;
        let budget = cargo::jobserver::resolve_budget(configuration).max(1);
        let mut warnings = Warnings::default();
        run_job_chunks(
            projects,
            configuration,
            &fallback_refs,
            wasm_opt,
            budget,
            &mut warnings,
            &mut built_map,
        )?;
        for index in fallback_indices {
            if let AppBuildPlan::Full {
                config,
                selected,
                discovery_kind,
                ..
            } = &mut plans[index]
            {
                *discovery_kind = CompileKind::Discovery;
                let project = &projects[index];
                let discovery_built = built_map
                    .get(&(index, CompileKind::Discovery))
                    .expect("fallback discovery build finished");
                let PreWasmOutcome::Ready(stage) = with_app_context(
                    prepare_pre_wasm_stage(project, config, selected, discovery_built),
                    project,
                    multi,
                )?
                else {
                    unreachable!("CompileKind::Discovery never returns PythonLoadFailed");
                };
                pre_staged.insert(index, stage);
            }
        }
    }

    let mut reports = Vec::with_capacity(projects.len());
    for (index, (project, plan)) in projects.iter().zip(plans).enumerate() {
        match plan {
            AppBuildPlan::Skipped => reports.push(None),
            AppBuildPlan::Unchanged(report) => reports.push(Some(report)),
            AppBuildPlan::NativeOnly {
                sources,
                native_features,
                native_kinds,
                partial,
                ..
            } => {
                let built: Vec<Built> = native_kinds
                    .iter()
                    .map(|kind| {
                        built_map
                            .remove(&(index, *kind))
                            .expect("planned native artifact was compiled")
                    })
                    .collect();
                with_app_context(
                    finish_native_only(
                        project,
                        &sources,
                        native_features.as_deref(),
                        built,
                        partial,
                    ),
                    project,
                    multi,
                )?;
                let config = current_config(project)?;
                reports.push(Some(BuildReport::new(
                    project,
                    BuildStatus::Ok,
                    partial,
                    &config.generated,
                )?));
            }
            AppBuildPlan::Full {
                sources,
                native_features,
                selected,
                discovery_kind,
                partial,
                ..
            } => {
                let stage = pre_staged
                    .remove(&index)
                    .expect("pre-wasm stage ran for full build");
                let report = with_app_context(
                    finish_full_build(
                        project,
                        &sources,
                        native_features.as_deref(),
                        &selected,
                        discovery_kind,
                        partial,
                        index,
                        *stage,
                        &mut built_map,
                    ),
                    project,
                    multi,
                )?;
                reports.push(Some(report));
            }
        }
    }
    Ok(reports)
}

/// Execute `bimetal check` for one or more projects sharing one workspace
/// cache, jobserver, and (when rebuilding multiple apps with workspace
/// features) one shared synthetic workspace.
fn check_wave(
    projects: &[Project],
    cache: &mut WorkspaceCache,
    rebuild: bool,
) -> Result<Vec<CheckReport>> {
    let multi = projects.len() > 1;
    let _locks = lock_projects(projects)?;

    struct DirtyCheck {
        config: Config,
        sources: Sources,
    }
    let mut configs: Vec<Config> = Vec::with_capacity(projects.len());
    let mut dirty: BTreeMap<usize, DirtyCheck> = BTreeMap::new();

    for (index, project) in projects.iter().enumerate() {
        let config = with_app_context(current_config(project), project, multi)?;
        let sources = with_app_context(
            checkout::source_fingerprint_cached(project, &config, &config.generated.inputs, cache),
            project,
            multi,
        )?;
        let current =
            !rebuild && with_app_context(up_to_date(project, &config, &sources), project, multi)?;
        if !current {
            dirty.insert(
                index,
                DirtyCheck {
                    config: config.clone(),
                    sources,
                },
            );
        }
        configs.push(config);
    }

    if !dirty.is_empty() {
        let mut needed_by_kind: BTreeMap<CompileKind, Vec<usize>> = BTreeMap::new();
        for &index in dirty.keys() {
            needed_by_kind
                .entry(CompileKind::Discovery)
                .or_default()
                .push(index);
            if projects[index].builds_wasm() {
                needed_by_kind
                    .entry(CompileKind::Wasm)
                    .or_default()
                    .push(index);
            }
        }
        let jobs = prepare_batch_jobs(projects, &needed_by_kind)?;
        announce_wave(projects, &needed_by_kind);
        let first_dirty = *dirty.keys().next().expect("dirty is non-empty");
        let (mut built_map, mut pre_staged) = run_wave_jobs(
            projects,
            &projects[first_dirty].configuration,
            &jobs,
            WasmOptimization::Release,
            |built_map| {
                let mut staged = HashMap::new();
                for (&index, check_state) in &dirty {
                    let project = &projects[index];
                    let discovery_built = built_map
                        .get(&(index, CompileKind::Discovery))
                        .expect("discovery build ran for dirty check");
                    let selected = SelectedTargets {
                        hosts: project.hosts().map(|package| package.host).collect(),
                        native_kinds: Vec::new(),
                        builds_wasm: project.builds_wasm(),
                        skipped_enabled_host: false,
                    };
                    let PreWasmOutcome::Ready(stage) = with_app_context(
                        prepare_pre_wasm_stage(
                            project,
                            &check_state.config,
                            &selected,
                            discovery_built,
                        ),
                        project,
                        multi,
                    )?
                    else {
                        unreachable!("CompileKind::Discovery never returns PythonLoadFailed");
                    };
                    staged.insert(index, stage);
                }
                Ok(staged)
            },
        )?;

        for (index, check_state) in dirty {
            let project = &projects[index];
            let discovery_built = built_map
                .remove(&(index, CompileKind::Discovery))
                .expect("discovery build ran for dirty check");
            let wasm_built = project.builds_wasm().then(|| {
                built_map
                    .remove(&(index, CompileKind::Wasm))
                    .expect("wasm build ran for dirty check")
            });
            let stage = pre_staged
                .remove(&index)
                .expect("pre-wasm stage ran for dirty check");
            let staged = with_app_context(
                finalize_staged_output(project, *stage, &discovery_built, wasm_built.as_ref()),
                project,
                multi,
            )?;
            let fresh_config = with_app_context(current_config(project), project, multi)?;
            let sources = with_app_context(
                recorded_sources(project, &fresh_config, &check_state.sources, &staged.inputs),
                project,
                multi,
            )?;
            let enabled_hosts: Vec<&HostPackage> = project.hosts().collect();
            with_app_context(
                output::check_generated_files(
                    &staged.tree,
                    &enabled_hosts,
                    &sources,
                    &staged.dependencies,
                    &staged.exports,
                    &fresh_config,
                ),
                project,
                multi,
            )?;
            configs[index] = fresh_config;
        }
    }

    let mut reports = Vec::with_capacity(projects.len());
    for (project, config) in projects.iter().zip(&configs) {
        reports.push(CheckReport {
            application: project.package_name.clone(),
            version: project.package_version.clone(),
            hosts: reports::host_reports(project, &config.generated)?,
        });
    }
    Ok(reports)
}

/// Decide what work `project` needs in this build invocation.
fn plan_app_build(
    project: &Project,
    cache: &mut WorkspaceCache,
    options: &BuildOptions,
    filter_mode: TargetFilterMode,
) -> Result<AppBuildPlan> {
    let Some(selected) = select_targets(project, &options.only, filter_mode)? else {
        return Ok(AppBuildPlan::Skipped);
    };
    let partial = options.fast || selected.skipped_enabled_host;
    let config = current_config(project)?;
    let sources =
        checkout::source_fingerprint_cached(project, &config, &config.generated.inputs, cache)?;
    let native_features = project.unified_features.native_fingerprint();

    if !options.force && !options.fast && up_to_date(project, &config, &sources)? {
        let all_native = native_destinations(project);
        match output::installed_native(
            &project.root,
            &all_native,
            &sources.fingerprint,
            native_features.as_deref(),
        )? {
            InstalledNative::Current => {
                return Ok(AppBuildPlan::Unchanged(BuildReport::new(
                    project,
                    BuildStatus::Unchanged,
                    /* partial */ false,
                    &config.generated,
                )?));
            }
            InstalledNative::Outdated if selected.native_kinds.is_empty() => {
                // Only Wasm was requested and generated files (including Wasm)
                // already match the current sources.
                return Ok(AppBuildPlan::Unchanged(BuildReport::new(
                    project,
                    BuildStatus::Unchanged,
                    /* partial */ false,
                    &config.generated,
                )?));
            }
            InstalledNative::Outdated => {
                return Ok(AppBuildPlan::NativeOnly {
                    sources,
                    native_features,
                    native_kinds: selected.native_kinds,
                    partial,
                });
            }
            InstalledNative::LocalInputsChanged => {}
        }
    }

    let discovery_kind = choose_discovery_kind(project, &selected.native_kinds, partial);
    Ok(AppBuildPlan::Full {
        config: Box::new(config),
        sources,
        native_features,
        selected,
        discovery_kind,
        partial,
    })
}

/// Resolve which hosts and native builds `options.only` selects for `project`.
/// Returns `Ok(None)` when `filter_mode == TargetFilterMode::Workspace` and
/// none of the requested targets are enabled by `project`.
fn select_targets(
    project: &Project,
    only: &[CompileKind],
    filter_mode: TargetFilterMode,
) -> Result<Option<SelectedTargets>> {
    let all_hosts: Vec<Host> = project.hosts().map(|package| package.host).collect();
    let all_native = project.native_kinds();
    let all_wasm = project.builds_wasm();
    if only.is_empty() {
        return Ok(Some(SelectedTargets {
            hosts: all_hosts,
            native_kinds: all_native,
            builds_wasm: all_wasm,
            skipped_enabled_host: false,
        }));
    }

    let mut hosts = Vec::new();
    let mut native_kinds = Vec::new();
    let mut builds_wasm = false;
    for &kind in only {
        match kind {
            CompileKind::Python => {
                if project.python.is_some() {
                    if !hosts.contains(&Host::Python) {
                        hosts.push(Host::Python);
                    }
                    if !native_kinds.contains(&CompileKind::Python) {
                        native_kinds.push(CompileKind::Python);
                    }
                } else if filter_mode == TargetFilterMode::Strict {
                    bail!(
                        "application `{}` does not enable `[python]` in {}",
                        project.package_name,
                        project.config_path().display()
                    );
                }
            }
            CompileKind::Wasm => {
                if all_wasm {
                    if !hosts.contains(&Host::TypeScript) {
                        hosts.push(Host::TypeScript);
                    }
                    builds_wasm = true;
                } else if filter_mode == TargetFilterMode::Strict {
                    bail!(
                        "application `{}` does not enable WebAssembly (`[typescript]` with `backend = \"wasm\"`) in {}",
                        project.package_name,
                        project.config_path().display()
                    );
                }
            }
            CompileKind::Native => {
                if all_native.contains(&CompileKind::Native) {
                    if !hosts.contains(&Host::TypeScript) {
                        hosts.push(Host::TypeScript);
                    }
                    if !native_kinds.contains(&CompileKind::Native) {
                        native_kinds.push(CompileKind::Native);
                    }
                } else if filter_mode == TargetFilterMode::Strict {
                    bail!(
                        "application `{}` does not enable the Node.js backend (`[typescript]` with `backend = \"node\"`) in {}",
                        project.package_name,
                        project.config_path().display()
                    );
                }
            }
            CompileKind::Discovery => {
                bail!("`--only discovery` is supported only by `bimetal warmup`");
            }
        }
    }

    if hosts.is_empty() {
        return Ok(None);
    }
    let skipped_enabled_host = hosts.len() < all_hosts.len();
    Ok(Some(SelectedTargets {
        hosts,
        native_kinds,
        builds_wasm,
        skipped_enabled_host,
    }))
}

/// Choose which compiled artifact provides the contract JSON for `project`.
///
/// Reuses the Node.js addon or Python extension directly whenever doing so
/// keeps `bimetal.toml`'s `inputs` identical to `bimetal check --rebuild`,
/// avoiding a third full compilation of heavy dependencies.
#[must_use]
fn choose_discovery_kind(
    project: &Project,
    planned_native: &[CompileKind],
    partial: bool,
) -> CompileKind {
    // When `bimetal` is a path dependency inside the checkout and no Wasm
    // build supplies `inputs`, native builds read host-gated `packages/runtime`
    // modules that `bimetal check --rebuild` (`CompileKind::Discovery`) does
    // not, so full builds keep `Discovery` there to preserve exact `inputs`.
    let inputs_match = partial
        || project.builds_wasm()
        || !matches!(project.bimetal_dependency, BimetalDependency::Path(_));
    if !inputs_match {
        return CompileKind::Discovery;
    }
    if planned_native.contains(&CompileKind::Native) {
        return CompileKind::Native;
    }
    if planned_native.contains(&CompileKind::Python) && discovery::python_interpreter().is_some() {
        return CompileKind::Python;
    }
    CompileKind::Discovery
}

/// Return whether every application in `indices` can share one synthetic Cargo
/// workspace without changing feature resolution relative to single-app builds.
#[must_use]
fn can_share_workspace(projects: &[Project], indices: &[usize]) -> bool {
    if indices.len() <= 1 {
        return false;
    }
    let first = &projects[indices[0]];
    if first.workspace_features != WorkspaceFeatures::Workspace {
        return false;
    }
    indices[1..].iter().all(|&index| {
        let project = &projects[index];
        project.workspace_features == WorkspaceFeatures::Workspace
            && project.workspace_root == first.workspace_root
            && project.target_directory == first.target_directory
            && project.configuration.paths() == first.configuration.paths()
            && project.toolchain.identity() == first.toolchain.identity()
    })
}

/// Prepare all Cargo build jobs for a wave, ordering faster discovery/native
/// jobs ahead of WebAssembly.
fn prepare_batch_jobs(
    projects: &[Project],
    needed_by_kind: &BTreeMap<CompileKind, Vec<usize>>,
) -> Result<Vec<BatchJob>> {
    let ordered_kinds = [
        CompileKind::Discovery,
        CompileKind::Native,
        CompileKind::Python,
        CompileKind::Wasm,
    ];
    let mut single_kinds: BTreeMap<usize, Vec<CompileKind>> = BTreeMap::new();
    let mut shared_by_kind: BTreeMap<CompileKind, BatchJob> = BTreeMap::new();

    for kind in ordered_kinds {
        let Some(indices) = needed_by_kind.get(&kind) else {
            continue;
        };
        if can_share_workspace(projects, indices) {
            let refs: Vec<&Project> = indices.iter().map(|&i| &projects[i]).collect();
            let workspace = link::prepare_shared_workspace(&refs, kind)?;
            shared_by_kind.insert(
                kind,
                BatchJob {
                    kind,
                    app_indices: indices.clone(),
                    source: BatchSource::Shared { workspace },
                },
            );
        } else {
            for &index in indices {
                single_kinds.entry(index).or_default().push(kind);
            }
        }
    }

    let mut single_links: HashMap<usize, LinkCrate> = HashMap::new();
    for (index, kinds) in &single_kinds {
        let link = link::prepare_link_crate(&projects[*index], kinds)?;
        single_links.insert(*index, link);
    }

    let mut jobs = Vec::new();
    for kind in ordered_kinds {
        if let Some(job) = shared_by_kind.remove(&kind) {
            jobs.push(job);
        }
        if let Some(indices) = needed_by_kind.get(&kind) {
            for &index in indices {
                if let Some(link) = single_links.get(&index)
                    && single_kinds
                        .get(&index)
                        .is_some_and(|kinds| kinds.contains(&kind))
                {
                    jobs.push(BatchJob {
                        kind,
                        app_indices: vec![index],
                        source: BatchSource::Single {
                            app_index: index,
                            link: link.clone(),
                        },
                    });
                }
            }
        }
    }
    Ok(jobs)
}

/// Run all Cargo jobs of one wave, overlapping WebAssembly with discovery and
/// native builds when the job budget fits every job at once, running
/// `pre_stage` once non-Wasm jobs finish so contract errors cancel Wasm early,
/// and creating one [`Jobserver`] per sequential chunk when the budget is
/// smaller than the job count.
fn run_wave_jobs<S>(
    projects: &[Project],
    configuration: &ConfigFiles,
    jobs: &[BatchJob],
    wasm_opt: WasmOptimization,
    pre_stage: impl FnOnce(&BuiltMap) -> Result<S>,
) -> Result<(BuiltMap, S)> {
    let budget = cargo::jobserver::resolve_budget(configuration).max(1);
    let (non_wasm_jobs, wasm_jobs): (Vec<&BatchJob>, Vec<&BatchJob>) =
        jobs.iter().partition(|job| job.kind != CompileKind::Wasm);
    let mut warnings = Warnings::default();
    let mut built_map = BuiltMap::new();

    if !wasm_jobs.is_empty() && jobs.len() <= budget {
        let jobserver = Jobserver::for_batch(configuration, jobs.len())?;
        let mut running_wasm: Vec<(&BatchJob, Compilation<'_>)> =
            Vec::with_capacity(wasm_jobs.len());
        for job in &wasm_jobs {
            running_wasm.push((job, start_batch_job(projects, job, wasm_opt, &jobserver)?));
        }
        let mut running_non_wasm: Vec<(&BatchJob, Compilation<'_>)> =
            Vec::with_capacity(non_wasm_jobs.len());
        for job in &non_wasm_jobs {
            running_non_wasm.push((job, start_batch_job(projects, job, wasm_opt, &jobserver)?));
        }
        for (job, compilation) in running_non_wasm {
            let built_list = compilation.finish_batch(&mut warnings)?;
            for (&app_index, built) in job.app_indices.iter().zip(built_list) {
                built_map.insert((app_index, job.kind), built);
            }
        }
        let staged = pre_stage(&built_map)?;
        for (job, compilation) in running_wasm {
            let built_list = compilation.finish_batch(&mut warnings)?;
            for (&app_index, built) in job.app_indices.iter().zip(built_list) {
                built_map.insert((app_index, job.kind), built);
            }
        }
        return Ok((built_map, staged));
    }

    run_job_chunks(
        projects,
        configuration,
        &non_wasm_jobs,
        wasm_opt,
        budget,
        &mut warnings,
        &mut built_map,
    )?;
    let staged = pre_stage(&built_map)?;
    if !wasm_jobs.is_empty() {
        run_job_chunks(
            projects,
            configuration,
            &wasm_jobs,
            wasm_opt,
            budget,
            &mut warnings,
            &mut built_map,
        )?;
    }
    Ok((built_map, staged))
}

/// Run a slice of Cargo jobs in chunks bounded by `budget`, creating a fresh
/// [`Jobserver`] per chunk so released tokens from an earlier chunk never
/// oversubscribe the next chunk.
fn run_job_chunks(
    projects: &[Project],
    configuration: &ConfigFiles,
    jobs: &[&BatchJob],
    wasm_opt: WasmOptimization,
    budget: usize,
    warnings: &mut Warnings,
    results: &mut BuiltMap,
) -> Result<()> {
    for chunk in jobs.chunks(budget.max(1)) {
        let jobserver = Jobserver::for_batch(configuration, chunk.len())?;
        let mut running: Vec<(&BatchJob, Compilation<'_>)> = Vec::with_capacity(chunk.len());
        for job in chunk {
            let compilation = start_batch_job(projects, job, wasm_opt, &jobserver)?;
            running.push((job, compilation));
        }
        for (job, compilation) in running {
            let built_list = compilation.finish_batch(warnings)?;
            for (&app_index, built) in job.app_indices.iter().zip(built_list) {
                results.insert((app_index, job.kind), built);
            }
        }
    }
    Ok(())
}

/// Start one [`BatchJob`] (single link crate or shared synthetic workspace).
fn start_batch_job<'job>(
    projects: &[Project],
    job: &BatchJob,
    wasm_opt: WasmOptimization,
    jobserver: &'job Jobserver,
) -> Result<Compilation<'job>> {
    match &job.source {
        BatchSource::Single { app_index, link } => {
            Compilation::start(&projects[*app_index], link, job.kind, wasm_opt, jobserver)
        }
        BatchSource::Shared { workspace } => {
            let first = &projects[job.app_indices[0]];
            let targets: Vec<CompileTarget> = job
                .app_indices
                .iter()
                .zip(&workspace.members)
                .map(|(&app_index, member)| {
                    let project = &projects[app_index];
                    CompileTarget {
                        package_name: member.package_name.clone(),
                        package_id: member.package_id.clone(),
                        shared_library_name: project.shared_library_name(job.kind),
                        local_package_ids: Some(project.local_package_ids.clone()),
                    }
                })
                .collect();
            Compilation::start_request(
                CompileRequest {
                    manifest: &workspace.manifest,
                    working_dir: &workspace.working_dir,
                    target_directory: &workspace.target_directory,
                    link_crates: &workspace.link_crates,
                    host: &workspace.host,
                    resolution: first.resolution,
                    remaps: workspace.remaps.clone(),
                    remap_flags: &workspace.remap_flags,
                    rustc_wrapper: workspace.rustc_wrapper.as_deref(),
                    kind: job.kind,
                    wasm_opt,
                    targets,
                },
                jobserver,
            )
        }
    }
}

/// Validated contract data and rendered host source trees produced before Wasm
/// linking completes.
struct PreWasmStage {
    manifest: bimetal_ir::Manifest,
    rule: NamespaceRule,
    dependencies: HostDependencies,
    exports: Exports,
    python_staged: Option<output::StagedHost>,
    typescript_staged: Option<output::StagedHost>,
}

/// Complete a full (or partial) build from its pre-rendered stage and compiled
/// artifacts.
#[allow(clippy::too_many_arguments)]
fn finish_full_build(
    project: &Project,
    initial_sources: &Sources,
    native_features: Option<&str>,
    selected: &SelectedTargets,
    discovery_kind: CompileKind,
    partial: bool,
    app_index: usize,
    stage: PreWasmStage,
    built_map: &mut HashMap<(usize, CompileKind), Built>,
) -> Result<BuildReport> {
    let mut native_built: Vec<Built> = Vec::with_capacity(selected.native_kinds.len());
    for &kind in &selected.native_kinds {
        native_built.push(
            built_map
                .remove(&(app_index, kind))
                .expect("planned native build finished"),
        );
    }
    let separate_discovery = (discovery_kind == CompileKind::Discovery).then(|| {
        built_map
            .remove(&(app_index, CompileKind::Discovery))
            .expect("planned discovery build finished")
    });
    let wasm_built = selected.builds_wasm.then(|| {
        built_map
            .remove(&(app_index, CompileKind::Wasm))
            .expect("planned wasm build finished")
    });

    let discovery_ref = match &separate_discovery {
        Some(built) => built,
        None => native_built
            .iter()
            .find(|built| built.kind == discovery_kind)
            .expect("native build selected for discovery finished"),
    };

    let staged = finalize_staged_output(project, stage, discovery_ref, wasm_built.as_ref())?;

    let config = current_config(project)?;
    let selected_hosts: Vec<&HostPackage> = project
        .hosts()
        .filter(|package| selected.hosts.contains(&package.host))
        .collect();

    if partial {
        let published = output::write_partial_generated_files(
            &staged.tree,
            &selected_hosts,
            initial_sources,
            &staged.dependencies,
            &staged.exports,
            &config,
        )?;
        install_partial_native(project, &native_built)?;
        return BuildReport::new(
            project,
            BuildStatus::Ok,
            /* partial */ true,
            &published,
        );
    }

    let sources = recorded_sources(project, &config, initial_sources, &staged.inputs)?;
    let published = output::reconcile_generated_files(
        &staged.tree,
        &selected_hosts,
        &sources,
        &staged.dependencies,
        &staged.exports,
        &config,
    )?;
    install_native_built(
        project,
        &sources,
        native_features,
        &native_built,
        staged.reads,
        LocalInputs::default(),
    )?;
    BuildReport::new(
        project,
        BuildStatus::Ok,
        /* partial */ false,
        &published,
    )
}

/// Complete a native-only build (fingerprints matched, only installed native
/// artifacts were missing or outdated).
fn finish_native_only(
    project: &Project,
    sources: &Sources,
    native_features: Option<&str>,
    built: Vec<Built>,
    partial: bool,
) -> Result<()> {
    if partial {
        install_partial_native(project, &built)?;
        return Ok(());
    }
    // What discovery and Wasm read for these sources still holds.
    let skipped = output::recorded_local_inputs(&project.root, &sources.fingerprint)?;
    install_native_built(
        project,
        sources,
        native_features,
        &built,
        Vec::new(),
        skipped,
    )?;
    Ok(())
}

/// Result of preparing the pre-Wasm contract stage from a discovery artifact.
enum PreWasmOutcome {
    /// Contract read, validated, and host source trees rendered.
    Ready(Box<PreWasmStage>),
    /// Loading the compiled Python extension in the host Python interpreter
    /// failed, so the caller should fall back to `CompileKind::Discovery`.
    FallbackDiscovery(anyhow::Error),
}

/// Read the contract from `discovery_built`, validate contract and manifests,
/// and render selected host source files (which can run while Wasm finishes).
fn prepare_pre_wasm_stage(
    project: &Project,
    config: &Config,
    selected: &SelectedTargets,
    discovery_built: &Built,
) -> Result<PreWasmOutcome> {
    let discovered = match discovery::read_contract_for_kind(
        discovery_built.kind,
        &discovery_built.library,
        &discovery_built.package_name,
    ) {
        Ok(discovered) => discovered,
        Err(discovery::DiscoveryError::PythonLoadFailed(error)) => {
            return Ok(PreWasmOutcome::FallbackDiscovery(error));
        }
        // The manifests are checked against what the last build needed.
        Err(discovery::DiscoveryError::Fatal(error)) => {
            let recorded = recorded_dependencies(project, config).unwrap_or_default();
            return Err(combined(
                error,
                manifest_problems(project, &recorded, &selected.hosts),
            ));
        }
    };
    let external_owners = project
        .external_apps
        .iter()
        .flat_map(|app| app.owners.keys().cloned())
        .collect();
    // Without a namespace for each declaration there is no contract to
    // check, so the manifests are checked as after a failed discovery.
    let rule = match NamespaceRule::new(
        &discovered.manifest,
        project.folders.as_ref(),
        &external_owners,
    ) {
        Ok(rule) => rule,
        Err(error) => {
            let recorded = recorded_dependencies(project, config).unwrap_or_default();
            return Err(combined(
                error,
                manifest_problems(project, &recorded, &selected.hosts),
            ));
        }
    };
    let contract =
        Contract::with_externals(&discovered.manifest, rule.clone(), &project.external_apps);
    let dependencies = HostDependencies::new(&contract)?;
    let contract_problem = validation::validate_contract(project, &contract).err();
    report(contract_problem.into_iter().chain(manifest_problems(
        project,
        &dependencies,
        &selected.hosts,
    )))?;

    let emit_python = selected.hosts.contains(&Host::Python);
    let emit_typescript = selected.hosts.contains(&Host::TypeScript);
    let contract_ref = &contract;
    let contract_hash = discovered.hash.as_str();
    let (python_staged, typescript_staged, exports) = thread::scope(|scope| -> Result<_> {
        let python_task = project
            .python
            .as_ref()
            .filter(|_| emit_python)
            .map(|python| {
                scope.spawn(move || python::emit(&python.package, contract_ref, contract_hash))
            });
        let typescript_task = (emit_typescript && project.typescript.is_some()).then(|| {
            let native = match project.backend {
                Backend::Wasm => typescript::Native::Wasm,
                Backend::Node => typescript::Native::Node { contract_hash },
            };
            scope.spawn(move || {
                typescript::emit_modules(&project.package_name, contract_ref, native)
            })
        });
        let exports = contract_ref.exports()?;
        let python_staged = python_task
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| panic::resume_unwind(panic))
            })
            .transpose()?;
        let typescript_staged = typescript_task
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| panic::resume_unwind(panic))
            })
            .transpose()?;
        Ok((python_staged, typescript_staged, exports))
    })?;
    drop(contract);

    Ok(PreWasmOutcome::Ready(Box::new(PreWasmStage {
        manifest: discovered.manifest,
        rule,
        dependencies,
        exports,
        python_staged,
        typescript_staged,
    })))
}

/// Attach compiled Wasm outputs (if any) and dep-info reads to a
/// [`PreWasmStage`].
fn finalize_staged_output(
    project: &Project,
    mut stage: PreWasmStage,
    discovery_built: &Built,
    wasm_built: Option<&Built>,
) -> Result<StagedOutput> {
    if let Some(wasm) = wasm_built {
        let contract =
            Contract::with_externals(&stage.manifest, stage.rule, &project.external_apps);
        exports::check_wasm_exports(&contract, &wasm.library)?;
        if let Some(typescript_staged) = stage.typescript_staged.as_mut() {
            typescript::emit_wasm(&project.package_name, &wasm.library, typescript_staged)?;
        }
    }

    let mut tree = StagedTree::default();
    if let Some(python_staged) = stage.python_staged {
        tree.set(Host::Python, python_staged);
    }
    if let Some(typescript_staged) = stage.typescript_staged {
        tree.set(Host::TypeScript, typescript_staged);
    }

    // The Wasm build reads the same files on every host, so its reads are
    // the inputs that bimetal.toml records; without one, discovery's are.
    let discovery_reads = read(project, discovery_built)?;
    let wasm_reads = wasm_built.map(|wasm| read(project, wasm)).transpose()?;
    let inputs =
        checkout::committed_inputs(project, wasm_reads.as_ref().unwrap_or(&discovery_reads))?;
    Ok(StagedOutput {
        tree,
        inputs,
        reads: iter::once(discovery_reads).chain(wasm_reads).collect(),
        dependencies: stage.dependencies,
        exports: stage.exports,
    })
}

/// Install compiled native artifacts and record `.bimetal/native.json`.
fn install_native_built(
    project: &Project,
    sources: &Sources,
    native_features: Option<&str>,
    built: &[Built],
    mut reads: Vec<Reads>,
    skipped: LocalInputs,
) -> Result<Vec<PathBuf>> {
    for build in built {
        reads.push(read(project, build)?);
    }
    let reads: Vec<&Reads> = reads.iter().collect();
    let mut local = checkout::local_inputs(project, &reads, &sources.inputs)?;
    local.extend(skipped);
    unchanged_sources(project, &current_config(project)?, sources)?;
    let artifacts = project.native_artifacts();
    let staged = stage_native_artifacts(&artifacts, built)?;
    output::forget_native(&project.root)?;
    let mut installed = Vec::with_capacity(staged.len());
    for artifact in staged {
        installed.push(artifact.install()?);
    }
    output::record_native_installed(
        &project.root,
        &installed,
        &sources.fingerprint,
        native_features,
        &local,
    )?;
    Ok(installed
        .into_iter()
        .map(|artifact| artifact.path)
        .collect())
}

/// Install compiled native artifacts for a partial (`--only` / `--fast`) build
/// and clear `.bimetal/native.json` so a later full build never treats partial
/// state as complete.
fn install_partial_native(project: &Project, built: &[Built]) -> Result<()> {
    output::forget_native(&project.root)?;
    if built.is_empty() {
        return Ok(());
    }
    let built_kinds: BTreeSet<CompileKind> = built.iter().map(|entry| entry.kind).collect();
    let artifacts: Vec<super::snapshot::NativeArtifact> = project
        .native_artifacts()
        .into_iter()
        .filter(|artifact| built_kinds.contains(&artifact.kind))
        .collect();
    let staged = stage_native_artifacts(&artifacts, built)?;
    for artifact in staged {
        let _ = artifact.install()?;
    }
    Ok(())
}

/// Stream every native library into a temporary file beside its destination in
/// parallel before replacing any installed file.
fn stage_native_artifacts(
    artifacts: &[super::snapshot::NativeArtifact],
    built: &[Built],
) -> Result<Vec<output::StagedNative>> {
    thread::scope(|scope| -> Result<Vec<_>> {
        let tasks: Vec<_> = artifacts
            .iter()
            .map(|artifact| {
                let build = built
                    .iter()
                    .find(|build| build.kind == artifact.kind)
                    .expect("every native artifact's build ran");
                let library = build.library.as_path();
                let destination = artifact.destination.as_path();
                scope.spawn(move || output::StagedNative::stage(library, destination))
            })
            .collect();
        tasks
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| panic::resume_unwind(panic))
            })
            .collect()
    })
}

/// Acquire project locks in deterministic canonical path order so overlapping
/// multi-app invocations cannot deadlock.
fn lock_projects(projects: &[Project]) -> Result<Vec<output::ProjectLock>> {
    let mut order: Vec<usize> = (0..projects.len()).collect();
    order.sort_by(|&a, &b| projects[a].config_path().cmp(projects[b].config_path()));
    let mut locks = Vec::with_capacity(order.len());
    for index in order {
        let project = &projects[index];
        locks.push(output::project_lock(&project.root, &project.package_name)?);
    }
    Ok(locks)
}

/// Return where every native artifact of `project` goes.
#[must_use]
fn native_destinations(project: &Project) -> Vec<PathBuf> {
    project
        .native_artifacts()
        .into_iter()
        .map(|artifact| artifact.destination)
        .collect()
}

/// Announce which applications and targets a wave is compiling.
fn announce_wave(projects: &[Project], needed_by_kind: &BTreeMap<CompileKind, Vec<usize>>) {
    let mut dirty_apps: Vec<&str> = Vec::new();
    let mut seen = BTreeSet::new();
    for indices in needed_by_kind.values() {
        for &index in indices {
            if seen.insert(index) {
                dirty_apps.push(&projects[index].package_name);
            }
        }
    }
    let labels: Vec<&str> = needed_by_kind.keys().map(|kind| kind.label()).collect();
    eprintln!("Compiling {}: {}", dirty_apps.join(", "), labels.join(", "));
}

/// Attach application context only when a command operates on multiple
/// applications, keeping single-application error messages unchanged.
fn with_app_context<T>(result: Result<T>, project: &Project, multi: bool) -> Result<T> {
    if multi {
        result.with_context(|| {
            format!(
                "in application `{}` ({})",
                project.package_name,
                project.config_path().display()
            )
        })
    } else {
        result
    }
}

/// Return whether the published files match the recorded fingerprints, and
/// then check the user's manifests, which no fingerprint covers, against the
/// packages that the generated code imports.
fn up_to_date(project: &Project, config: &Config, sources: &Sources) -> Result<bool> {
    if !output::generated_up_to_date(config, sources)? {
        return Ok(false);
    }
    // A list that names a package that no generated code imports, as after
    // a hand edit, takes a full build, which records the list again.
    let Some(dependencies) = recorded_dependencies(project, config) else {
        return Ok(false);
    };
    let all_hosts: Vec<Host> = project.hosts().map(|package| package.host).collect();
    report(manifest_problems(project, &dependencies, &all_hosts))?;
    Ok(true)
}

/// Return the packages that the last build recorded that the generated code
/// imports, or `None` when `bimetal.toml` names one that it cannot import.
#[must_use]
fn recorded_dependencies(project: &Project, config: &Config) -> Option<HostDependencies> {
    let dependencies = |host| {
        config
            .generated
            .record(host)
            .map_or(&[][..], |record| record.dependencies.as_slice())
    };
    HostDependencies::named(
        dependencies(Host::Python),
        dependencies(Host::TypeScript),
        &project.external_apps,
    )
}

/// Reject Rust source changes made while the command generated outputs, so a
/// recorded fingerprint always describes the sources the outputs came from.
fn unchanged_sources(project: &Project, config: &Config, before: &Sources) -> Result<()> {
    let after = checkout::source_fingerprint(project, config, &before.inputs)?;
    if after != *before {
        bail!("Rust sources changed during the command; run it again");
    }
    Ok(())
}

/// Return the sources to record after a build: those it started from, with
/// the inputs that the build reported reading.
fn recorded_sources(
    project: &Project,
    config: &Config,
    before: &Sources,
    inputs: &[String],
) -> Result<Sources> {
    unchanged_sources(project, config, before)?;
    if before.inputs == inputs {
        return Ok(before.clone());
    }
    checkout::source_fingerprint(project, config, inputs)
}

/// Re-read configuration, reject settings changes made mid-command, and
/// reject records of paths outside the hosts' projects.
fn current_config(project: &Project) -> Result<Config> {
    let config = Config::read(project.config_path())?;
    if config.settings != project.config.settings {
        bail!("the tables of bimetal.toml changed during the command; run it again");
    }
    output::check_records(&project.root, &project.target_directory, &config.generated)?;
    Ok(config)
}

/// Return what one build read.
fn read(project: &Project, built: &Built) -> Result<Reads> {
    let base = cargo::dep_info::base_directory(&project.root, &project.configuration);
    cargo::dep_info::read(&built.library, &built.records, base.as_deref())
}

/// Return the problems of the selected hosts' manifests, given the packages
/// that the generated code imports.
fn manifest_problems<'a>(
    project: &'a Project,
    dependencies: &'a HostDependencies,
    selected_hosts: &'a [Host],
) -> impl Iterator<Item = anyhow::Error> + 'a {
    let python = project
        .python
        .as_ref()
        .filter(|_| selected_hosts.contains(&Host::Python))
        .map(|python| validation::validate_python_project(project, python, &dependencies.python));
    let typescript = project
        .typescript
        .as_ref()
        .filter(|_| selected_hosts.contains(&Host::TypeScript))
        .map(|typescript| {
            validation::validate_typescript_project(project, typescript, &dependencies.typescript)
        });
    python.into_iter().chain(typescript).filter_map(Result::err)
}

/// Report every problem in one error, so that one build shows everything to
/// fix.
fn report(problems: impl IntoIterator<Item = anyhow::Error>) -> Result<()> {
    let mut problems = problems.into_iter();
    match problems.next() {
        Some(first) => Err(combined(first, problems)),
        None => Ok(()),
    }
}

/// Return one error that holds `first` and every other problem, or `first`
/// itself when it is the only one.
#[must_use]
fn combined(first: anyhow::Error, others: impl Iterator<Item = anyhow::Error>) -> anyhow::Error {
    let others: Vec<anyhow::Error> = others.collect();
    if others.is_empty() {
        return first;
    }
    let problems: Vec<String> = iter::once(&first)
        .chain(&others)
        .map(|problem| format!("{problem:#}"))
        .collect();
    problems::error(Subject::Application, &problems)
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;

    use super::*;

    #[test]
    fn problems_are_reported_together() {
        assert!(report(iter::empty()).is_ok());
        let single = report([anyhow!("one")]).unwrap_err();
        assert_eq!(format!("{single:#}"), "one");

        let discovery = anyhow!("duplicate function name").context("invalid Bimetal application");
        let many = report([discovery, anyhow!("package.json has 2 problems:\n  - name")]);

        assert_eq!(
            format!("{:#}", many.unwrap_err()),
            "the application has 2 problems:\n  - invalid Bimetal application: duplicate function name\n  - package.json has 2 problems:\n      - name"
        );
    }
}
