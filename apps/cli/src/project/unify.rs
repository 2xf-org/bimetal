//! Workspace-wide Cargo feature unification across Bimetal applications.
//!
//! When `[workspace.metadata.bimetal]` sets `features = "workspace"`, Bimetal
//! resolves one unified feature set for the workspace's applications using
//! Cargo's own resolver (`cargo tree`) and projects only the shared crates
//! reachable from each application onto its link crate. Native builds unify
//! across every Bimetal application in the workspace; WebAssembly builds unify
//! only across applications that build a WebAssembly module.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::thread;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::cargo::{self, ConfigFiles, Package as CargoPackage, Resolution};
use crate::config::{Backend, Config};
use crate::literal;
use crate::output::{self, Fingerprint};
use crate::paths;

use super::compile::CompileKind;
use super::link;
use super::packages::{self, BimetalDependency, GitReference, MetadataIndex};

/// Cargo target triple for WebAssembly feature resolution.
const WASM_TARGET: &str = "wasm32-unknown-unknown";

/// Schema version for on-disk unification cache entries.
const CACHE_VERSION: &str = "v1";

/// Unified Cargo features to project onto one application's link crate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UnifiedFeatures {
    pub(super) discovery: TargetFeatures,
    pub(super) python: TargetFeatures,
    pub(super) node: TargetFeatures,
    pub(super) wasm: TargetFeatures,
}

/// Whether [`UnifiedDependency::manifest_table`] emits `package = "..."`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PackageKey {
    Include,
    Omit,
}

/// Which unified dependencies enter a fingerprint section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FingerprintScope {
    All,
    PortableOnly,
}

impl UnifiedFeatures {
    /// Return the unified dependencies for one build kind.
    #[must_use]
    pub(super) fn for_kind(&self, kind: CompileKind) -> &TargetFeatures {
        match kind {
            CompileKind::Discovery => &self.discovery,
            CompileKind::Python => &self.python,
            CompileKind::Native => &self.node,
            CompileKind::Wasm => &self.wasm,
        }
    }

    /// Return the host-independent fingerprint input for `bimetal.toml`: all
    /// WebAssembly unified features plus local and `bimetal` discovery features.
    #[must_use]
    pub(super) fn portable_fingerprint_source(&self) -> String {
        let mut out = String::new();
        write_target_fingerprint(&mut out, "wasm", &self.wasm, FingerprintScope::All);
        write_target_fingerprint(
            &mut out,
            "discovery-portable",
            &self.discovery,
            FingerprintScope::PortableOnly,
        );
        out
    }

    /// Return the fingerprint of host-target native unified features for
    /// `.bimetal/native.json`, or `None` when no native features are unified.
    #[must_use]
    pub(super) fn native_fingerprint(&self) -> Option<String> {
        if self.discovery.is_empty() && self.python.is_empty() && self.node.is_empty() {
            return None;
        }
        let mut out = String::new();
        write_target_fingerprint(
            &mut out,
            "discovery",
            &self.discovery,
            FingerprintScope::All,
        );
        write_target_fingerprint(&mut out, "python", &self.python, FingerprintScope::All);
        write_target_fingerprint(&mut out, "node", &self.node, FingerprintScope::All);
        let mut fingerprint = Fingerprint::new();
        fingerprint.add_bytes(out.as_bytes());
        Some(fingerprint.finish())
    }
}

/// Normal (`[dependencies]`) and host (`[build-dependencies]`) unified
/// dependencies for one build kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct TargetFeatures {
    pub(super) normal: Vec<UnifiedDependency>,
    pub(super) build: Vec<UnifiedDependency>,
}

impl TargetFeatures {
    /// Return whether neither normal nor build dependencies carry unified features.
    #[must_use]
    pub(super) fn is_empty(&self) -> bool {
        self.normal.is_empty() && self.build.is_empty()
    }
}

/// One shared Cargo package and the unified feature set to request on it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct UnifiedDependency {
    /// Cargo package ID, matching `CargoPackage::id` in `cargo metadata`.
    pub(super) package_id: String,
    pub(super) package: String,
    pub(super) version: String,
    pub(super) source: DependencySource,
    pub(super) default_features: bool,
    pub(super) features: Vec<String>,
    /// True for local/path packages and `bimetal` itself, which exist on every host.
    pub(super) portable_identity: bool,
}

