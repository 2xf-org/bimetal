//! The Bimetal applications that `[application] dependencies` names, whose
//! packages this application imports declarations from instead of
//! generating them again.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use bimetal_ir::{CargoPackageId, Namespace};

use crate::cargo::{self, ConfigFiles, Package as CargoPackage, Resolution, Toolchain};
use crate::config::{Config, WorkspaceSettings};
use crate::output;

use super::compile::CompileKind;
use super::packages::{BimetalDependency, MetadataIndex};
use super::snapshot::cargo_manifest;
use super::unify::{UnifiedFeatures, WorkspaceUnifier};
use super::{Project, checkout};

/// Another Bimetal application of the workspace, as its last build recorded
/// it.
#[derive(Debug, Clone)]
pub(crate) struct ExternalApplication {
    /// Its canonical `bimetal.toml`.
    pub(crate) config_path: PathBuf,
    /// Its application name.
    pub(crate) name: String,
    /// The namespace of each Cargo package whose declarations its packages
    /// hold, as segments below its root, from `[generated.namespaces]`.
    pub(crate) owners: BTreeMap<CargoPackageId, Vec<String>>,
    /// The hash of each model and error that it generated, by package name
    /// and then Rust path, from `[generated.declarations]`.
    pub(crate) declarations: BTreeMap<String, BTreeMap<String, String>>,
    /// Its Python package, when `[python]` turns it on.
    pub(crate) python: Option<ExternalPython>,
    /// Its npm package's name, when `[typescript]` turns it on.
    pub(crate) typescript: Option<String>,
}

impl ExternalApplication {
    /// Return the namespace of a declaration of `owner`, one of
    /// [`Self::owners`], in `rust_module`.
    ///
    /// # Panics
    ///
    /// When the application does not own `owner`.
    #[must_use]
    pub(crate) fn namespace(&self, owner: &CargoPackageId, rust_module: &str) -> Namespace {
        let package = self
            .owners
            .get(owner)
            .expect("a dependency application is asked only about its own packages");
        Namespace::new(package.clone(), rust_module)
    }

    /// Return the import package of its Python package.
    ///
    /// # Errors
    ///
    /// Returns an error when it turns on no Python package.
    pub(crate) fn python_package(&self) -> Result<&str> {
        self.python
            .as_ref()
            .map(|python| python.package.as_str())
            .with_context(|| self.missing_host("python"))
    }

    /// Return the name of its npm package.
    ///
    /// # Errors
    ///
    /// Returns an error when it turns on no npm package.
    pub(crate) fn npm_package(&self) -> Result<&str> {
        self.typescript
            .as_deref()
            .with_context(|| self.missing_host("typescript"))
    }

    /// Say that the host table `[host]` is missing, which an application
    /// that imports from this one through that host needs.
    #[must_use]
    pub(crate) fn missing_host(&self, host: &str) -> String {
        format!(
            "dependency `{}` turns on no {host} package, which this application imports its declarations from; add [{host}] to {}",
            self.name,
            self.config_path.display()
        )
    }

    /// Return what the generated code of an application that depends on
    /// this one reads from it, for that application's source fingerprint.
    #[must_use]
    pub(crate) fn fingerprint_source(&self) -> String {
        let mut source = format!("name:{}\n", self.name);
        for (owner, segments) in &self.owners {
            let _ = writeln!(source, "namespace:{owner}:{}", segments.join("/"));
        }
        for (package, declarations) in &self.declarations {
            for (path, hash) in declarations {
                let _ = writeln!(source, "declaration:{package}:{path}:{hash}");
            }
        }
        if let Some(python) = &self.python {
            let _ = writeln!(source, "python:{}:{}", python.package, python.distribution);
        }
        if let Some(typescript) = &self.typescript {
            let _ = writeln!(source, "typescript:{typescript}");
        }
        source
    }
}

/// The Python package of a dependency application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExternalPython {
    /// The import package, such as `acme.contracts`.
    pub(crate) package: String,
    /// The distribution that its `pyproject.toml` names, which the
    /// application's `pyproject.toml` must depend on.
    pub(crate) distribution: String,
}

/// What resolving the applications of one build has found: the
/// `bimetal.toml` of each application on the way to the one being resolved,
/// each dependency already resolved and checked, so that an application that
/// two others depend on is resolved and checked once, and the Cargo context
/// and toolchain of the application that the build is for.
#[derive(Debug, Default)]
pub(super) struct Resolving {
    stack: Vec<PathBuf>,
    resolved: BTreeMap<PathBuf, Resolved>,
    build: Option<(CargoContext, Toolchain)>,
    workspace_cache: checkout::WorkspaceCache,
    unifier: Option<WorkspaceUnifier>,
}

