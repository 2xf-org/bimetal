//! The resolved inputs of one command: `bimetal.toml` and Cargo metadata.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::thread;

use anyhow::{Context, Result, bail};

use crate::cargo::{self, ConfigFiles, Metadata, Resolution, Toolchain};
use crate::config::{Backend, Config, Host, HostPackage, Namespaces, WorkspaceFeatures};
use crate::namespaces::Folders;
use crate::output::{self, Platform};
use crate::paths;
use crate::python;

use super::checkout;
use super::compile::CompileKind;
use super::external::{self, ExternalApplication, Resolving};
use super::packages::{
    self, BimetalDependency, LocalPackage, LockPackageKey, MetadataIndex, PackageClosures,
    SourceRoot,
};
use super::unify::UnifiedFeatures;
use super::validation;

/// Shared Cargo metadata, toolchain, workspace cache, and feature-unification
/// state reused across multiple applications in one CLI command.
pub(crate) struct WorkspaceSession {
    metadata: Metadata,
    configuration: ConfigFiles,
    root: PathBuf,
    resolution: Resolution,
    resolving: Resolving,
}

impl WorkspaceSession {
    /// Open a workspace session anchored at `config`'s Cargo manifest.
    pub(crate) fn open_for_config(config: &Config, resolution: Resolution) -> Result<Self> {
        let manifest = cargo_manifest(config)?;
        Self::open_manifest(&manifest, config.root(), resolution)
    }

    /// Open a workspace session from the nearest `Cargo.toml` at or above
    /// `directory`.
    pub(crate) fn open_in_directory(directory: &Path, resolution: Resolution) -> Result<Self> {
        let manifest = find_cargo_manifest(directory)?;
        let root = manifest
            .parent()
            .context("Cargo.toml has no parent directory")?;
        Self::open_manifest(&manifest, root, resolution)
    }

    fn open_manifest(manifest: &Path, root: &Path, resolution: Resolution) -> Result<Self> {
        let (metadata, toolchain_context) = thread::scope(|scope| {
            let metadata = scope.spawn(|| cargo::metadata(manifest, root, resolution));
            let toolchain_context = (|| -> Result<(ConfigFiles, Toolchain)> {
                let configuration = ConfigFiles::discover(root, cargo::home(root).as_deref())?;
                let toolchain = Toolchain::query(root, &configuration)?;
                Ok((configuration, toolchain))
            })();
            let metadata = metadata.join().expect("cargo metadata thread panicked");
            (metadata, toolchain_context)
        });
        let metadata = metadata?;
        let (configuration, toolchain) = toolchain_context?;
        let resolving = Resolving::with_build(root, &configuration, toolchain);
        Ok(Self {
            metadata,
            configuration,
            root: root.to_path_buf(),
            resolution,
            resolving,
        })
    }

    /// Return the resolved Cargo workspace metadata.
    #[must_use]
    pub(super) fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// Return the Cargo configuration files discovered at the anchor directory.
    #[must_use]
    pub(super) fn configuration(&self) -> &ConfigFiles {
        &self.configuration
    }

    /// Return the anchor directory used to open this session.
    #[must_use]
    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    /// Return the session's Cargo dependency resolution mode.
    #[must_use]
    pub(super) const fn resolution(&self) -> Resolution {
        self.resolution
    }

    /// Return the session's cached toolchain for the anchor directory.
    pub(super) fn toolchain(&mut self) -> Result<Toolchain> {
        self.resolving.toolchain(&self.root, &self.configuration)
    }

    /// Borrow the shared workspace manifest/lockfile cache.
    pub(super) fn workspace_cache_mut(&mut self) -> &mut checkout::WorkspaceCache {
        self.resolving.workspace_cache_mut()
    }

    /// Clear cached dependency-application freshness results between
    /// topological build waves so later waves read newly written `bimetal.toml`
    /// records.
    pub(super) fn clear_resolved_dependencies(&mut self) {
        self.resolving.clear_resolved();
    }

    /// Discover every `bimetal.toml` sitting beside a Cargo member of this
    /// workspace, sorted deterministically by canonical path.
    pub(crate) fn discover_workspace_configs(&self) -> Result<Vec<PathBuf>> {
        let members: BTreeSet<&str> = self
            .metadata
            .workspace_members
            .iter()
            .map(String::as_str)
            .collect();
        let mut configs = BTreeSet::new();
        for package in &self.metadata.packages {
            if !members.contains(package.id.as_str()) {
                continue;
            }
            if let Some(dir) = package.manifest_path.parent() {
                let candidate = dir.join("bimetal.toml");
                if candidate.is_file() {
                    configs.insert(paths::canonical(&candidate)?);
                }
            }
        }
        if configs.is_empty() {
            bail!(
                "no Bimetal applications (bimetal.toml) found in Cargo workspace {}",
                self.metadata.workspace_root.display()
            );
        }
        Ok(configs.into_iter().collect())
    }