impl UnifiedDependency {
    /// Render the Cargo.toml inline table for this dependency, including
    /// `package`, source locator, `default-features`, and `features`.
    #[must_use]
    pub(super) fn manifest_table(&self, package_key: PackageKey) -> String {
        let mut fields = Vec::new();
        if package_key == PackageKey::Include {
            fields.push(format!("package = {}", literal::quoted(&self.package)));
        }
        match &self.source {
            DependencySource::CratesIo => {
                fields.push(format!(
                    "version = {}",
                    literal::quoted(&format!("={}", self.version))
                ));
            }
            DependencySource::Registry(registry) => {
                fields.push(format!(
                    "version = {}",
                    literal::quoted(&format!("={}", self.version))
                ));
                fields.push(format!("registry = {}", literal::quoted(registry)));
            }
            DependencySource::Path(path) => {
                fields.push(format!(
                    "path = {}",
                    literal::quoted(&path.to_string_lossy())
                ));
            }
            DependencySource::Git { url, reference } => {
                fields.push(format!("git = {}", literal::quoted(url)));
                if let Some(GitReference { key, value }) = reference {
                    fields.push(format!("{key} = {}", literal::quoted(value)));
                }
            }
        }
        if !self.default_features {
            fields.push("default-features = false".to_owned());
        }
        if !self.features.is_empty() {
            let quoted: Vec<String> = self
                .features
                .iter()
                .map(|feature| literal::quoted(feature))
                .collect();
            fields.push(format!("features = [{}]", quoted.join(", ")));
        }
        format!("{{ {} }}", fields.join(", "))
    }
}

/// Where a unified dependency comes from in Cargo's resolved graph.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum DependencySource {
    CratesIo,
    Registry(String),
    Path(PathBuf),
    Git {
        url: String,
        reference: Option<GitReference>,
    },
}

/// A Bimetal application root package included in a unification scope.
#[derive(Debug, Clone)]
struct RootPackage {
    id: String,
    name: String,
    manifest_dir: PathBuf,
}

/// Cached workspace-wide feature resolution shared across the primary
/// application and any dependency applications resolved in the same command.
#[derive(Debug)]
pub(super) struct WorkspaceUnifier {
    workspace_root: PathBuf,
    unify_dir: PathBuf,
    host: String,
    workspace_manifest: toml::Table,
    bimetal_dependency: BimetalDependency,
    native_roots: Vec<RootPackage>,
    wasm_roots: Vec<RootPackage>,
    apps_signature: String,
    graphs: BTreeMap<CompileKind, ResolvedGraph>,
}

/// Discovered workspace application roots for native and WebAssembly scopes.
struct WorkspaceApps {
    native_roots: Vec<RootPackage>,
    wasm_roots: Vec<RootPackage>,
    signature: String,
}

/// Parsed dependency graph and unified feature sets for one `cargo tree` run.
#[derive(Debug, Clone, Default)]
struct ResolvedGraph {
    /// Directed edges `(from_pkg_id, from_is_host) -> [(to_pkg_id, to_is_host)]`.
    edges: BTreeMap<NodeKey, Vec<NodeKey>>,
    /// Unified features resolved for each `(pkg_id, is_host)`.
    features: BTreeMap<NodeKey, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
struct NodeKey {
    package_id: String,
    is_host: bool,
}

/// Build scope determining which workspace applications enter the synthetic
/// unification manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum UnifyScope {
    Native,
    Wasm,
}

impl UnifyScope {
    const fn dir_name(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Wasm => "wasm",
        }
    }
}

impl WorkspaceUnifier {
    /// Discover all Bimetal applications in the workspace and prepare a lazy,
    /// disk-cached unifier for `host`.
    pub(super) fn new(
        index: &MetadataIndex<'_>,
        workspace_manifest: &toml::Table,
        bimetal_dependency: &BimetalDependency,
        host: &str,
    ) -> Result<Self> {
        let workspace_root = index.metadata.workspace_root.clone();
        let unify_dir =
            link::link_crates_directory(&index.metadata.target_directory, &workspace_root)
                .join("unify");
        let apps = discover_workspace_apps(index)?;
        Ok(Self {
            workspace_root,
            unify_dir,
            host: host.to_owned(),
            workspace_manifest: workspace_manifest.clone(),
            bimetal_dependency: bimetal_dependency.clone(),
            native_roots: apps.native_roots,
            wasm_roots: apps.wasm_roots,
            apps_signature: apps.signature,
            graphs: BTreeMap::new(),
        })
    }

    /// Compute the unified features for one application's `selected` packages
    /// and its enabled `kinds`.
    pub(super) fn for_application(
        &mut self,
        index: &MetadataIndex<'_>,
        configuration: &ConfigFiles,
        selected: &[&CargoPackage],
        bimetal_id: &str,
        kinds: &[CompileKind],
        resolution: Resolution,
    ) -> Result<UnifiedFeatures> {
        let this_ids: HashSet<&str> = selected.iter().map(|package| package.id.as_str()).collect();
        let needed: Vec<CompileKind> = kinds
            .iter()
            .copied()
            .filter(|kind| self.has_other_roots(*kind, &this_ids))
            .collect();
        self.ensure_graphs(index, configuration, &needed, resolution)?;

        let mut unified = UnifiedFeatures::default();
        for kind in needed {
            let Some(graph) = self.graphs.get(&kind) else {
                continue;
            };
            let target = project_for_application(
                index,
                configuration,
                graph,
                self.scope_roots(kind),
                &this_ids,
                bimetal_id,
            )?;
            match kind {
                CompileKind::Discovery => unified.discovery = target,
                CompileKind::Python => unified.python = target,
                CompileKind::Native => unified.node = target,
                CompileKind::Wasm => unified.wasm = target,
            }
        }
        Ok(unified)
    }