impl Resolving {
    /// Seed resolution with the toolchain already queried for the primary
    /// application in `root`.
    #[must_use]
    pub(super) fn with_build(
        root: &Path,
        configuration: &ConfigFiles,
        toolchain: Toolchain,
    ) -> Self {
        Self {
            stack: Vec::new(),
            resolved: BTreeMap::new(),
            build: Some((CargoContext::new(root, configuration), toolchain)),
            workspace_cache: checkout::WorkspaceCache::default(),
            unifier: None,
        }
    }

    /// Return the workspace's `[workspace.metadata.bimetal]` settings.
    pub(super) fn workspace_settings(
        &mut self,
        workspace_root: &Path,
    ) -> Result<WorkspaceSettings> {
        let manifest = self.workspace_cache.workspace_manifest(workspace_root)?;
        WorkspaceSettings::from_manifest(workspace_root, manifest)
    }

    /// Compute unified Cargo features for one application, reusing the
    /// workspace-wide [`WorkspaceUnifier`] across main and dependency
    /// applications.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn unified_features(
        &mut self,
        index: &MetadataIndex<'_>,
        workspace_settings: &WorkspaceSettings,
        configuration: &ConfigFiles,
        bimetal_dependency: &BimetalDependency,
        host: &str,
        selected: &[&CargoPackage],
        bimetal_id: &str,
        kinds: &[CompileKind],
        resolution: Resolution,
    ) -> Result<UnifiedFeatures> {
        if self.unifier.is_none() {
            let manifest = self
                .workspace_cache
                .workspace_manifest(&index.metadata.workspace_root)?;
            self.unifier = Some(WorkspaceUnifier::new(
                index,
                manifest,
                workspace_settings,
                bimetal_dependency,
                host,
            )?);
        }
        self.unifier
            .as_mut()
            .expect("unifier initialized above")
            .for_application(
                index,
                configuration,
                selected,
                bimetal_id,
                kinds,
                resolution,
            )
    }

    /// Return the toolchain of the application in `root`, which Cargo
    /// configures with `configuration`. Asking rustc is most of what
    /// resolving a dependency costs, so a dependency in the same Cargo
    /// context as the application that the build is for takes its toolchain.
    pub(super) fn toolchain(
        &mut self,
        root: &Path,
        configuration: &ConfigFiles,
    ) -> Result<Toolchain> {
        let context = CargoContext::new(root, configuration);
        match &self.build {
            Some((build, toolchain)) if *build == context => Ok(toolchain.clone()),
            Some(_) => Toolchain::query(root, configuration),
            None => {
                let toolchain = Toolchain::query(root, configuration)?;
                self.build = Some((context, toolchain.clone()));
                Ok(toolchain)
            }
        }
    }

    /// Return whether Cargo, run in `root` with `configuration`, sees what it
    /// sees for the application that the build is for.
    pub(super) fn shares_context(&self, root: &Path, configuration: &ConfigFiles) -> bool {
        self.build
            .as_ref()
            .is_some_and(|(build, _)| *build == CargoContext::new(root, configuration))
    }

    /// Borrow the shared workspace file/manifest cache for multi-app commands.
    pub(super) fn workspace_cache_mut(&mut self) -> &mut checkout::WorkspaceCache {
        &mut self.workspace_cache
    }

    /// Clear cached resolved dependency applications between topological build
    /// waves so later waves read freshly updated `bimetal.toml` records.
    pub(super) fn clear_resolved(&mut self) {
        self.resolved.clear();
    }
}

/// What Cargo and rustup read in a folder that can change how they resolve
/// and compile: the Cargo configuration files, which include `build.rustc`,
/// and the nearest `rust-toolchain` file.
#[derive(Debug, PartialEq, Eq)]
struct CargoContext {
    configuration: Vec<PathBuf>,
    toolchain_file: Option<PathBuf>,
}

impl CargoContext {
    fn new(root: &Path, configuration: &ConfigFiles) -> Self {
        Self {
            configuration: configuration.paths().to_vec(),
            toolchain_file: Toolchain::file(root),
        }
    }
}

/// A dependency that is current, with the applications that it depends on.
#[derive(Debug, Clone)]
struct Resolved {
    application: ExternalApplication,
    dependencies: Vec<ExternalApplication>,
}