    /// Resolve one application `config` reusing this session's metadata,
    /// toolchain, workspace cache, and feature unifier whenever Cargo contexts
    /// match.
    pub(crate) fn resolve_config(&mut self, config: Config) -> Result<Project> {
        let root = config.root().to_path_buf();
        let configuration = ConfigFiles::discover(&root, cargo::home(&root).as_deref())?;
        if self.resolving.shares_context(&root, &configuration) {
            let index = MetadataIndex::new(&self.metadata);
            Project::resolve(
                config,
                &index,
                configuration,
                self.resolution,
                &mut self.resolving,
            )
        } else {
            let manifest = cargo_manifest(&config)?;
            let own = cargo::metadata(&manifest, &root, self.resolution)?;
            let own_index = MetadataIndex::new(&own);
            Project::resolve(
                config,
                &own_index,
                configuration,
                self.resolution,
                &mut self.resolving,
            )
        }
    }
}

/// Partition `configs` into topological waves ordered by `[application]
/// dependencies`, deduplicating by canonical path and preserving first-seen
/// order within each wave.
pub(crate) fn topological_waves(configs: Vec<Config>) -> Result<Vec<Vec<Config>>> {
    let mut unique: Vec<Config> = Vec::with_capacity(configs.len());
    let mut index_by_path: HashMap<PathBuf, usize> = HashMap::new();
    for config in configs {
        let canonical = paths::canonical(&config.path)?;
        if index_by_path.contains_key(&canonical) {
            continue;
        }
        index_by_path.insert(canonical, unique.len());
        unique.push(config);
    }
    let count = unique.len();
    if count <= 1 {
        return Ok(if unique.is_empty() {
            Vec::new()
        } else {
            vec![unique]
        });
    }

    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut in_degree: Vec<usize> = vec![0; count];
    for (app_index, config) in unique.iter().enumerate() {
        let mut seen_deps: BTreeSet<usize> = BTreeSet::new();
        for entry in &config.settings.application.dependencies {
            let dep_path = paths::canonical(&Config::find(Some(&config.root().join(entry)))?)?;
            if let Some(&dep_index) = index_by_path.get(&dep_path)
                && seen_deps.insert(dep_index)
            {
                dependents[dep_index].push(app_index);
                in_degree[app_index] += 1;
            }
        }
    }

    let mut ready: VecDeque<usize> = (0..count).filter(|&i| in_degree[i] == 0).collect();
    let mut slots: Vec<Option<Config>> = unique.into_iter().map(Some).collect();
    let mut waves: Vec<Vec<Config>> = Vec::new();
    let mut placed = 0_usize;

    while !ready.is_empty() {
        let mut current: Vec<usize> = ready.drain(..).collect();
        current.sort_unstable();
        let mut next: Vec<usize> = Vec::new();
        let mut wave = Vec::with_capacity(current.len());
        for index in current {
            wave.push(slots[index].take().expect("node scheduled once"));
            placed += 1;
            for &dependent in &dependents[index] {
                in_degree[dependent] -= 1;
                if in_degree[dependent] == 0 {
                    next.push(dependent);
                }
            }
        }
        waves.push(wave);
        next.sort_unstable();
        ready.extend(next);
    }

    if placed < count {
        let cycle: Vec<String> = slots
            .into_iter()
            .flatten()
            .map(|config| config.path.display().to_string())
            .collect();
        bail!(
            "Bimetal applications depend on each other in a cycle: {}",
            cycle.join(", ")
        );
    }
    Ok(waves)
}