    fn scope_roots(&self, kind: CompileKind) -> &[RootPackage] {
        match kind {
            CompileKind::Wasm => &self.wasm_roots,
            CompileKind::Discovery | CompileKind::Python | CompileKind::Native => {
                &self.native_roots
            }
        }
    }

    fn has_other_roots(&self, kind: CompileKind, this_ids: &HashSet<&str>) -> bool {
        self.scope_roots(kind)
            .iter()
            .any(|root| !this_ids.contains(root.id.as_str()))
    }

    /// Load requested graphs from the disk cache or run `cargo tree` under an
    /// exclusive workspace lock on cache miss.
    fn ensure_graphs(
        &mut self,
        index: &MetadataIndex<'_>,
        configuration: &ConfigFiles,
        kinds: &[CompileKind],
        resolution: Resolution,
    ) -> Result<()> {
        let missing: Vec<CompileKind> = kinds
            .iter()
            .copied()
            .filter(|kind| !self.graphs.contains_key(kind))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let base_stamp = compute_base_stamp(
            &self.workspace_root,
            index,
            &self.apps_signature,
            configuration,
            resolution,
        )?;

        let mut uncached = Vec::new();
        for kind in missing {
            let stamp = kind_stamp(&base_stamp, kind, &self.host);
            if let Some(graph) = read_cached_graph(&self.unify_dir, kind, &stamp) {
                self.graphs.insert(kind, graph);
            } else {
                uncached.push((kind, stamp));
            }
        }
        if uncached.is_empty() {
            return Ok(());
        }

        fs::create_dir_all(&self.unify_dir)
            .with_context(|| format!("failed to create {}", self.unify_dir.display()))?;
        let lock_path = self.unify_dir.join("unify.lock");
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("failed to open {}", lock_path.display()))?;
        lock_file
            .lock()
            .with_context(|| format!("failed to lock {}", lock_path.display()))?;

        // Re-check disk cache after acquiring the lock in case another process
        // in the same workspace just populated it.
        let mut to_resolve = Vec::new();
        for (kind, stamp) in uncached {
            if let Some(graph) = read_cached_graph(&self.unify_dir, kind, &stamp) {
                self.graphs.insert(kind, graph);
            } else {
                to_resolve.push((kind, stamp));
            }
        }
        if to_resolve.is_empty() {
            return Ok(());
        }

        let mut prepared_scopes: BTreeMap<UnifyScope, (PathBuf, Resolution)> = BTreeMap::new();
        for &(kind, _) in &to_resolve {
            let scope = scope_for_kind(kind);
            if let Entry::Vacant(entry) = prepared_scopes.entry(scope) {
                let prepared = self.prepare_scope_manifest(scope, configuration, resolution)?;
                entry.insert(prepared);
            }
        }