/// Return the applications that `config` depends on, directly or through
/// one another, each once. `selected` are this application's own Cargo
/// packages.
///
/// # Errors
///
/// Returns an error when a dependency is not an application of the same
/// Cargo workspace, when the dependencies form a cycle, when one is out of
/// date, or when two applications own the same Cargo package.
pub(super) fn resolve(
    config: &Config,
    index: &MetadataIndex<'_>,
    selected: &[&CargoPackage],
    resolution: Resolution,
    resolving: &mut Resolving,
) -> Result<Vec<ExternalApplication>> {
    resolving.stack.push(config.path.clone());
    let applications = resolve_dependencies(config, index, resolution, resolving);
    resolving.stack.pop();
    let applications = applications?;
    let own: BTreeSet<&str> = selected
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    check_owners(applications.values(), &own)?;
    Ok(applications.into_values().collect())
}

/// Return the applications that `config` depends on, directly or through
/// one another, by their `bimetal.toml`, while `config` is the last on the
/// stack of `resolving`.
fn resolve_dependencies(
    config: &Config,
    index: &MetadataIndex<'_>,
    resolution: Resolution,
    resolving: &mut Resolving,
) -> Result<BTreeMap<PathBuf, ExternalApplication>> {
    let mut applications = BTreeMap::new();
    for entry in &config.settings.application.dependencies {
        let path = Config::find(Some(&config.root().join(entry)))?;
        let dependency = Config::read(&path).with_context(|| {
            format!(
                "invalid entry `{entry}` in `dependencies` of {}",
                config.path.display()
            )
        })?;
        if let Some(start) = resolving
            .stack
            .iter()
            .position(|path| *path == dependency.path)
        {
            let cycle: Vec<String> = resolving.stack[start..]
                .iter()
                .chain([&dependency.path])
                .map(|path| path.display().to_string())
                .collect();
            bail!(
                "Bimetal applications depend on each other in a cycle: {}",
                cycle.join(" -> ")
            );
        }
        let resolved = match resolving.resolved.get(&dependency.path) {
            Some(resolved) => resolved.clone(),
            None => {
                let path = dependency.path.clone();
                let root = dependency.root().to_path_buf();
                let configuration = ConfigFiles::discover(&root, cargo::home(&root).as_deref())?;
                // Cargo resolves the workspace by the configuration of the
                // folder it runs in, so a dependency whose folder adds to it
                // reads its own metadata.
                let own;
                let own_index;
                let dependency_index = if resolving.shares_context(&root, &configuration) {
                    index
                } else {
                    own = cargo::metadata(&cargo_manifest(&dependency)?, &root, resolution)?;
                    own_index = MetadataIndex::new(&own);
                    &own_index
                };
                let mut project = Project::resolve(
                    dependency,
                    dependency_index,
                    configuration,
                    resolution,
                    resolving,
                )
                .with_context(|| format!("in dependency `{entry}` of {}", config.path.display()))?;
                check_current(&mut project, &mut resolving.workspace_cache)?;
                let resolved = Resolved {
                    application: external_application(&project)?,
                    dependencies: project.external_apps,
                };
                resolving.resolved.insert(path, resolved.clone());
                resolved
            }
        };
        for application in resolved
            .dependencies
            .into_iter()
            .chain([resolved.application])
        {
            applications.insert(application.config_path.clone(), application);
        }
    }
    Ok(applications)
}

/// Reject two applications that generate the declarations of one Cargo
/// package, as a declaration then has two classes. `own` are the Cargo
/// packages of the application that depends on `applications`.
fn check_owners<'a>(
    applications: impl IntoIterator<Item = &'a ExternalApplication>,
    own: &BTreeSet<&str>,
) -> Result<()> {
    let mut claimed: BTreeMap<&CargoPackageId, &str> = BTreeMap::new();
    for application in applications {
        for owner in application.owners.keys() {
            if own.contains(owner.0.as_str()) {
                bail!(
                    "Cargo package `{owner}` is a package of this application, and dependency `{}` ({}) generates its declarations too; remove it from `additional_packages` or from that application",
                    application.name,
                    application.config_path.display()
                );
            }
            if let Some(other) = claimed.insert(owner, &application.name) {
                bail!(
                    "dependencies `{other}` and `{}` both generate the declarations of Cargo package `{owner}`; make it an application of its own that both list in `dependencies`, or link it into one of them only",
                    application.name
                );
            }
        }
    }
    Ok(())
}