/// Find the nearest `Cargo.toml` in `directory` or its ancestors.
fn find_cargo_manifest(directory: &Path) -> Result<PathBuf> {
    let start = paths::canonical(directory)?;
    for ancestor in start.ancestors() {
        let candidate = ancestor.join("Cargo.toml");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!(
        "cannot find Cargo.toml in {} or any parent directory",
        start.display()
    )
}

/// Fully resolved inputs for one CLI invocation.
///
/// The snapshot is constructed once from `bimetal.toml` and Cargo metadata.
/// Commands that perform a long-running build re-read the configuration before
/// publication so a concurrent edit cannot produce output from mixed inputs.
#[derive(Debug, Clone)]
pub(crate) struct Project {
    /// Directory containing `bimetal.toml` and the primary Cargo package.
    pub(crate) root: PathBuf,
    /// Cargo workspace root used for source fingerprinting and path remapping.
    pub(crate) workspace_root: PathBuf,
    /// Cargo target directory shared by the link crate builds.
    pub(crate) target_directory: PathBuf,
    /// Ordered application packages linked into the link crate.
    pub(super) linked_packages: Vec<LinkedPackage>,
    /// Dependency Bimetal applications whose generated packages this one
    /// imports instead of emitting again.
    pub(crate) external_apps: Vec<ExternalApplication>,
    /// The folders that name the application packages, when
    /// `[application] namespaces` is `"folders"`.
    pub(super) folders: Option<Folders>,
    /// Local packages whose sources can affect generated contracts or runtimes.
    pub(crate) source_roots: Vec<SourceRoot>,
    /// Every Cargo package reachable from the selected packages through
    /// non-dev dependencies, used to scope `Cargo.lock` fingerprinting.
    pub(crate) resolved_packages: BTreeSet<LockPackageKey>,
    /// Reachable local Cargo package IDs, used to scope build-script and
    /// environment dep-info records in multi-app Cargo builds.
    pub(super) local_package_ids: BTreeSet<String>,
    /// Every local package of the workspace's dependency graph.
    pub(super) local_packages: Vec<LocalPackage>,
    /// Cargo package ID of the resolved `bimetal` runtime crate.
    pub(super) bimetal_id: String,
    /// The `bimetal` runtime that every linked package uses.
    pub(super) bimetal_dependency: BimetalDependency,
    /// Workspace feature unification mode from `[workspace.metadata.bimetal]`.
    pub(super) workspace_features: WorkspaceFeatures,
    /// Unified Cargo features projected onto this application's link crates.
    pub(super) unified_features: UnifiedFeatures,
    /// Public application/package name.
    pub(crate) package_name: String,
    /// Version inherited from the primary Cargo package.
    pub(crate) package_version: String,
    /// The Python package, when `[python]` turns it on.
    pub(crate) python: Option<HostPackage>,
    /// The npm package, when `[typescript]` turns it on.
    pub(crate) typescript: Option<HostPackage>,
    /// How the npm package runs the Rust code.
    pub(crate) backend: Backend,
    /// Whether Cargo may update `Cargo.lock` and use the network.
    pub(super) resolution: Resolution,
    /// The Cargo configuration files that the builds read.
    pub(crate) configuration: ConfigFiles,
    /// The rustc that the builds run.
    pub(crate) toolchain: Toolchain,
    /// Configuration snapshot used to construct this project.
    pub(super) config: Config,
}

/// The library that a native build produces, and where Bimetal installs it.
#[derive(Debug, Clone)]
pub(super) struct NativeArtifact {
    /// The build that produces it.
    pub(super) kind: CompileKind,
    /// Where it goes.
    pub(super) destination: PathBuf,
}

#[derive(Debug, Clone)]
pub(super) struct LinkedPackage {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) manifest: PathBuf,
}

impl Project {
    /// Resolve configuration and Cargo metadata for the package at `path`.
    pub(crate) fn read(path: &Path, resolution: Resolution) -> Result<Self> {
        let config = Config::read(path)?;
        let mut session = WorkspaceSession::open_for_config(&config, resolution)?;
        session.resolve_config(config)
    }