        let workspace_root = &self.workspace_root;
        let host = &self.host;
        let prepared_scopes = &prepared_scopes;
        let results: Vec<Result<(CompileKind, String, ResolvedGraph)>> = thread::scope(|scope| {
            let handles: Vec<_> = to_resolve
                .into_iter()
                .map(|(kind, stamp)| {
                    let (manifest, tree_resolution) = &prepared_scopes[&scope_for_kind(kind)];
                    let manifest = manifest.as_path();
                    let tree_resolution = *tree_resolution;
                    scope.spawn(move || -> Result<(CompileKind, String, ResolvedGraph)> {
                        let (target, host_feature) = match kind {
                            CompileKind::Discovery => (host.as_str(), None),
                            CompileKind::Python => (host.as_str(), Some("bimetal/python")),
                            CompileKind::Native => (host.as_str(), Some("bimetal/node")),
                            CompileKind::Wasm => (WASM_TARGET, None),
                        };
                        let tree = cargo::tree(
                            manifest,
                            workspace_root,
                            target,
                            host_feature,
                            tree_resolution,
                        )
                        .with_context(|| {
                            format!(
                                "failed to unify workspace Cargo features for the {}",
                                kind.label()
                            )
                        })?;
                        let graph = parse_cargo_tree(&tree, index)?;
                        Ok((kind, stamp, graph))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("cargo tree thread panicked"))
                .collect()
        });

        for result in results {
            let (kind, stamp, graph) = result?;
            write_cached_graph(&self.unify_dir, kind, &stamp, &graph)?;
            self.graphs.insert(kind, graph);
        }
        Ok(())
    }

    /// Write the synthetic unification package and seed its `Cargo.lock` once
    /// so concurrent `cargo tree --locked` calls never race.
    fn prepare_scope_manifest(
        &self,
        scope: UnifyScope,
        configuration: &ConfigFiles,
        resolution: Resolution,
    ) -> Result<(PathBuf, Resolution)> {
        let roots = match scope {
            UnifyScope::Native => &self.native_roots,
            UnifyScope::Wasm => &self.wasm_roots,
        };
        let scope_dir = self.unify_dir.join(scope.dir_name());
        output::persist(&scope_dir.join("src").join("lib.rs"), b"")?;

        let manifest_path = scope_dir.join("Cargo.toml");
        let rendered = render_unify_manifest(
            scope,
            roots,
            &self.bimetal_dependency,
            &self.workspace_manifest,
            &self.workspace_root,
        )?;
        output::persist(&manifest_path, rendered.as_bytes())?;

        let workspace_lock = self.workspace_root.join("Cargo.lock");
        if !workspace_lock.is_file() {
            return Ok((
                manifest_path,
                Resolution {
                    locked: false,
                    offline: resolution.offline,
                },
            ));
        }

        let lock_path = scope_dir.join("Cargo.lock");
        let lock_stamp_path = scope_dir.join(".bimetal-lock-stamp");
        let lock_stamp = scope_lock_stamp(&rendered, &workspace_lock, configuration, resolution)?;
        let cache_hit = lock_path.is_file()
            && fs::read_to_string(&lock_stamp_path)
                .ok()
                .is_some_and(|stored| stored.trim() == lock_stamp);
        if !cache_hit {
            let _ = fs::remove_file(&lock_stamp_path);
            fs::copy(&workspace_lock, &lock_path)
                .context("failed to seed the Bimetal workspace unification lockfile")?;
            let seed_resolution = Resolution {
                locked: false,
                offline: resolution.offline,
            };
            let _ = cargo::metadata(&manifest_path, &self.workspace_root, seed_resolution)
                .context("failed to resolve the Bimetal workspace unification manifest")?;
            output::persist(&lock_stamp_path, format!("{lock_stamp}\n").as_bytes())?;
        }
        Ok((
            manifest_path,
            Resolution {
                locked: true,
                offline: resolution.offline,
            },
        ))
    }
}

fn scope_for_kind(kind: CompileKind) -> UnifyScope {
    match kind {
        CompileKind::Wasm => UnifyScope::Wasm,
        CompileKind::Discovery | CompileKind::Python | CompileKind::Native => UnifyScope::Native,
    }
}

/// Discover every Bimetal application in the Cargo workspace by scanning
/// workspace members for sibling `bimetal.toml` files.
fn discover_workspace_apps(index: &MetadataIndex<'_>) -> Result<WorkspaceApps> {
    let mut native_by_id: BTreeMap<String, RootPackage> = BTreeMap::new();
    let mut wasm_by_id: BTreeMap<String, RootPackage> = BTreeMap::new();
    let mut signature = String::new();

    for member in index.workspace_members() {
        let Some(directory) = member.manifest_path.parent() else {
            continue;
        };
        let config_path = directory.join("bimetal.toml");
        if !config_path.is_file() {
            continue;
        }
        let config = Config::read(&config_path)?;
        let canonical_manifest = paths::canonical(&member.manifest_path)
            .with_context(|| format!("cannot resolve {}", member.manifest_path.display()))?;
        let selected = packages::select_application_packages(
            index,
            &canonical_manifest,
            &config.settings.application.additional_packages,
        )?;
        let builds_wasm = config
            .settings
            .typescript
            .as_ref()
            .is_some_and(|typescript| typescript.backend == Backend::Wasm);
        let _ = writeln!(
            signature,
            "app:{}:wasm={builds_wasm}",
            member.manifest_path.display()
        );
        for package in selected {
            let _ = writeln!(signature, "  pkg:{}", package.id);
            let root = RootPackage {
                id: package.id.clone(),
                name: package.name.clone(),
                manifest_dir: package
                    .manifest_path
                    .parent()
                    .context("application Cargo manifest has no parent")?
                    .to_path_buf(),
            };
            native_by_id
                .entry(root.id.clone())
                .or_insert_with(|| root.clone());
            if builds_wasm {
                wasm_by_id.entry(root.id.clone()).or_insert(root);
            }
        }
    }

    Ok(WorkspaceApps {
        native_roots: native_by_id.into_values().collect(),
        wasm_roots: wasm_by_id.into_values().collect(),
        signature,
    })
}

/// Render the synthetic Cargo manifest used to invoke Cargo's feature resolver
/// across all participating applications in `scope`.
fn render_unify_manifest(
    scope: UnifyScope,
    roots: &[RootPackage],
    bimetal_dependency: &BimetalDependency,
    workspace_manifest: &toml::Table,
    workspace_root: &Path,
) -> Result<String> {
    let package_name = format!("bimetal-unify-{}", scope.dir_name());
    let mut manifest = format!(
        "[package]\nname = {}\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\n",
        literal::quoted(&package_name)
    );
    let _ = writeln!(
        manifest,
        "bimetal = {}",
        bimetal_dependency.manifest_value()
    );
    for (index, root) in roots.iter().enumerate() {
        let _ = writeln!(
            manifest,
            "bimetal_unify_app_{index} = {{ package = {}, path = {} }}",
            literal::quoted(&root.name),
            literal::quoted(&root.manifest_dir.to_string_lossy())
        );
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
    Ok(manifest)
}

/// Keep only shared crates reachable from `this_ids` (plus `bimetal`) and
/// at least one other application in `scope_roots`.
fn project_for_application(
    index: &MetadataIndex<'_>,
    configuration: &ConfigFiles,
    graph: &ResolvedGraph,
    scope_roots: &[RootPackage],
    this_ids: &HashSet<&str>,
    bimetal_id: &str,
) -> Result<TargetFeatures> {
    let mut this_seeds: Vec<NodeKey> = this_ids
        .iter()
        .map(|id| NodeKey {
            package_id: (*id).to_owned(),
            is_host: false,
        })
        .collect();
    this_seeds.push(NodeKey {
        package_id: bimetal_id.to_owned(),
        is_host: false,
    });
    let other_seeds: Vec<NodeKey> = scope_roots
        .iter()
        .filter(|root| !this_ids.contains(root.id.as_str()))
        .map(|root| NodeKey {
            package_id: root.id.clone(),
            is_host: false,
        })
        .collect();
    if other_seeds.is_empty() {
        return Ok(TargetFeatures::default());
    }

    let this_reachable = reachable_nodes(&graph.edges, &this_seeds);
    let other_reachable = reachable_nodes(&graph.edges, &other_seeds);

    let mut normal = Vec::new();
    let mut build = Vec::new();
    for key in this_reachable {
        if !other_reachable.contains(&key) {
            continue;
        }
        let Some(features) = graph.features.get(&key) else {
            continue;
        };
        if features.is_empty() {
            continue;
        }
        let Some(package) = index.package_by_id(&key.package_id) else {
            continue;
        };
        if !has_dependable_library(package) {
            continue;
        }
        let Some(source) = dependency_source(package, configuration)? else {
            continue;
        };
        let default_features = features.iter().any(|feature| feature == "default");
        let explicit_features: Vec<String> = features
            .iter()
            .filter(|feature| feature.as_str() != "default")
            .cloned()
            .collect();
        let dependency = UnifiedDependency {
            package_id: package.id.clone(),
            package: package.name.clone(),
            version: package.version.clone(),
            source,
            default_features,
            features: explicit_features,
            portable_identity: package.source.is_none() || package.id == bimetal_id,
        };
        if key.is_host {
            build.push(dependency);
        } else {
            normal.push(dependency);
        }
    }
    normal.sort();
    build.sort();
    Ok(TargetFeatures { normal, build })
}

/// Return whether `package` exposes a library or proc-macro target that a Cargo
/// manifest can declare in `[dependencies]` or `[build-dependencies]`.
fn has_dependable_library(package: &CargoPackage) -> bool {
    package.targets.iter().any(|target| {
        target.kind.iter().any(|kind| {
            matches!(
                kind.as_str(),
                "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro"
            )
        })
    })
}

/// Resolve the Cargo dependency source for `package`, or `None` for an unnamed
/// alternative registry.
fn dependency_source(
    package: &CargoPackage,
    configuration: &ConfigFiles,
) -> Result<Option<DependencySource>> {
    let Some(source) = package.source.as_deref() else {
        let directory = package.manifest_path.parent().with_context(|| {
            format!(
                "{} has no parent directory",
                package.manifest_path.display()
            )
        })?;
        return Ok(Some(DependencySource::Path(directory.to_path_buf())));
    };
    if source == packages::CRATES_IO {
        return Ok(Some(DependencySource::CratesIo));
    }
    if let Some((url, reference)) = packages::parse_git_source(source)? {
        return Ok(Some(DependencySource::Git { url, reference }));
    }
    if source.starts_with("registry+") || source.starts_with("sparse+") {
        return Ok(configuration
            .registry_name(source)
            .map(DependencySource::Registry));
    }
    Ok(None)
}

/// Walk `edges` from `seeds`, propagating `is_host` even when `cargo tree`
/// deduped a host subtree against an earlier target subtree.
fn reachable_nodes(
    edges: &BTreeMap<NodeKey, Vec<NodeKey>>,
    seeds: &[NodeKey],
) -> BTreeSet<NodeKey> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    for seed in seeds {
        if visited.insert(seed.clone()) {
            queue.push_back(seed.clone());
        }
    }
    while let Some(current) = queue.pop_front() {
        if let Some(children) = edges.get(&current) {
            for child in children {
                let next = NodeKey {
                    package_id: child.package_id.clone(),
                    is_host: current.is_host || child.is_host,
                };
                if visited.insert(next.clone()) {
                    queue.push_back(next);
                }
            }
        } else if current.is_host {
            let target_key = NodeKey {
                package_id: current.package_id.clone(),
                is_host: false,
            };
            if let Some(children) = edges.get(&target_key) {
                for child in children {
                    let next = NodeKey {
                        package_id: child.package_id.clone(),
                        is_host: true,
                    };
                    if visited.insert(next.clone()) {
                        queue.push_back(next);
                    }
                }
            }
        }
    }
    visited
}

/// Parse `cargo tree --charset ascii --prefix indent --edges no-dev --format "{p}|{f}"`
/// into directed `(package_id, is_host)` edges and unified feature lists.
fn parse_cargo_tree(output: &str, index: &MetadataIndex<'_>) -> Result<ResolvedGraph> {
    struct StackEntry {
        key: Option<NodeKey>,
        in_build_section: bool,
        is_host: bool,
    }

    let mut edges: BTreeMap<NodeKey, BTreeSet<NodeKey>> = BTreeMap::new();
    let mut features: BTreeMap<NodeKey, BTreeSet<String>> = BTreeMap::new();
    let mut stack: Vec<StackEntry> = Vec::new();

    for raw_line in output.lines() {
        if raw_line.trim().is_empty() {
            continue;
        }
        let (depth, payload) = split_tree_prefix(raw_line);
        if payload == "[build-dependencies]" {
            if let Some(entry) = stack.get_mut(depth) {
                entry.in_build_section = true;
            }
            continue;
        }
        if payload == "[dev-dependencies]" {
            continue;
        }

        let payload = payload.strip_suffix(" (*)").unwrap_or(payload);
        let Some((package_spec, feature_list)) = payload.rsplit_once('|') else {
            continue;
        };

        stack.truncate(depth);
        if depth == 0 {
            stack.push(StackEntry {
                key: None,
                in_build_section: false,
                is_host: false,
            });
            continue;
        }

        let Some(package) = match_tree_package(package_spec, index) else {
            stack.push(StackEntry {
                key: None,
                in_build_section: false,
                is_host: stack
                    .last()
                    .is_some_and(|parent| parent.is_host || parent.in_build_section),
            });
            continue;
        };

        let is_proc_macro = package
            .targets
            .iter()
            .any(|target| target.kind.iter().any(|kind| kind == "proc-macro"));
        let parent = stack.last();
        let is_host =
            is_proc_macro || parent.is_some_and(|entry| entry.is_host || entry.in_build_section);
        let node_key = NodeKey {
            package_id: package.id.clone(),
            is_host,
        };

        if let Some(parent_key) = parent.and_then(|entry| entry.key.as_ref()) {
            edges
                .entry(parent_key.clone())
                .or_default()
                .insert(node_key.clone());
        }

        let entry = features.entry(node_key.clone()).or_default();
        for feature in feature_list.split(',').map(str::trim) {
            if !feature.is_empty() && package.features.contains_key(feature) {
                entry.insert(feature.to_owned());
            }
        }

        stack.push(StackEntry {
            key: Some(node_key),
            in_build_section: false,
            is_host,
        });
    }

    Ok(ResolvedGraph {
        edges: edges
            .into_iter()
            .map(|(key, children)| (key, children.into_iter().collect()))
            .collect(),
        features: features
            .into_iter()
            .map(|(key, values)| (key, values.into_iter().collect()))
            .collect(),
    })
}

/// Split the 4-byte ASCII tree prefix groups (`"|   "`, `"    "`, `"|-- "`,
/// ``"`-- "``) from a `cargo tree --charset ascii --prefix indent` line.
fn split_tree_prefix(line: &str) -> (usize, &str) {
    let mut rest = line;
    let mut depth = 0;
    while rest.len() >= 4 {
        let prefix = &rest[..4];
        if matches!(prefix, "|   " | "    " | "|-- " | "`-- ") {
            depth += 1;
            rest = &rest[4..];
        } else {
            break;
        }
    }
    (depth, rest)
}

/// Match one `{p}` spec from `cargo tree` (such as `serde v1.0.229` or
/// `money v0.1.0 (/path/to/money)`) back to its resolved `CargoPackage`.
fn match_tree_package<'a>(spec: &str, index: &MetadataIndex<'a>) -> Option<&'a CargoPackage> {
    let (name, rest) = spec.split_once(' ')?;
    let rest = rest.strip_prefix('v')?;
    let (version, suffix) = match rest.split_once(' ') {
        Some((version, suffix)) => (version, suffix.trim()),
        None => (rest, ""),
    };
    let candidates = index.packages_by_name_version(name, version);
    match candidates.as_slice() {
        [] => None,
        [only] => Some(*only),
        many => {
            let suffix = suffix
                .strip_prefix("(proc-macro)")
                .map(str::trim)
                .unwrap_or(suffix);
            let location = suffix
                .strip_prefix('(')
                .and_then(|inner| inner.strip_suffix(')'));
            if let Some(location) = location {
                for candidate in many {
                    if candidate.source.is_none()
                        && candidate
                            .manifest_path
                            .parent()
                            .is_some_and(|dir| dir.to_string_lossy() == location)
                    {
                        return Some(*candidate);
                    }
                    if candidate
                        .source
                        .as_deref()
                        .is_some_and(|source| source.contains(location))
                    {
                        return Some(*candidate);
                    }
                }
            } else if let Some(crates_io) = many
                .iter()
                .find(|candidate| candidate.source.as_deref() == Some(packages::CRATES_IO))
            {
                return Some(*crates_io);
            }
            many.first().copied()
        }
    }
}