/// Reject a dependency whose generated packages no longer match its
/// sources, as its `bimetal.toml` would then describe them wrongly. When the
/// toolchain that it took from the build leaves it out of date, it is
/// checked again with its own, as rustup's directory overrides, which
/// [`CargoContext`] doesn't read, can give it another.
fn check_current(project: &mut Project, cache: &mut checkout::WorkspaceCache) -> Result<()> {
    let config = &project.config;
    if config.generated.output_fingerprint.is_none() {
        return stale(project, "has not been built");
    }
    if is_current(project, cache)? {
        return Ok(());
    }
    let own = Toolchain::query(project.config.root(), &project.configuration)?;
    if own.identity() != project.toolchain.identity() {
        project.toolchain = own;
        if is_current(project, cache)? {
            return Ok(());
        }
    }
    stale(project, "is out of date")
}

/// Return whether the generated packages of `project` match its sources.
fn is_current(project: &Project, cache: &mut checkout::WorkspaceCache) -> Result<bool> {
    let config = &project.config;
    let sources =
        checkout::source_fingerprint_cached(project, config, &config.generated.inputs, cache)?;
    output::generated_up_to_date(config, &sources)
}

/// Fail because the dependency `project` is in `state`.
fn stale(project: &Project, state: &str) -> Result<()> {
    bail!(
        "dependency `{}` {state}; run `bimetal build --config {}` first",
        project.package_name,
        project.config.path.display()
    )
}

/// Describe the dependency `project` from what its last build recorded.
fn external_application(project: &Project) -> Result<ExternalApplication> {
    let config = &project.config;
    let owners = config
        .generated
        .namespaces
        .iter()
        .map(|(package, segments)| (CargoPackageId::new(package.clone()), segments.clone()))
        .collect();
    let python = project
        .python
        .as_ref()
        .map(|python| {
            Ok::<_, anyhow::Error>(ExternalPython {
                package: python.package.clone(),
                distribution: distribution(&python.project)?,
            })
        })
        .transpose()?;
    Ok(ExternalApplication {
        config_path: config.path.clone(),
        name: project.package_name.clone(),
        owners,
        declarations: config.generated.declarations.clone(),
        python,
        typescript: project
            .typescript
            .as_ref()
            .map(|typescript| typescript.package.clone()),
    })
}

