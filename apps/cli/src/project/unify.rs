//! Workspace-wide Cargo feature unification across Bimetal applications.
//!
//! When `[workspace.metadata.bimetal]` sets `features = "workspace"`, Bimetal
//! resolves one unified feature set for the packages declared in `applications`
//! (native builds) and `wasm` (WebAssembly builds) using Cargo's own resolver
//! (`cargo tree`), and projects only the shared crates reachable from each
//! application onto its link crate.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::thread;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cargo::{self, ConfigFiles, Package as CargoPackage, Resolution};
use crate::config::WorkspaceSettings;
use crate::literal;
use crate::output::{self, Fingerprint};

use super::compile::CompileKind;
use super::link;
use super::packages::{self, BimetalDependency, GitReference, MetadataIndex};

/// Cargo target triple for WebAssembly feature resolution.
const WASM_TARGET: &str = "wasm32-unknown-unknown";

/// Schema version for on-disk unification cache entries.
const CACHE_VERSION: &str = "v3";

/// Unified Cargo features to project onto one application's link crate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UnifiedFeatures {
    pub(super) discovery: TargetFeatures,
    pub(super) python: TargetFeatures,
    pub(super) node: TargetFeatures,
    pub(super) wasm: TargetFeatures,
    pub(super) portable_native: Vec<PortableFeature>,
    pub(super) portable_wasm: Vec<PortableFeature>,
}

/// Host-independent unified feature entry recorded in `bimetal.toml`'s source
/// fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct PortableFeature {
    pub(super) package: String,
    pub(super) version: String,
    pub(super) is_local: bool,
    pub(super) features: Vec<String>,
}

/// Whether [`UnifiedDependency::manifest_table`] emits `package = "..."`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PackageKey {
    Include,
    Omit,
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

    /// Return the host-independent fingerprint input for `bimetal.toml`:
    /// WebAssembly target features plus platform-independent metadata features
    /// for each participating unification scope.
    #[must_use]
    pub(super) fn portable_fingerprint_source(&self) -> String {
        let mut out = String::new();
        write_dependencies_fingerprint(&mut out, "wasm", "normal", &self.wasm.normal);
        write_portable_fingerprint(&mut out, "portable-wasm", &self.portable_wasm);
        write_portable_fingerprint(&mut out, "portable-native", &self.portable_native);
        out
    }

    /// Return the fingerprint of host-resolved unified features for
    /// `.bimetal/native.json`, or `None` when none are unified.
    #[must_use]
    pub(super) fn native_fingerprint(&self) -> Option<String> {
        if self.discovery.is_empty()
            && self.python.is_empty()
            && self.node.is_empty()
            && self.wasm.build.is_empty()
        {
            return None;
        }
        let mut out = String::new();
        write_target_fingerprint(&mut out, "discovery", &self.discovery);
        write_target_fingerprint(&mut out, "python", &self.python);
        write_target_fingerprint(&mut out, "node", &self.node);
        write_dependencies_fingerprint(&mut out, "wasm", "build", &self.wasm.build);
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
    // Portable fields come first so sorting never depends on local checkout paths.
    pub(super) package: String,
    pub(super) version: String,
    pub(super) default_features: bool,
    pub(super) features: Vec<String>,
    pub(super) source: DependencySource,
    /// Cargo package ID, matching `CargoPackage::id` in `cargo metadata`.
    pub(super) package_id: String,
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
    portable_graphs: BTreeMap<UnifyScope, PortableGraph>,
}

/// Resolved workspace application roots for native and WebAssembly scopes.
#[derive(Debug)]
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

/// Host-independent dependency graph and resolved features from `cargo metadata`
/// on a synthetic unification manifest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PortableGraph {
    edges: BTreeMap<String, Vec<String>>,
    features: BTreeMap<String, Vec<String>>,
    packages: BTreeMap<String, PortablePackage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PortablePackage {
    name: String,
    version: String,
    is_local: bool,
    dependable: bool,
}

impl PortableGraph {
    /// Extract non-dev edges and platform-independent resolved features from
    /// `cargo metadata` output.
    fn from_metadata(metadata: &cargo::Metadata) -> Self {
        let mut edges = BTreeMap::new();
        let mut features = BTreeMap::new();
        for node in &metadata.resolve.nodes {
            let mut child_set = BTreeSet::new();
            for dependency in &node.dependencies {
                let participates = dependency.kinds.is_empty()
                    || dependency
                        .kinds
                        .iter()
                        .any(|kind| !matches!(kind.kind.as_deref(), Some("dev")));
                if participates {
                    child_set.insert(dependency.package.clone());
                }
            }
            if !child_set.is_empty() {
                edges.insert(node.id.clone(), child_set.into_iter().collect());
            }
            if !node.features.is_empty() {
                let mut sorted = node.features.clone();
                sorted.sort();
                sorted.dedup();
                features.insert(node.id.clone(), sorted);
            }
        }
        let packages = metadata
            .packages
            .iter()
            .map(|package| {
                (
                    package.id.clone(),
                    PortablePackage {
                        name: package.name.clone(),
                        version: package.version.clone(),
                        is_local: package.source.is_none(),
                        dependable: has_dependable_library(package),
                    },
                )
            })
            .collect();
        Self {
            edges,
            features,
            packages,
        }
    }
}