/// Hash all workspace manifests, lockfile, discovered application set, and Cargo
/// config files that can change workspace feature unification.
fn compute_base_stamp(
    workspace_root: &Path,
    index: &MetadataIndex<'_>,
    apps_signature: &str,
    configuration: &ConfigFiles,
    resolution: Resolution,
) -> Result<String> {
    let mut fingerprint = Fingerprint::new();
    let mut buffer = [0_u8; 64 * 1024];
    fingerprint.add_bytes(CACHE_VERSION.as_bytes());
    fingerprint.add_bytes(&[0]);
    fingerprint.add_input_with_buffer(
        "workspace:",
        "Cargo.toml",
        &workspace_root.join("Cargo.toml"),
        &mut buffer,
    )?;
    fingerprint.add_input_with_buffer(
        "lock:",
        "Cargo.lock",
        &workspace_root.join("Cargo.lock"),
        &mut buffer,
    )?;
    for package in index.local_packages() {
        let manifest = package.directory.join("Cargo.toml");
        fingerprint.add_input_with_buffer(
            "local:",
            &manifest.to_string_lossy(),
            &manifest,
            &mut buffer,
        )?;
    }
    fingerprint.add_bytes(b"apps:");
    fingerprint.add_bytes(apps_signature.as_bytes());
    fingerprint.add_bytes(&[0]);
    for path in configuration.paths() {
        fingerprint.add_input_with_buffer("config:", &path.to_string_lossy(), path, &mut buffer)?;
    }
    fingerprint.add_bytes(&[u8::from(resolution.offline)]);
    Ok(fingerprint.finish())
}