/// Return the distribution name that the `pyproject.toml` of `project`
/// declares.
fn distribution(project: &Path) -> Result<String> {
    let path = project.join("pyproject.toml");
    let source =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let manifest: toml::Table =
        toml::from_str(&source).with_context(|| format!("failed to parse {}", path.display()))?;
    manifest
        .get("project")
        .and_then(|project| project.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .with_context(|| format!("{} names no `[project] name`", path.display()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::paths;

    /// Resolve without the network, which the workspaces of these tests
    /// never need, as their `bimetal` has no dependencies.
    const RESOLUTION: Resolution = Resolution {
        locked: false,
        offline: true,
    };

    /// Write a Cargo workspace whose members are Bimetal applications, each
    /// named with the entries of its `[application] dependencies`, beside a
    /// stand-in for the `bimetal` runtime, and return the workspace's root
    /// and the stand-in's folder.
    fn workspace(applications: &[(&str, &[&str])]) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let parent = paths::canonical(directory.path()).unwrap();
        let runtime = parent.join("bimetal");
        fs::create_dir_all(runtime.join("src")).unwrap();
        fs::write(runtime.join("src/lib.rs"), "").unwrap();
        fs::write(
            runtime.join("Cargo.toml"),
            format!(
                "[package]\nname = \"bimetal\"\nversion = {:?}\nedition = \"2024\"\n",
                env!("CARGO_PKG_VERSION")
            ),
        )
        .unwrap();
        let root = parent.join("workspace");
        fs::create_dir(&root).unwrap();
        let members: Vec<String> = applications
            .iter()
            .map(|(name, _)| format!("{name:?}"))
            .collect();
        fs::write(
            root.join("Cargo.toml"),
            format!(
                "[workspace]\nresolver = \"3\"\nmembers = [{}]\n",
                members.join(", ")
            ),
        )
        .unwrap();
        for (name, dependencies) in applications {
            application(&root.join(name), name, dependencies, &runtime);
        }
        (directory, root, runtime)
    }

    /// Write the Bimetal application `name` in `directory`.
    fn application(directory: &Path, name: &str, dependencies: &[&str], runtime: &Path) {
        fs::create_dir_all(directory.join("src")).unwrap();
        fs::write(directory.join("src/lib.rs"), "").unwrap();
        fs::write(
            directory.join("Cargo.toml"),
            format!(
                "[package]\nname = {name:?}\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nbimetal = {{ path = {:?} }}\n",
                runtime.display().to_string()
            ),
        )
        .unwrap();
        fs::write(
            directory.join("bimetal.toml"),
            format!("[application]\ndependencies = {dependencies:?}\n\n[python]\n"),
        )
        .unwrap();
    }

    /// Return why the application in `directory` cannot be read.
    fn error(directory: &Path) -> String {
        let error = Project::read(&directory.join("bimetal.toml"), RESOLUTION)
            .expect_err("the application cannot be read");
        format!("{error:#}")
    }

    /// Return a dependency that generates the declarations of `owners`.
    fn dependency(name: &str, owners: &[&str]) -> ExternalApplication {
        ExternalApplication {
            config_path: PathBuf::from(format!("{name}/bimetal.toml")),
            name: name.to_owned(),
            owners: owners
                .iter()
                .map(|owner| (CargoPackageId::new((*owner).to_owned()), Vec::new()))
                .collect(),
            declarations: BTreeMap::new(),
            python: None,
            typescript: None,
        }
    }

    #[test]
    fn a_dependency_builds_first() {
        let (_directory, root, _) = workspace(&[("orders", &["../money"]), ("money", &[])]);
        let error = error(&root.join("orders"));
        assert!(
            error.contains("dependency `money` has not been built"),
            "{error}"
        );
        assert!(error.contains("run `bimetal build --config"), "{error}");
    }

    #[test]
    fn a_dependency_matches_its_sources() {
        let (_directory, root, _) = workspace(&[("orders", &["../money"]), ("money", &[])]);
        let config = root.join("money/bimetal.toml");
        let mut source = fs::read_to_string(&config).unwrap();
        source.push_str(
            "\n[generated]\nsource_fingerprint = \"0\"\noutput_fingerprint = \"0\"\ninputs = []\n",
        );
        fs::write(&config, source).unwrap();
        let error = error(&root.join("orders"));
        assert!(
            error.contains("dependency `money` is out of date"),
            "{error}"
        );
    }

    #[test]
    fn applications_share_a_cargo_context_unless_their_folders_change_it() {
        let (_directory, root, _) = workspace(&[("orders", &[]), ("money", &[]), ("tax", &[])]);
        let context = |name: &str| {
            let folder = root.join(name);
            let configuration = ConfigFiles::discover(&folder, None).unwrap();
            CargoContext::new(&folder, &configuration)
        };
        assert_eq!(context("orders"), context("money"));
        fs::write(root.join("tax/rust-toolchain.toml"), "[toolchain]\n").unwrap();
        assert_ne!(context("orders"), context("tax"));
        fs::remove_file(root.join("tax/rust-toolchain.toml")).unwrap();
        fs::create_dir(root.join("money/.cargo")).unwrap();
        fs::write(root.join("money/.cargo/config.toml"), "").unwrap();
        assert_ne!(context("orders"), context("money"));
    }

    #[test]
    fn applications_do_not_depend_on_each_other_in_a_cycle() {
        let (_directory, root, _) =
            workspace(&[("orders", &["../money"]), ("money", &["../orders"])]);
        let error = error(&root.join("orders"));
        assert!(error.contains("depend on each other in a cycle"), "{error}");
    }

    #[test]
    fn a_dependency_is_an_application_of_the_same_workspace() {
        let (_directory, root, runtime) = workspace(&[("orders", &["../elsewhere"])]);
        application(&root.join("elsewhere"), "elsewhere", &[], &runtime);
        let error = error(&root.join("orders"));
        assert!(
            error.contains("can depend only on applications of its own workspace"),
            "{error}"
        );
    }

    #[test]
    fn one_application_generates_the_declarations_of_a_package() {
        let money = dependency("money", &["money"]);
        let tax = dependency("tax", &["tax", "money"]);
        let error = check_owners([&money, &tax], &BTreeSet::from(["orders"])).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("dependencies `money` and `tax` both generate the declarations of Cargo package `money`"),
            "{error}"
        );
        let error = check_owners([&money], &BTreeSet::from(["orders", "money"])).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("`money` is a package of this application"),
            "{error}"
        );
        check_owners(
            [&money, &dependency("tax", &["tax"])],
            &BTreeSet::from(["orders"]),
        )
        .expect("each package has one application");
    }
}