    /// Resolve the application of `config`, a package of the workspace that
    /// `index` describes, and the applications that it depends on, with
    /// what `resolving` has found of the other applications of this build.
    pub(super) fn resolve(
        config: Config,
        index: &MetadataIndex<'_>,
        configuration: ConfigFiles,
        resolution: Resolution,
        resolving: &mut Resolving,
    ) -> Result<Self> {
        let requested_manifest = cargo_manifest(&config)?;
        if !index.is_member(&requested_manifest) {
            bail!(
                "{} is not a package of the Cargo workspace at {}; an application can depend only on applications of its own workspace",
                requested_manifest.display(),
                index.metadata.workspace_root.display()
            );
        }
        let settings = &config.settings;
        let selected = packages::select_application_packages(
            index,
            &requested_manifest,
            &settings.application.additional_packages,
        )?;
        let root = config.root().to_path_buf();
        let toolchain = resolving.toolchain(&root, &configuration)?;
        let external_apps = external::resolve(&config, index, &selected, resolution, resolving)?;
        let primary = selected
            .first()
            .copied()
            .context("a Bimetal application must select a primary Cargo package")?;
        let bimetal_dependency = packages::resolve_bimetal_dependency(index, &selected)?;
        let bimetal_id = packages::direct_bimetal_id(index, primary)?
            .context("primary Bimetal application package has no direct `bimetal` dependency")?;
        let folders = match settings.application.namespaces {
            Namespaces::Packages => None,
            Namespaces::Folders => Some(packages::folders(
                &index.metadata.workspace_root,
                &selected,
            )?),
        };
        let PackageClosures {
            source_roots,
            resolved_packages,
            local_package_ids,
        } = packages::resolve_closures(index, &selected)?;
        let local_packages = index.local_packages().to_vec();

        let package_name = settings
            .application
            .name
            .clone()
            .unwrap_or_else(|| primary.name.clone());
        validation::validate_application_name(&package_name)?;
        let package_version = primary.version.clone();
        let target_directory = index.metadata.target_directory.clone();
        // A host's package defaults to a spelling of the application name.
        let underscored = python::python_package_name(&package_name);
        let host = |host, package: Option<&str>, project: Option<&str>, default: &str| {
            host_package(
                host,
                package.unwrap_or(default),
                project,
                &root,
                &target_directory,
            )
        };
        let python = settings
            .python
            .as_ref()
            .map(|python| {
                let package = python.package.as_deref();
                let project = python.project.as_deref();
                host(Host::Python, package, project, &underscored)
            })
            .transpose()?;
        let typescript = settings
            .typescript
            .as_ref()
            .map(|typescript| {
                let project = typescript.project.as_deref();
                let mut package = host(Host::TypeScript, None, project, &package_name)?;
                if let Some(name) = npm_name(&package.project) {
                    validation::validate_typescript_package(&name)
                        .context("invalid `name` in the npm project's package.json")?;
                    package.package = name;
                }
                Ok::<_, anyhow::Error>(package)
            })
            .transpose()?;
        let enabled: Vec<&HostPackage> = [&python, &typescript].into_iter().flatten().collect();
        check_separate_projects(&enabled)?;
        let backend = settings
            .typescript
            .as_ref()
            .map(|typescript| typescript.backend)
            .unwrap_or_default();

        let workspace_root = index.metadata.workspace_root.clone();
        let workspace_settings = resolving.workspace_settings(&workspace_root)?;
        let workspace_features = workspace_settings.features;
        let unified_features = if workspace_features == WorkspaceFeatures::Workspace {
            let mut kinds = vec![CompileKind::Discovery];
            if typescript.is_some() && backend == Backend::Wasm {
                kinds.push(CompileKind::Wasm);
            }
            if python.is_some() {
                kinds.push(CompileKind::Python);
            }
            if typescript.is_some() && backend == Backend::Node {
                kinds.push(CompileKind::Native);
            }
            resolving.unified_features(
                index,
                &workspace_settings,
                &configuration,
                &bimetal_dependency,
                toolchain.host(),
                &selected,
                &bimetal_id,
                &kinds,
                resolution,
            )?
        } else {
            UnifiedFeatures::default()
        };

        let linked_packages: Vec<LinkedPackage> = selected
            .iter()
            .map(|package| LinkedPackage {
                id: package.id.clone(),
                name: package.name.clone(),
                manifest: package.manifest_path.clone(),
            })
            .collect();

        Ok(Self {
            root,
            workspace_root,
            target_directory,
            linked_packages,
            external_apps,
            folders,
            source_roots,
            resolved_packages,
            local_package_ids,
            local_packages,
            bimetal_id,
            bimetal_dependency,
            workspace_features,
            unified_features,
            package_name,
            package_version,
            python,
            typescript,
            backend,
            resolution,
            configuration,
            toolchain,
            config,
        })
    }

    /// Return the canonical path of `bimetal.toml`.
    #[must_use]
    pub(crate) fn config_path(&self) -> &Path {
        &self.config.path
    }

    /// Return the packages of the enabled hosts.
    pub(crate) fn hosts(&self) -> impl Iterator<Item = &HostPackage> {
        [&self.python, &self.typescript].into_iter().flatten()
    }

    /// Return whether a host runs the application as a WebAssembly module.
    #[must_use]
    pub(super) fn builds_wasm(&self) -> bool {
        self.typescript.is_some() && self.backend == Backend::Wasm
    }

    /// Return the native builds that the enabled hosts need: the Python
    /// extension and the Node.js addon.
    #[must_use]
    pub(super) fn native_kinds(&self) -> Vec<CompileKind> {
        self.native_artifacts()
            .iter()
            .map(|artifact| artifact.kind)
            .collect()
    }