fn kind_stamp(base_stamp: &str, kind: CompileKind, host: &str) -> String {
    let mut fingerprint = Fingerprint::new();
    fingerprint.add_bytes(base_stamp.as_bytes());
    fingerprint.add_bytes(&[0]);
    fingerprint.add_bytes(kind_cache_name(kind).as_bytes());
    fingerprint.add_bytes(&[0]);
    let target = match kind {
        CompileKind::Wasm => WASM_TARGET,
        CompileKind::Discovery | CompileKind::Python | CompileKind::Native => host,
    };
    fingerprint.add_bytes(target.as_bytes());
    fingerprint.finish()
}

fn scope_lock_stamp(
    rendered_manifest: &str,
    workspace_lock: &Path,
    configuration: &ConfigFiles,
    resolution: Resolution,
) -> Result<String> {
    let mut fingerprint = Fingerprint::new();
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
    fingerprint.add_bytes(&[u8::from(resolution.offline)]);
    Ok(fingerprint.finish())
}

const fn kind_cache_name(kind: CompileKind) -> &'static str {
    match kind {
        CompileKind::Discovery => "discovery",
        CompileKind::Python => "python",
        CompileKind::Native => "node",
        CompileKind::Wasm => "wasm",
    }
}

#[derive(Serialize, Deserialize)]
struct CachedGraph {
    edges: Vec<(NodeKey, Vec<NodeKey>)>,
    features: Vec<(NodeKey, Vec<String>)>,
}