/// Synthetic unification manifest, lockfile resolution mode, and any
/// `cargo metadata` already computed while seeding its lockfile.
struct PreparedScope {
    manifest: PathBuf,
    resolution: Resolution,
    metadata: Option<cargo::Metadata>,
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
    /// Resolve the packages declared in `[workspace.metadata.bimetal]` and
    /// prepare a lazy, disk-cached unifier for `host`.
    pub(super) fn new(
        index: &MetadataIndex<'_>,
        workspace_manifest: &toml::Table,
        workspace_settings: &WorkspaceSettings,
        bimetal_dependency: &BimetalDependency,
        host: &str,
    ) -> Result<Self> {
        let workspace_root = index.metadata.workspace_root.clone();
        let unify_dir =
            link::link_crates_directory(&index.metadata.target_directory, &workspace_root)
                .join("unify");
        let apps = resolve_workspace_apps(index, workspace_settings)?;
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
            portable_graphs: BTreeMap::new(),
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
        validate_application_membership(
            &self.workspace_root,
            &self.native_roots,
            &self.wasm_roots,
            selected,
            kinds,
        )?;
        let this_ids: HashSet<&str> = selected.iter().map(|package| package.id.as_str()).collect();
        let needed: Vec<CompileKind> = kinds
            .iter()
            .copied()
            .filter(|kind| self.has_other_roots(*kind, &this_ids))
            .collect();
        let scope_set: BTreeSet<UnifyScope> =
            needed.iter().map(|kind| scope_for_kind(*kind)).collect();
        let needed_scopes: Vec<UnifyScope> = scope_set.into_iter().collect();
        self.ensure_graphs(index, configuration, &needed, &needed_scopes, resolution)?;

        let mut unified = UnifiedFeatures::default();
        for kind in needed {
            let Some(graph) = self.graphs.get(&kind) else {
                continue;
            };
            let target = project_for_application(
                index,
                configuration,
                graph,
                self.scope_roots(scope_for_kind(kind)),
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
        for scope in needed_scopes {
            let Some(graph) = self.portable_graphs.get(&scope) else {
                continue;
            };
            let features = project_portable(graph, self.scope_roots(scope), &this_ids, bimetal_id);
            match scope {
                UnifyScope::Native => unified.portable_native = features,
                UnifyScope::Wasm => unified.portable_wasm = features,
            }
        }
        Ok(unified)
    }

    fn scope_roots(&self, scope: UnifyScope) -> &[RootPackage] {
        match scope {
            UnifyScope::Wasm => &self.wasm_roots,
            UnifyScope::Native => &self.native_roots,
        }
    }

    fn has_other_roots(&self, kind: CompileKind, this_ids: &HashSet<&str>) -> bool {
        self.scope_roots(scope_for_kind(kind))
            .iter()
            .any(|root| !this_ids.contains(root.id.as_str()))
    }

    /// Load requested graphs from the disk cache or run `cargo tree` and
    /// `cargo metadata` under an exclusive workspace lock on cache miss.
    fn ensure_graphs(
        &mut self,
        index: &MetadataIndex<'_>,
        configuration: &ConfigFiles,
        kinds: &[CompileKind],
        scopes: &[UnifyScope],
        resolution: Resolution,
    ) -> Result<()> {
        let missing_kinds: Vec<CompileKind> = kinds
            .iter()
            .copied()
            .filter(|kind| !self.graphs.contains_key(kind))
            .collect();
        let missing_scopes: Vec<UnifyScope> = scopes
            .iter()
            .copied()
            .filter(|scope| !self.portable_graphs.contains_key(scope))
            .collect();
        if missing_kinds.is_empty() && missing_scopes.is_empty() {
            return Ok(());
        }
        let base_stamp = compute_base_stamp(
            &self.workspace_root,
            index,
            &self.apps_signature,
            configuration,
            resolution,
        )?;

        let mut uncached_kinds = Vec::new();
        for kind in missing_kinds {
            let stamp = kind_stamp(&base_stamp, kind, &self.host);
            if let Some(graph) = read_cached_graph(&self.unify_dir, kind, &self.host, &stamp) {
                self.graphs.insert(kind, graph);
            } else {
                uncached_kinds.push((kind, stamp));
            }
        }
        let mut uncached_scopes = Vec::new();
        for scope in missing_scopes {
            let stamp = portable_stamp(&base_stamp, scope);
            if let Some(graph) = read_cached_portable(&self.unify_dir, scope, &stamp) {
                self.portable_graphs.insert(scope, graph);
            } else {
                uncached_scopes.push((scope, stamp));
            }
        }
        if uncached_kinds.is_empty() && uncached_scopes.is_empty() {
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
        let mut to_resolve_kinds = Vec::new();
        for (kind, stamp) in uncached_kinds {
            if let Some(graph) = read_cached_graph(&self.unify_dir, kind, &self.host, &stamp) {
                self.graphs.insert(kind, graph);
            } else {
                to_resolve_kinds.push((kind, stamp));
            }
        }
        let mut to_resolve_scopes = Vec::new();
        for (scope, stamp) in uncached_scopes {
            if let Some(graph) = read_cached_portable(&self.unify_dir, scope, &stamp) {
                self.portable_graphs.insert(scope, graph);
            } else {
                to_resolve_scopes.push((scope, stamp));
            }
        }
        if to_resolve_kinds.is_empty() && to_resolve_scopes.is_empty() {
            return Ok(());
        }

        let mut prepared_scopes: BTreeMap<UnifyScope, PreparedScope> = BTreeMap::new();
        for &(kind, _) in &to_resolve_kinds {
            let scope = scope_for_kind(kind);
            if let Entry::Vacant(entry) = prepared_scopes.entry(scope) {
                let prepared = self.prepare_scope_manifest(scope, configuration, resolution)?;
                entry.insert(prepared);
            }
        }
        for &(scope, _) in &to_resolve_scopes {
            if let Entry::Vacant(entry) = prepared_scopes.entry(scope) {
                let prepared = self.prepare_scope_manifest(scope, configuration, resolution)?;
                entry.insert(prepared);
            }
        }

        let mut scopes_needing_metadata = Vec::new();
        for (scope, stamp) in to_resolve_scopes {
            if let Some(metadata) = prepared_scopes
                .get_mut(&scope)
                .and_then(|prepared| prepared.metadata.take())
            {
                let graph = PortableGraph::from_metadata(&metadata);
                write_cached_portable(&self.unify_dir, scope, &stamp, &graph)?;
                self.portable_graphs.insert(scope, graph);
            } else {
                scopes_needing_metadata.push((scope, stamp));
            }
        }

        let workspace_root = &self.workspace_root;
        let host = &self.host;
        let prepared_scopes = &prepared_scopes;
        let (tree_results, portable_results) = thread::scope(|scope| {
            let tree_handles: Vec<_> = to_resolve_kinds
                .into_iter()
                .map(|(kind, stamp)| {
                    let prepared = &prepared_scopes[&scope_for_kind(kind)];
                    let manifest = prepared.manifest.as_path();
                    let tree_resolution = prepared.resolution;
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
            let portable_handles: Vec<_> = scopes_needing_metadata
                .into_iter()
                .map(|(unify_scope, stamp)| {
                    let prepared = &prepared_scopes[&unify_scope];
                    let manifest = prepared.manifest.as_path();
                    let metadata_resolution = prepared.resolution;
                    scope.spawn(move || -> Result<(UnifyScope, String, PortableGraph)> {
                        let metadata =
                            cargo::metadata(manifest, workspace_root, metadata_resolution)
                                .context(
                                    "failed to resolve the Bimetal workspace unification manifest",
                                )?;
                        Ok((unify_scope, stamp, PortableGraph::from_metadata(&metadata)))
                    })
                })
                .collect();
            let tree_results: Vec<Result<(CompileKind, String, ResolvedGraph)>> = tree_handles
                .into_iter()
                .map(|handle| handle.join().expect("cargo tree thread panicked"))
                .collect();
            let portable_results: Vec<Result<(UnifyScope, String, PortableGraph)>> =
                portable_handles
                    .into_iter()
                    .map(|handle| handle.join().expect("cargo metadata thread panicked"))
                    .collect();
            (tree_results, portable_results)
        });

        for result in tree_results {
            let (kind, stamp, graph) = result?;
            write_cached_graph(&self.unify_dir, kind, &self.host, &stamp, &graph)?;
            self.graphs.insert(kind, graph);
        }
        for result in portable_results {
            let (scope, stamp, graph) = result?;
            write_cached_portable(&self.unify_dir, scope, &stamp, &graph)?;
            self.portable_graphs.insert(scope, graph);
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
    ) -> Result<PreparedScope> {
        let roots = self.scope_roots(scope);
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
        let lock_path = scope_dir.join("Cargo.lock");
        let lock_stamp_path = scope_dir.join(".bimetal-lock-stamp");
        let seed_resolution = Resolution {
            locked: false,
            offline: resolution.offline,
        };
        if !workspace_lock.is_file() {
            let _ = fs::remove_file(&lock_stamp_path);
            let metadata =
                cargo::metadata(&manifest_path, &self.workspace_root, seed_resolution)
                    .context("failed to resolve the Bimetal workspace unification manifest")?;
            return Ok(PreparedScope {
                manifest: manifest_path,
                resolution: Resolution {
                    locked: true,
                    offline: resolution.offline,
                },
                metadata: Some(metadata),
            });
        }

        let lock_stamp = scope_lock_stamp(&rendered, &workspace_lock, configuration, resolution)?;
        let cache_hit = lock_path.is_file()
            && fs::read_to_string(&lock_stamp_path)
                .ok()
                .is_some_and(|stored| stored.trim() == lock_stamp);
        let metadata = if cache_hit {
            None
        } else {
            let _ = fs::remove_file(&lock_stamp_path);
            fs::copy(&workspace_lock, &lock_path)
                .context("failed to seed the Bimetal workspace unification lockfile")?;
            let metadata =
                cargo::metadata(&manifest_path, &self.workspace_root, seed_resolution)
                    .context("failed to resolve the Bimetal workspace unification manifest")?;
            output::persist(&lock_stamp_path, format!("{lock_stamp}\n").as_bytes())?;
            Some(metadata)
        };
        Ok(PreparedScope {
            manifest: manifest_path,
            resolution: Resolution {
                locked: true,
                offline: resolution.offline,
            },
            metadata,
        })
    }
}

fn scope_for_kind(kind: CompileKind) -> UnifyScope {
    match kind {
        CompileKind::Wasm => UnifyScope::Wasm,
        CompileKind::Discovery | CompileKind::Python | CompileKind::Native => UnifyScope::Native,
    }
}

/// Resolve the packages declared in `[workspace.metadata.bimetal]` against
/// workspace metadata without reading sibling `bimetal.toml` files.
fn resolve_workspace_apps(
    index: &MetadataIndex<'_>,
    settings: &WorkspaceSettings,
) -> Result<WorkspaceApps> {
    let manifest_path = index.metadata.workspace_root.join("Cargo.toml");
    let members_by_name: HashMap<&str, &CargoPackage> = index
        .workspace_members()
        .iter()
        .map(|member| (member.name.as_str(), *member))
        .collect();

    let mut native_by_id: BTreeMap<String, RootPackage> = BTreeMap::new();
    for name in &settings.applications {
        let Some(member) = members_by_name.get(name.as_str()).copied() else {
            bail!(
                "[workspace.metadata.bimetal].applications in {} lists `{name}`, which is not a package of this Cargo workspace",
                manifest_path.display()
            );
        };
        if !has_dependable_library(member) {
            bail!(
                "[workspace.metadata.bimetal].applications in {} lists `{name}`, which has no library target",
                manifest_path.display()
            );
        }
        let manifest_dir = member
            .manifest_path
            .parent()
            .context("application Cargo manifest has no parent")?
            .to_path_buf();
        native_by_id.insert(
            member.id.clone(),
            RootPackage {
                id: member.id.clone(),
                name: member.name.clone(),
                manifest_dir,
            },
        );
    }

    let mut wasm_by_id: BTreeMap<String, RootPackage> = BTreeMap::new();
    for name in &settings.wasm {
        let member = members_by_name[name.as_str()];
        let root = native_by_id[member.id.as_str()].clone();
        wasm_by_id.insert(root.id.clone(), root);
    }

    let mut signature = String::new();
    for id in native_by_id.keys() {
        let _ = writeln!(signature, "native:{id}");
    }
    for id in wasm_by_id.keys() {
        let _ = writeln!(signature, "wasm:{id}");
    }

    Ok(WorkspaceApps {
        native_roots: native_by_id.into_values().collect(),
        wasm_roots: wasm_by_id.into_values().collect(),
        signature,
    })
}

/// Verify that the active application's linked packages are declared in
/// `[workspace.metadata.bimetal]` (and in `wasm` when this application builds
/// WebAssembly).
fn validate_application_membership(
    workspace_root: &Path,
    native_roots: &[RootPackage],
    wasm_roots: &[RootPackage],
    selected: &[&CargoPackage],
    kinds: &[CompileKind],
) -> Result<()> {
    let primary = selected
        .first()
        .copied()
        .context("a Bimetal application must select a primary Cargo package")?;
    let manifest_path = workspace_root.join("Cargo.toml");
    let builds_wasm = kinds.contains(&CompileKind::Wasm);

    for package in selected {
        if !native_roots.iter().any(|root| root.id == package.id) {
            bail!(
                "application `{}` links package `{}`, which is not listed in `[workspace.metadata.bimetal].applications` in {}",
                primary.name,
                package.name,
                manifest_path.display()
            );
        }
        if builds_wasm && !wasm_roots.iter().any(|root| root.id == package.id) {
            bail!(
                "application `{}` builds WebAssembly, so package `{}` must also be listed in `[workspace.metadata.bimetal].wasm` in {}",
                primary.name,
                package.name,
                manifest_path.display()
            );
        }
    }
    Ok(())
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
            package: package.name.clone(),
            version: package.version.clone(),
            default_features,
            features: explicit_features,
            source,
            package_id: package.id.clone(),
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

/// Project shared packages reachable from `this_ids` (plus `bimetal`) and at
/// least one other application in `scope_roots` from a host-independent
/// metadata graph.
fn project_portable(
    graph: &PortableGraph,
    scope_roots: &[RootPackage],
    this_ids: &HashSet<&str>,
    bimetal_id: &str,
) -> Vec<PortableFeature> {
    let mut this_seeds: Vec<&str> = this_ids.iter().copied().collect();
    this_seeds.push(bimetal_id);
    let other_seeds: Vec<&str> = scope_roots
        .iter()
        .filter(|root| !this_ids.contains(root.id.as_str()))
        .map(|root| root.id.as_str())
        .collect();
    if other_seeds.is_empty() {
        return Vec::new();
    }

    let this_reachable = reachable_ids(&graph.edges, &this_seeds);
    let other_reachable = reachable_ids(&graph.edges, &other_seeds);

    let mut projected = Vec::new();
    for id in this_reachable {
        if !other_reachable.contains(id) {
            continue;
        }
        let Some(features) = graph.features.get(id) else {
            continue;
        };
        if features.is_empty() {
            continue;
        }
        let Some(package) = graph.packages.get(id) else {
            continue;
        };
        if !package.dependable {
            continue;
        }
        projected.push(PortableFeature {
            package: package.name.clone(),
            version: package.version.clone(),
            is_local: package.is_local,
            features: features.clone(),
        });
    }
    projected.sort();
    projected.dedup();
    projected
}

fn reachable_ids<'a>(
    edges: &'a BTreeMap<String, Vec<String>>,
    seeds: &[&'a str],
) -> BTreeSet<&'a str> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    for &seed in seeds {
        if visited.insert(seed) {
            queue.push_back(seed);
        }
    }
    while let Some(current) = queue.pop_front() {
        let Some(children) = edges.get(current) else {
            continue;
        };
        for child in children {
            let child = child.as_str();
            if visited.insert(child) {
                queue.push_back(child);
            }
        }
    }
    visited
}

/// Resolve every external (non-workspace-member) normal and build dependency
/// reachable from `filter_roots` (plus `bimetal`) for `kind`, using the exact
/// Cargo features resolved by `cargo tree` across `unify_roots`.
///
/// Separating `unify_roots` from `filter_roots` lets `bimetal warmup --config`
/// and `bimetal warmup --package` narrow the compiled third-party crates to
/// selected packages while keeping the full workspace's unified features.
///
/// Any crate that is itself a workspace member or transitively depends on a
/// workspace member (for example through `[patch]`) is excluded so warmup
/// builds never compile workspace crates.
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_external_dependencies(
    index: &MetadataIndex<'_>,
    workspace_manifest: &toml::Table,
    configuration: &ConfigFiles,
    bimetal_dependency: &BimetalDependency,
    bimetal_id: &str,
    host: &str,
    unify_roots: &[&CargoPackage],
    filter_roots: &[&CargoPackage],
    kind: CompileKind,
    resolution: Resolution,
) -> Result<TargetFeatures> {
    let workspace_root = &index.metadata.workspace_root;
    let mut roots_by_id: BTreeMap<String, RootPackage> = BTreeMap::new();
    for package in unify_roots {
        let manifest_dir = package
            .manifest_path
            .parent()
            .with_context(|| {
                format!(
                    "{} has no parent directory",
                    package.manifest_path.display()
                )
            })?
            .to_path_buf();
        roots_by_id.insert(
            package.id.clone(),
            RootPackage {
                id: package.id.clone(),
                name: package.name.clone(),
                manifest_dir,
            },
        );
    }
    let roots: Vec<RootPackage> = roots_by_id.into_values().collect();
    let link_crates = link::link_crates_directory(&index.metadata.target_directory, workspace_root);
    let probe_dir = link_crates
        .join("warmup-probe")
        .join(link::kind_subdir(kind));
    output::persist(&probe_dir.join("src").join("lib.rs"), b"")?;

    let manifest_path = probe_dir.join("Cargo.toml");
    let rendered = render_unify_manifest(
        scope_for_kind(kind),
        &roots,
        bimetal_dependency,
        workspace_manifest,
        workspace_root,
    )?;
    output::persist(&manifest_path, rendered.as_bytes())?;

    let workspace_lock = workspace_root.join("Cargo.lock");
    let lock_path = probe_dir.join("Cargo.lock");
    let lock_stamp_path = probe_dir.join(".bimetal-lock-stamp");
    let seed_resolution = Resolution {
        locked: false,
        offline: resolution.offline,
    };
    if workspace_lock.is_file() {
        let lock_stamp = scope_lock_stamp(&rendered, &workspace_lock, configuration, resolution)?;
        let cache_hit = lock_path.is_file()
            && fs::read_to_string(&lock_stamp_path)
                .ok()
                .is_some_and(|stored| stored.trim() == lock_stamp);
        if !cache_hit {
            let _ = fs::remove_file(&lock_stamp_path);
            fs::copy(&workspace_lock, &lock_path)
                .context("failed to seed the Bimetal warmup probe lockfile")?;
            let _ = cargo::metadata(&manifest_path, workspace_root, seed_resolution)
                .context("failed to resolve the Bimetal warmup probe manifest")?;
            output::persist(&lock_stamp_path, format!("{lock_stamp}\n").as_bytes())?;
        }
    } else {
        let _ = fs::remove_file(&lock_stamp_path);
        let _ = cargo::metadata(&manifest_path, workspace_root, seed_resolution)
            .context("failed to resolve the Bimetal warmup probe manifest")?;
    }

    let (target, host_feature) = match kind {
        CompileKind::Discovery => (host, None),
        CompileKind::Python => (host, Some("bimetal/python")),
        CompileKind::Native => (host, Some("bimetal/node")),
        CompileKind::Wasm => (WASM_TARGET, None),
    };
    let tree_resolution = Resolution {
        locked: true,
        offline: resolution.offline,
    };
    let tree = cargo::tree(
        &manifest_path,
        workspace_root,
        target,
        host_feature,
        tree_resolution,
    )
    .with_context(|| {
        format!(
            "failed to resolve third-party dependencies for the {}",
            kind.label()
        )
    })?;
    let graph = parse_cargo_tree(&tree, index)?;

    let workspace_members: HashSet<&str> = index
        .metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    let mut seeds: Vec<NodeKey> = filter_roots
        .iter()
        .map(|root| NodeKey {
            package_id: root.id.clone(),
            is_host: false,
        })
        .collect();
    seeds.push(NodeKey {
        package_id: bimetal_id.to_owned(),
        is_host: false,
    });
    let reachable = reachable_nodes(&graph.edges, &seeds);

    // Exclude any node that reaches a workspace member so warmup never compiles
    // workspace crates (even via `[patch]`).
    let mut reverse: BTreeMap<NodeKey, Vec<NodeKey>> = BTreeMap::new();
    for (from, targets) in &graph.edges {
        for to in targets {
            reverse.entry(to.clone()).or_default().push(from.clone());
        }
    }
    let mut tainted: BTreeSet<NodeKey> = BTreeSet::new();
    let mut taint_queue: VecDeque<NodeKey> = VecDeque::new();
    for key in &reachable {
        if workspace_members.contains(key.package_id.as_str()) && tainted.insert(key.clone()) {
            taint_queue.push_back(key.clone());
        }
    }
    while let Some(node) = taint_queue.pop_front() {
        if let Some(parents) = reverse.get(&node) {
            for parent in parents {
                if tainted.insert(parent.clone()) {
                    taint_queue.push_back(parent.clone());
                }
            }
        }
    }

    let mut normal = Vec::new();
    let mut build = Vec::new();
    for key in reachable {
        if tainted.contains(&key) {
            continue;
        }
        let Some(package) = index.package_by_id(&key.package_id) else {
            continue;
        };
        if !has_warmup_library(package) {
            continue;
        }
        let Some(source) = dependency_source(package, configuration)? else {
            continue;
        };
        let features = graph.features.get(&key);
        let default_features =
            features.is_some_and(|list| list.iter().any(|feature| feature == "default"));
        let explicit_features: Vec<String> = features
            .map(|list| {
                list.iter()
                    .filter(|feature| feature.as_str() != "default")
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let dependency = UnifiedDependency {
            package: package.name.clone(),
            version: package.version.clone(),
            default_features,
            features: explicit_features,
            source,
            package_id: package.id.clone(),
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

/// Return whether `package` exposes a library or proc-macro target that a warmup
/// manifest can link in `[dependencies]` or `[build-dependencies]`.
fn has_warmup_library(package: &CargoPackage) -> bool {
    package.targets.iter().any(|target| {
        target
            .kind
            .iter()
            .any(|kind| matches!(kind.as_str(), "lib" | "rlib" | "dylib" | "proc-macro"))
    })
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
    fingerprint.add_bytes(&[0]);
    // Every `cargo tree` graph includes host-resolved build dependencies.
    fingerprint.add_bytes(host.as_bytes());
    fingerprint.finish()
}

fn portable_stamp(base_stamp: &str, scope: UnifyScope) -> String {
    let mut fingerprint = Fingerprint::new();
    fingerprint.add_bytes(base_stamp.as_bytes());
    fingerprint.add_bytes(&[0]);
    fingerprint.add_bytes(b"portable-");
    fingerprint.add_bytes(scope.dir_name().as_bytes());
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

fn kind_cache_stem(kind: CompileKind, host: &str) -> String {
    let sanitized_host: String = host
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    format!("{}-{sanitized_host}", kind_cache_name(kind))
}

#[derive(Serialize, Deserialize)]
struct CachedGraph {
    edges: Vec<(NodeKey, Vec<NodeKey>)>,
    features: Vec<(NodeKey, Vec<String>)>,
}

fn read_cached_graph(
    unify_dir: &Path,
    kind: CompileKind,
    host: &str,
    expected_stamp: &str,
) -> Option<ResolvedGraph> {
    let stem = kind_cache_stem(kind, host);
    let stored_stamp = fs::read_to_string(unify_dir.join(format!("{stem}.stamp"))).ok()?;
    if stored_stamp.trim() != expected_stamp {
        return None;
    }
    let bytes = fs::read(unify_dir.join(format!("{stem}.json"))).ok()?;
    let cached: CachedGraph = serde_json::from_slice(&bytes).ok()?;
    Some(ResolvedGraph {
        edges: cached.edges.into_iter().collect(),
        features: cached.features.into_iter().collect(),
    })
}

fn write_cached_graph(
    unify_dir: &Path,
    kind: CompileKind,
    host: &str,
    stamp: &str,
    graph: &ResolvedGraph,
) -> Result<()> {
    let stem = kind_cache_stem(kind, host);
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
    output::persist(&unify_dir.join(format!("{stem}.json")), &json)?;
    output::persist(
        &unify_dir.join(format!("{stem}.stamp")),
        format!("{stamp}\n").as_bytes(),
    )?;
    Ok(())
}

fn read_cached_portable(
    unify_dir: &Path,
    scope: UnifyScope,
    expected_stamp: &str,
) -> Option<PortableGraph> {
    let stem = format!("portable-{}", scope.dir_name());
    let stored_stamp = fs::read_to_string(unify_dir.join(format!("{stem}.stamp"))).ok()?;
    if stored_stamp.trim() != expected_stamp {
        return None;
    }
    let bytes = fs::read(unify_dir.join(format!("{stem}.json"))).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_cached_portable(
    unify_dir: &Path,
    scope: UnifyScope,
    stamp: &str,
    graph: &PortableGraph,
) -> Result<()> {
    let stem = format!("portable-{}", scope.dir_name());
    let json = serde_json::to_vec(graph).context("failed to serialize unified feature cache")?;
    output::persist(&unify_dir.join(format!("{stem}.json")), &json)?;
    output::persist(
        &unify_dir.join(format!("{stem}.stamp")),
        format!("{stamp}\n").as_bytes(),
    )?;
    Ok(())
}

fn write_target_fingerprint(out: &mut String, section: &str, target: &TargetFeatures) {
    write_dependencies_fingerprint(out, section, "normal", &target.normal);
    write_dependencies_fingerprint(out, section, "build", &target.build);
}

fn write_dependencies_fingerprint(
    out: &mut String,
    section: &str,
    edge_kind: &str,
    dependencies: &[UnifiedDependency],
) {
    for dep in dependencies {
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

fn write_portable_fingerprint(out: &mut String, section: &str, features: &[PortableFeature]) {
    for entry in features {
        let origin = if entry.is_local { "local" } else { "external" };
        let _ = writeln!(
            out,
            "{section}:{origin}:{}@{}:{}",
            entry.package,
            entry.version,
            entry.features.join(",")
        );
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
                        features: Vec::new(),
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
                        features: Vec::new(),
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

    #[test]
    fn portable_fingerprint_excludes_host_graphs_and_wasm_cache_keys_include_host() {
        let linux_dep = UnifiedDependency {
            package: "linux-raw-sys".to_owned(),
            version: "0.4.15".to_owned(),
            default_features: false,
            features: vec!["general".to_owned()],
            source: DependencySource::CratesIo,
            package_id: "linux-raw-sys".to_owned(),
        };
        let macos_dep = UnifiedDependency {
            package: "errno".to_owned(),
            version: "0.3.10".to_owned(),
            default_features: true,
            features: Vec::new(),
            source: DependencySource::CratesIo,
            package_id: "errno".to_owned(),
        };
        let shared_wasm = UnifiedDependency {
            package: "shared".to_owned(),
            version: "0.1.0".to_owned(),
            default_features: false,
            features: vec!["extra".to_owned()],
            source: DependencySource::Path(PathBuf::from("/work/shared")),
            package_id: "shared".to_owned(),
        };
        let portable = vec![PortableFeature {
            package: "shared".to_owned(),
            version: "0.1.0".to_owned(),
            is_local: true,
            features: vec!["extra".to_owned(), "linux_only".to_owned()],
        }];

        let linux = UnifiedFeatures {
            discovery: TargetFeatures {
                normal: vec![linux_dep.clone()],
                build: Vec::new(),
            },
            wasm: TargetFeatures {
                normal: vec![shared_wasm.clone()],
                build: vec![linux_dep],
            },
            portable_native: portable.clone(),
            portable_wasm: portable.clone(),
            ..UnifiedFeatures::default()
        };
        let macos = UnifiedFeatures {
            discovery: TargetFeatures {
                normal: vec![macos_dep.clone()],
                build: Vec::new(),
            },
            wasm: TargetFeatures {
                normal: vec![shared_wasm],
                build: vec![macos_dep],
            },
            portable_native: portable.clone(),
            portable_wasm: portable,
            ..UnifiedFeatures::default()
        };

        assert_eq!(
            linux.portable_fingerprint_source(),
            macos.portable_fingerprint_source(),
            "host-specific wasm build deps and discovery deps must not enter source_fingerprint"
        );
        assert_ne!(
            linux.native_fingerprint(),
            macos.native_fingerprint(),
            "host-resolved graphs must enter native_fingerprint"
        );
        assert_ne!(
            kind_stamp("base", CompileKind::Wasm, "x86_64-unknown-linux-gnu"),
            kind_stamp("base", CompileKind::Wasm, "aarch64-apple-darwin"),
            "wasm cache stamp must vary with host because the graph holds host build deps"
        );
        assert_eq!(
            portable_stamp("base", UnifyScope::Native),
            portable_stamp("base", UnifyScope::Native),
        );
    }

    #[test]
    fn portable_graph_ignores_dev_edges_and_projects_shared_features() {
        let packages = vec![
            test_package("app_a", "app_a", "0.1.0", None, "lib", &[]),
            test_package("app_b", "app_b", "0.1.0", None, "lib", &[]),
            test_package("bimetal", "bimetal", "0.1.0", None, "lib", &["arrow"]),
            test_package("shared", "shared", "0.1.0", None, "lib", &["linux_only"]),
            test_package("dev_only", "dev_only", "0.1.0", None, "lib", &["bench"]),
        ];
        let edge = |package: &str, kind: Option<&str>| Dependency {
            package: package.to_owned(),
            kinds: vec![DependencyKind {
                kind: kind.map(str::to_owned),
            }],
        };
        let metadata = Metadata {
            workspace_members: vec!["app_a".to_owned(), "app_b".to_owned()],
            workspace_root: PathBuf::from("/work"),
            target_directory: PathBuf::from("/work/target"),
            resolve: Resolve {
                nodes: vec![
                    Node {
                        id: "app_a".to_owned(),
                        dependencies: vec![
                            edge("bimetal", None),
                            edge("shared", None),
                            edge("dev_only", Some("dev")),
                        ],
                        features: Vec::new(),
                    },
                    Node {
                        id: "app_b".to_owned(),
                        dependencies: vec![
                            edge("bimetal", None),
                            edge("shared", Some("build")),
                            edge("dev_only", Some("dev")),
                        ],
                        features: Vec::new(),
                    },
                    Node {
                        id: "bimetal".to_owned(),
                        dependencies: Vec::new(),
                        features: vec!["arrow".to_owned()],
                    },
                    Node {
                        id: "shared".to_owned(),
                        dependencies: Vec::new(),
                        features: vec!["linux_only".to_owned()],
                    },
                    Node {
                        id: "dev_only".to_owned(),
                        dependencies: Vec::new(),
                        features: vec!["bench".to_owned()],
                    },
                ],
            },
            packages,
        };

        let graph = PortableGraph::from_metadata(&metadata);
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
        let projected = project_portable(&graph, &roots, &this_ids, "bimetal");
        let names: Vec<&str> = projected
            .iter()
            .map(|entry| entry.package.as_str())
            .collect();
        assert_eq!(names, ["bimetal", "shared"]);
        assert_eq!(projected[1].features, ["linux_only"]);
    }

    #[test]
    fn resolve_workspace_apps_uses_declared_packages_and_validates_membership() {
        let packages = vec![
            test_package("app_a", "app_a", "0.1.0", None, "lib", &[]),
            test_package("app_a_extra", "app_a_extra", "0.1.0", None, "lib", &[]),
            test_package("app_native", "app_native", "0.1.0", None, "lib", &[]),
            test_package("cli_bin", "cli_bin", "0.1.0", None, "bin", &[]),
        ];
        let metadata = Metadata {
            workspace_members: packages.iter().map(|package| package.id.clone()).collect(),
            workspace_root: PathBuf::from("/work"),
            target_directory: PathBuf::from("/work/target"),
            resolve: Resolve {
                nodes: packages
                    .iter()
                    .map(|package| Node {
                        id: package.id.clone(),
                        dependencies: Vec::<Dependency>::new(),
                        features: Vec::new(),
                    })
                    .collect(),
            },
            packages,
        };
        let index = MetadataIndex::new(&metadata);

        let settings = WorkspaceSettings {
            features: crate::config::WorkspaceFeatures::Workspace,
            applications: vec![
                "app_a".to_owned(),
                "app_a_extra".to_owned(),
                "app_native".to_owned(),
            ],
            wasm: vec!["app_a".to_owned(), "app_a_extra".to_owned()],
        };
        let resolved = resolve_workspace_apps(&index, &settings).expect("resolve declared apps");
        let native_names: Vec<&str> = resolved
            .native_roots
            .iter()
            .map(|root| root.name.as_str())
            .collect();
        let wasm_names: Vec<&str> = resolved
            .wasm_roots
            .iter()
            .map(|root| root.name.as_str())
            .collect();
        assert_eq!(native_names, ["app_a", "app_a_extra", "app_native"]);
        assert_eq!(wasm_names, ["app_a", "app_a_extra"]);

        let app_a = index.package_by_id("app_a").unwrap();
        let app_a_extra = index.package_by_id("app_a_extra").unwrap();
        let app_native = index.package_by_id("app_native").unwrap();
        validate_application_membership(
            &metadata.workspace_root,
            &resolved.native_roots,
            &resolved.wasm_roots,
            &[app_a, app_a_extra],
            &[CompileKind::Discovery, CompileKind::Wasm],
        )
        .expect("declared wasm app with additional package passes");
        validate_application_membership(
            &metadata.workspace_root,
            &resolved.native_roots,
            &resolved.wasm_roots,
            &[app_native],
            &[CompileKind::Discovery, CompileKind::Native],
        )
        .expect("declared native app passes");

        // Wasm app missing from `wasm` is rejected.
        let missing_wasm = validate_application_membership(
            &metadata.workspace_root,
            &resolved.native_roots,
            &resolved.wasm_roots,
            &[app_native],
            &[CompileKind::Discovery, CompileKind::Wasm],
        )
        .unwrap_err()
        .to_string();
        assert!(
            missing_wasm.contains("must also be listed in `[workspace.metadata.bimetal].wasm`"),
            "{missing_wasm}"
        );

        // A package in `wasm` may also be linked by a native-only app (via
        // `additional_packages`) or built with a temporary Python-only config.
        validate_application_membership(
            &metadata.workspace_root,
            &resolved.native_roots,
            &resolved.wasm_roots,
            &[app_native, app_a_extra],
            &[CompileKind::Discovery, CompileKind::Python],
        )
        .expect("python-only app sharing an additional_packages crate in wasm passes");
        validate_application_membership(
            &metadata.workspace_root,
            &resolved.native_roots,
            &resolved.wasm_roots,
            &[app_a],
            &[CompileKind::Discovery, CompileKind::Python],
        )
        .expect("wasm package built with a temporary python-only config passes");

        // Unknown workspace package and binary-only crate are rejected.
        let unknown = resolve_workspace_apps(
            &index,
            &WorkspaceSettings {
                features: crate::config::WorkspaceFeatures::Workspace,
                applications: vec!["missing".to_owned()],
                wasm: Vec::new(),
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            unknown.contains("is not a package of this Cargo workspace"),
            "{unknown}"
        );

        let bin_only = resolve_workspace_apps(
            &index,
            &WorkspaceSettings {
                features: crate::config::WorkspaceFeatures::Workspace,
                applications: vec!["cli_bin".to_owned()],
                wasm: Vec::new(),
            },
        )
        .unwrap_err()
        .to_string();
        assert!(bin_only.contains("has no library target"), "{bin_only}");
    }
}