    /// Return the file name that the library of a native build is installed
    /// as, which macOS records in it.
    #[must_use]
    pub(super) fn shared_library_name(&self, kind: CompileKind) -> Option<String> {
        let artifacts = self.native_artifacts();
        let library = artifacts.iter().find(|artifact| artifact.kind == kind)?;
        Some(library.destination.file_name()?.to_str()?.to_owned())
    }

    /// Return every native file that the enabled hosts install for this
    /// platform. Git ignores them, so each platform builds its own.
    #[must_use]
    pub(super) fn native_artifacts(&self) -> Vec<NativeArtifact> {
        let artifact = |package: &HostPackage, kind, directory: &str| {
            let relative = output::native_file(package.host, directory, Platform::CURRENT);
            NativeArtifact {
                kind,
                destination: package.project.join(relative),
            }
        };
        let python = self.python.as_ref().map(|python| {
            let directory = python::python_package_directory(&python.package);
            artifact(python, CompileKind::Python, &directory)
        });
        let addon = self
            .typescript
            .as_ref()
            .filter(|_| self.backend == Backend::Node)
            .map(|typescript| artifact(typescript, CompileKind::Native, &self.package_name));
        python.into_iter().chain(addon).collect()
    }
}

/// Return the canonical `Cargo.toml` beside the `bimetal.toml` of `config`.
pub(super) fn cargo_manifest(config: &Config) -> Result<PathBuf> {
    paths::canonical(&config.root().join("Cargo.toml"))
        .with_context(|| format!("cannot find Cargo.toml beside {}", config.path.display()))
}

/// Return the package of `host`, after checking its name, in the project
/// that its table names or in the host's default one, relative to `root`,
/// the directory of `bimetal.toml`, and outside `target`, Cargo's target
/// directory.
fn host_package(
    host: Host,
    package: &str,
    project: Option<&str>,
    root: &Path,
    target: &Path,
) -> Result<HostPackage> {
    match host {
        Host::Python => validation::validate_python_package(package)?,
        Host::TypeScript => validation::validate_typescript_package(package)?,
    }
    let value = project.unwrap_or(host.default_project());
    let project = paths::project(root, target, value).with_context(|| {
        format!(
            "invalid `project` in the [{}] table of bimetal.toml",
            host.name()
        )
    })?;
    Ok(HostPackage {
        host,
        package: package.to_owned(),
        project,
    })
}

/// The npm package name that the `package.json` of `project` declares, if
/// any. The validation of `package.json` reports a missing or unreadable file.
fn npm_name(project: &Path) -> Option<String> {
    let source = std::fs::read_to_string(project.join("package.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&source).ok()?;
    manifest["name"].as_str().map(str::to_owned)
}

/// Reject hosts whose projects are the same folder or one inside the other,
/// where one host's generated files would mix with the other's.
fn check_separate_projects(hosts: &[&HostPackage]) -> Result<()> {
    for (index, first) in hosts.iter().enumerate() {
        for second in &hosts[index + 1..] {
            if first.project.starts_with(&second.project)
                || second.project.starts_with(&first.project)
            {
                bail!(
                    "the projects of [{}] and [{}] in bimetal.toml overlap, at {} and {}; give each host a folder of its own",
                    first.host.name(),
                    second.host.name(),
                    first.project.display(),
                    second.project.display()
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(host: Host, project: &str) -> HostPackage {
        HostPackage {
            host,
            package: "app".to_owned(),
            project: PathBuf::from(project),
        }
    }

    #[test]
    fn each_host_has_a_folder_of_its_own() {
        let python = package(Host::Python, "/app/python");
        let typescript = package(Host::TypeScript, "/app/typescript");
        check_separate_projects(&[&python, &typescript]).unwrap();
        check_separate_projects(&[&python]).unwrap();
        // A shared prefix of the name is not a shared folder.
        let near = package(Host::TypeScript, "/app/python-ts");
        check_separate_projects(&[&python, &near]).unwrap();

        for (first, second) in [
            ("/app/packages", "/app/packages"),
            ("/app/packages", "/app/packages/web"),
            ("/app/packages/web", "/app/packages"),
        ] {
            let error = check_separate_projects(&[
                &package(Host::Python, first),
                &package(Host::TypeScript, second),
            ])
            .unwrap_err()
            .to_string();
            assert!(
                error.contains("the projects of [python] and [typescript] in bimetal.toml overlap"),
                "{error}"
            );
        }
    }
}