fn read_cached_graph(
    unify_dir: &Path,
    kind: CompileKind,
    expected_stamp: &str,
) -> Option<ResolvedGraph> {
    let name = kind_cache_name(kind);
    let stored_stamp = fs::read_to_string(unify_dir.join(format!("{name}.stamp"))).ok()?;
    if stored_stamp.trim() != expected_stamp {
        return None;
    }
    let bytes = fs::read(unify_dir.join(format!("{name}.json"))).ok()?;
    let cached: CachedGraph = serde_json::from_slice(&bytes).ok()?;
    Some(ResolvedGraph {
        edges: cached.edges.into_iter().collect(),
        features: cached.features.into_iter().collect(),
    })
}

fn write_cached_graph(
    unify_dir: &Path,
    kind: CompileKind,
    stamp: &str,
    graph: &ResolvedGraph,
) -> Result<()> {
    let name = kind_cache_name(kind);
    let cached = CachedGraph {
        edges: graph
            .edges
            .iter()
            .map(|(key, children)| (key.clone(), children.clone()))
            .collect(),
        features: graph
            .features
            .iter()
            .map(|(key, values)| (key.clone(), values.clone()))
            .collect(),
    };
    let json = serde_json::to_vec(&cached).context("failed to serialize unified feature cache")?;
    output::persist(&unify_dir.join(format!("{name}.json")), &json)?;
    output::persist(
        &unify_dir.join(format!("{name}.stamp")),
        format!("{stamp}\n").as_bytes(),
    )?;
    Ok(())
}

fn write_target_fingerprint(
    out: &mut String,
    section: &str,
    target: &TargetFeatures,
    scope: FingerprintScope,
) {
    for (edge_kind, deps) in [("normal", &target.normal), ("build", &target.build)] {
        for dep in deps {
            if scope == FingerprintScope::PortableOnly && !dep.portable_identity {
                continue;
            }
            let _ = writeln!(
                out,
                "{section}:{edge_kind}:{}@{}:default={}:{}",
                dep.package,
                dep.version,
                dep.default_features,
                dep.features.join(",")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cargo::{Dependency, DependencyKind, Metadata, Node, Resolve, Target};

    fn test_package(
        id: &str,
        name: &str,
        version: &str,
        source: Option<&str>,
        target_kind: &str,
        features: &[&str],
    ) -> CargoPackage {
        CargoPackage {
            id: id.to_owned(),
            name: name.to_owned(),
            version: version.to_owned(),
            manifest_path: PathBuf::from(format!("/work/{name}/Cargo.toml")),
            source: source.map(str::to_owned),
            targets: vec![Target {
                kind: vec![target_kind.to_owned()],
                crate_types: vec![target_kind.to_owned()],
            }],
            features: features
                .iter()
                .map(|feature| ((*feature).to_owned(), Vec::new()))
                .collect(),
        }
    }

    #[test]
    fn parses_target_build_and_proc_macro_features_and_excludes_unrelated_crates() {
        let packages = vec![
            test_package("app_a", "app_a", "0.1.0", None, "lib", &[]),
            test_package("app_b", "app_b", "0.1.0", None, "lib", &[]),
            test_package("bimetal", "bimetal", "0.1.0", None, "lib", &["arrow"]),
            test_package(
                "memchr",
                "memchr",
                "2.8.3",
                Some(packages::CRATES_IO),
                "lib",
                &["alloc", "default", "std"],
            ),
            test_package(
                "syn",
                "syn",
                "2.0.119",
                Some(packages::CRATES_IO),
                "lib",
                &["derive", "full"],
            ),
            test_package("pm", "pm", "0.1.0", None, "proc-macro", &[]),
            test_package(
                "zip",
                "zip",
                "2.0.0",
                Some(packages::CRATES_IO),
                "lib",
                &["deflate"],
            ),
        ];
        let metadata = Metadata {
            workspace_members: vec!["app_a".to_owned(), "app_b".to_owned()],
            workspace_root: PathBuf::from("/work"),
            target_directory: PathBuf::from("/work/target"),
            resolve: Resolve {
                nodes: packages
                    .iter()
                    .map(|package| Node {
                        id: package.id.clone(),
                        dependencies: Vec::<Dependency>::new(),
                    })
                    .collect(),
            },
            packages,
        };
        let index = MetadataIndex::new(&metadata);
        let tree_output = "\
bimetal-unify-native v0.0.0 (/work/target/unify)|
|-- bimetal v0.1.0 (/work/bimetal)|arrow
|-- app_a v0.1.0 (/work/app_a)|
|   |-- bimetal v0.1.0 (/work/bimetal)|arrow (*)
|   |-- memchr v2.8.3|alloc,default,std
|   `-- pm v0.1.0 (proc-macro) (/work/pm)|
|       `-- syn v2.0.119|derive,full
`-- app_b v0.1.0 (/work/app_b)|
    |-- bimetal v0.1.0 (/work/bimetal)|arrow (*)
    |-- zip v2.0.0|deflate
    |   `-- memchr v2.8.3|alloc,default,std (*)
    [build-dependencies]
    `-- syn v2.0.119|derive,full (*)
";
        let graph = parse_cargo_tree(tree_output, &index).expect("parse tree");
        let roots = vec![
            RootPackage {
                id: "app_a".to_owned(),
                name: "app_a".to_owned(),
                manifest_dir: PathBuf::from("/work/app_a"),
            },
            RootPackage {
                id: "app_b".to_owned(),
                name: "app_b".to_owned(),
                manifest_dir: PathBuf::from("/work/app_b"),
            },
        ];
        let this_ids = HashSet::from(["app_a"]);
        let projected = project_for_application(
            &index,
            &ConfigFiles::default(),
            &graph,
            &roots,
            &this_ids,
            "bimetal",
        )
        .expect("project");

        // `app_a` receives unified `bimetal` and `memchr` in normal deps, `syn`
        // in build deps, and never pulls in `app_b`'s `zip`.
        let normal_names: Vec<&str> = projected
            .normal
            .iter()
            .map(|dep| dep.package.as_str())
            .collect();
        assert_eq!(normal_names, ["bimetal", "memchr"]);
        let memchr = &projected.normal[1];
        assert!(memchr.default_features);
        assert_eq!(memchr.features, ["alloc", "std"]);

        let build_names: Vec<&str> = projected
            .build
            .iter()
            .map(|dep| dep.package.as_str())
            .collect();
        assert_eq!(build_names, ["syn"]);
        assert!(!projected.build[0].default_features);
        assert_eq!(projected.build[0].features, ["derive", "full"]);

        let _ = DependencyKind { kind: None };
    }

    #[test]
    fn match_tree_package_prefers_crates_io_when_no_location_suffix() {
        let packages = vec![
            test_package("dup-path", "dup", "1.0.0", None, "lib", &[]),
            test_package(
                "dup-crates",
                "dup",
                "1.0.0",
                Some(packages::CRATES_IO),
                "lib",
                &[],
            ),
        ];
        let metadata = Metadata {
            workspace_members: Vec::new(),
            workspace_root: PathBuf::from("/work"),
            target_directory: PathBuf::from("/work/target"),
            resolve: Resolve {
                nodes: packages
                    .iter()
                    .map(|package| Node {
                        id: package.id.clone(),
                        dependencies: Vec::<Dependency>::new(),
                    })
                    .collect(),
            },
            packages,
        };
        let index = MetadataIndex::new(&metadata);

        assert_eq!(
            match_tree_package("dup v1.0.0", &index).map(|package| package.id.as_str()),
            Some("dup-crates")
        );
        assert_eq!(
            match_tree_package("dup v1.0.0 (/work/dup)", &index).map(|package| package.id.as_str()),
            Some("dup-path")
        );
    }
}
