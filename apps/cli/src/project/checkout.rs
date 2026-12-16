//! The source fingerprint, which `bimetal.toml` records: what every checkout of
//! a commit has that can change the build, and the inputs of a build that
//! only this machine has.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use ignore::IncrementalIgnore;
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};

use crate::cargo::dep_info::Reads;
use crate::config::Config;
use crate::output::{self, Fingerprint, LocalInputs, Sources};
use crate::paths;

use super::link;
use super::{LockPackageKey, Project, SourceRoot};

/// Short-lived cache shared while resolving dependency applications of one
/// command so workspace `Cargo.toml`, `Cargo.lock`, and shared local package
/// manifests are read and parsed once across all dependency apps.
#[derive(Debug, Default)]
pub(super) struct WorkspaceCache {
    workspace_manifests: HashMap<PathBuf, toml::Table>,
    lockfiles: HashMap<PathBuf, Option<String>>,
    local_manifests: HashMap<PathBuf, LocalManifestCache>,
}

#[derive(Debug)]
struct LocalManifestCache {
    bytes: Option<Vec<u8>>,
    inherited: Option<BTreeSet<String>>,
}

impl WorkspaceCache {
    pub(super) fn workspace_manifest(&mut self, workspace_root: &Path) -> Result<&toml::Table> {
        if !self.workspace_manifests.contains_key(workspace_root) {
            let table = link::read_workspace_manifest(workspace_root)?;
            self.workspace_manifests
                .insert(workspace_root.to_path_buf(), table);
        }
        Ok(&self.workspace_manifests[workspace_root])
    }

    fn lockfile_source(&mut self, workspace_root: &Path) -> Result<Option<&str>> {
        if !self.lockfiles.contains_key(workspace_root) {
            let path = workspace_root.join("Cargo.lock");
            let source = match fs::read_to_string(&path) {
                Ok(source) => Some(source),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to read {}", path.display()));
                }
            };
            self.lockfiles.insert(workspace_root.to_path_buf(), source);
        }
        Ok(self.lockfiles[workspace_root].as_deref())
    }

    fn local_manifest(&mut self, source_root: &Path) -> Result<&LocalManifestCache> {
        if !self.local_manifests.contains_key(source_root) {
            let path = source_root.join("Cargo.toml");
            let bytes = match fs::read(&path) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to read {}", path.display()));
                }
            };
            self.local_manifests.insert(
                source_root.to_path_buf(),
                LocalManifestCache {
                    bytes,
                    inherited: None,
                },
            );
        }
        Ok(&self.local_manifests[source_root])
    }

    fn local_inherited(&mut self, source_root: &Path) -> Result<&BTreeSet<String>> {
        let _ = self.local_manifest(source_root)?;
        let entry = self
            .local_manifests
            .get_mut(source_root)
            .expect("local_manifest populated entry");
        if entry.inherited.is_none() {
            let path = source_root.join("Cargo.toml");
            let bytes = entry
                .bytes
                .as_deref()
                .with_context(|| format!("failed to read {}", path.display()))?;
            let names = parse_inherited_dependencies(&path, bytes)?;
            entry.inherited = Some(names);
        }
        Ok(entry.inherited.as_ref().expect("inherited populated above"))
    }
}

/// Hash what every checkout of the commit has that can change this
/// application's build: the relevant tables of the workspace manifest, the
/// manifests of the local packages, the reachable entries of the lockfile,
/// the toolchain, the checkout's Cargo configuration, `inputs`, the generator,
/// the user-owned tables of `bimetal.toml` and its dependencies, and the
/// folders that name the namespaces when `namespaces = "folders"`.
///
/// A fresh clone computes the same fingerprint on any host, without
/// building.
pub(super) fn source_fingerprint(
    project: &Project,
    config: &Config,
    inputs: &[String],
) -> Result<Sources> {
    let mut cache = WorkspaceCache::default();
    source_fingerprint_cached(project, config, inputs, &mut cache)
}

/// Compute [`source_fingerprint`] reusing workspace and local manifest reads
/// stored in `cache` across dependency applications.
pub(super) fn source_fingerprint_cached(
    project: &Project,
    config: &Config,
    inputs: &[String],
    cache: &mut WorkspaceCache,
) -> Result<Sources> {
    let mut fingerprint = Fingerprint::new();
    let mut buffer = [0_u8; 64 * 1024];
    for source_root in &project.source_roots {
        let _ = cache.local_manifest(&source_root.path)?;
    }
    add_workspace_manifest(
        &mut fingerprint,
        &project.workspace_root,
        &project.source_roots,
        cache,
    )?;
    add_lockfile(
        &mut fingerprint,
        &project.workspace_root,
        &project.resolved_packages,
        cache,
        &mut buffer,
    )?;
    // Cargo builds a package's `build.rs` when there is one, so creating it
    // changes the build before any dep-info file lists it.
    for source_root in &project.source_roots {
        let manifest_name = format!("{}/Cargo.toml", source_root.identity);
        fingerprint.add_bytes(b"manifest:");
        fingerprint.add_bytes(manifest_name.as_bytes());
        fingerprint.add_bytes(&[0]);
        match cache.local_manifest(&source_root.path)?.bytes.as_deref() {
            Some(bytes) => {
                fingerprint.add_bytes(&[1]);
                fingerprint.add_bytes(bytes);
                fingerprint.add_bytes(&[0]);
            }
            None => fingerprint.add_bytes(&[0]),
        }
        let build_script = format!("{}/build.rs", source_root.identity);
        fingerprint.add_input_with_buffer(
            "manifest:",
            &build_script,
            &source_root.path.join("build.rs"),
            &mut buffer,
        )?;
    }
    fingerprint.add_bytes(b"toolchain:");
    fingerprint.add_bytes(project.toolchain.identity().as_bytes());
    // Cargo configuration changes flags, features, and patches. Skip building
    // ignore matchers when no Cargo configuration file exists.
    if !project.configuration.paths().is_empty() {
        let mut checkout = Checkout::new(project);
        for path in project.configuration.paths() {
            let path = resolved(path)?;
            if let Some(name) = checkout.name(&path)? {
                fingerprint.add_input_with_buffer("configuration:", &name, &path, &mut buffer)?;
            }
        }
    }
    let unique: BTreeSet<&String> = inputs.iter().collect();
    let inputs: Vec<String> = unique.into_iter().cloned().collect();
    for input in &inputs {
        let path = project.workspace_root.join(paths::parse(input)?);
        fingerprint.add_input_with_buffer("input:", input, &path, &mut buffer)?;
    }
    fingerprint.add_bytes(env!("BIMETAL_GENERATOR_FINGERPRINT").as_bytes());
    fingerprint.add_bytes(config.settings_fingerprint_source()?.as_bytes());
    for dependency in &project.external_apps {
        fingerprint.add_bytes(b"dependency:");
        fingerprint.add_bytes(dependency.fingerprint_source().as_bytes());
    }
    if let Some(folders) = &project.folders {
        fingerprint.add_bytes(b"namespaces:");
        fingerprint.add_bytes(folders.fingerprint_source().as_bytes());
    }
    if project.workspace_features == crate::config::WorkspaceFeatures::Workspace {
        fingerprint.add_bytes(b"workspace-features:workspace\n");
        fingerprint.add_bytes(
            project
                .unified_features
                .portable_fingerprint_source()
                .as_bytes(),
        );
    }
    Ok(Sources {
        fingerprint: fingerprint.finish(),
        inputs,
    })
}

/// Hash the parts of the workspace `Cargo.toml` that can change this
/// application's build: the resolver, `[patch]`, `[replace]` and `[profile]`,
/// which the link crate copies, and `[workspace.package]`,
/// `[workspace.lints]` and the entries of `[workspace.dependencies]` that
/// the local packages in `source_roots` inherit. The members and the other
/// entries belong to the rest of the workspace.
fn add_workspace_manifest(
    fingerprint: &mut Fingerprint,
    workspace_root: &Path,
    source_roots: &[SourceRoot],
    cache: &mut WorkspaceCache,
) -> Result<()> {
    let has_workspace_deps = cache
        .workspace_manifest(workspace_root)?
        .get("workspace")
        .and_then(toml::Value::as_table)
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(toml::Value::as_table)
        .is_some();
    let inherited_names = if has_workspace_deps {
        let mut names = BTreeSet::new();
        for root in source_roots {
            names.extend(cache.local_inherited(&root.path)?.iter().cloned());
        }
        Some(names)
    } else {
        None
    };
    let manifest = cache.workspace_manifest(workspace_root)?;
    let mut scoped = toml::Table::new();
    scoped.insert(
        "resolver".to_owned(),
        toml::Value::String(link::resolver(manifest)),
    );
    for section in ["patch", "replace", "profile"] {
        if let Some(value) = manifest.get(section) {
            scoped.insert(section.to_owned(), value.clone());
        }
    }
    let workspace = manifest.get("workspace").and_then(toml::Value::as_table);
    for section in ["package", "lints"] {
        if let Some(value) = workspace.and_then(|workspace| workspace.get(section)) {
            scoped.insert(format!("workspace.{section}"), value.clone());
        }
    }
    let dependencies = workspace
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(toml::Value::as_table);
    if let (Some(dependencies), Some(names)) = (dependencies, inherited_names) {
        let inherited: toml::Table = names
            .into_iter()
            .filter_map(|name| Some((name.clone(), dependencies.get(&name)?.clone())))
            .collect();
        scoped.insert(
            "workspace.dependencies".to_owned(),
            toml::Value::Table(inherited),
        );
    }
    let rendered =
        toml::to_string(&scoped).context("failed to render the workspace manifest's settings")?;
    fingerprint.add_bytes(b"workspace:");
    fingerprint.add_bytes(rendered.as_bytes());
    Ok(())
}

/// Extract names of `[workspace.dependencies]` inherited with `workspace = true`
/// in `[dependencies]`, `[build-dependencies]`, or `[target.*]` without
/// building a full `toml::Table` AST.
fn parse_inherited_dependencies(path: &Path, bytes: &[u8]) -> Result<BTreeSet<String>> {
    let source =
        std::str::from_utf8(bytes).with_context(|| format!("failed to read {}", path.display()))?;
    let deserializer = toml::Deserializer::parse(source)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    let mut names = BTreeSet::new();
    ManifestDepsSeed(&mut names)
        .deserialize(deserializer)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    Ok(names)
}

struct ManifestDepsSeed<'a>(&'a mut BTreeSet<String>);

impl<'de> DeserializeSeed<'de> for ManifestDepsSeed<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for ManifestDepsSeed<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Cargo.toml manifest table")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "dependencies" | "build-dependencies" => {
                    map.next_value_seed(DepSectionSeed(self.0))?;
                }
                "target" => {
                    map.next_value_seed(TargetsSeed(self.0))?;
                }
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        Ok(())
    }
}

struct TargetsSeed<'a>(&'a mut BTreeSet<String>);

impl<'de> DeserializeSeed<'de> for TargetsSeed<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for TargetsSeed<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a target table")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        while map.next_key::<IgnoredAny>()?.is_some() {
            map.next_value_seed(TargetTableSeed(self.0))?;
        }
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct TargetTableSeed<'a>(&'a mut BTreeSet<String>);

impl<'de> DeserializeSeed<'de> for TargetTableSeed<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for TargetTableSeed<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a target dependency table")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "dependencies" | "build-dependencies" => {
                    map.next_value_seed(DepSectionSeed(self.0))?;
                }
                "target" => {
                    map.next_value_seed(TargetsSeed(self.0))?;
                }
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct DepSectionSeed<'a>(&'a mut BTreeSet<String>);

impl<'de> DeserializeSeed<'de> for DepSectionSeed<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for DepSectionSeed<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a dependencies table")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        while let Some(name) = map.next_key::<String>()? {
            if map.next_value_seed(IsWorkspaceDepSeed)? {
                self.0.insert(name);
            }
        }
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

struct IsWorkspaceDepSeed;

impl<'de> DeserializeSeed<'de> for IsWorkspaceDepSeed {
    type Value = bool;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<bool, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for IsWorkspaceDepSeed {
    type Value = bool;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a dependency specification")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<bool, A::Error> {
        let mut inherited = false;
        while let Some(key) = map.next_key::<String>()? {
            if key == "workspace" {
                inherited = map.next_value_seed(OptBoolSeed)?;
            } else {
                let _: IgnoredAny = map.next_value()?;
            }
        }
        Ok(inherited)
    }

    fn visit_bool<E>(self, _: bool) -> std::result::Result<bool, E> {
        Ok(false)
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<bool, E> {
        Ok(false)
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<bool, E> {
        Ok(false)
    }
    fn visit_f64<E>(self, _: f64) -> std::result::Result<bool, E> {
        Ok(false)
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<bool, E> {
        Ok(false)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<bool, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(false)
    }
}

struct OptBoolSeed;

impl<'de> DeserializeSeed<'de> for OptBoolSeed {
    type Value = bool;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<bool, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for OptBoolSeed {
    type Value = bool;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a workspace bool flag")
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<bool, E> {
        Ok(value)
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<bool, E> {
        Ok(false)
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<bool, E> {
        Ok(false)
    }
    fn visit_f64<E>(self, _: f64) -> std::result::Result<bool, E> {
        Ok(false)
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<bool, E> {
        Ok(false)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<bool, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(false)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<bool, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(false)
    }
}

/// Selective `Cargo.lock` parse result holding only the `[[package]]` tables
/// needed by `resolved_packages`.
struct ParsedLockfile {
    version: Option<toml::Value>,
    entries: BTreeMap<LockPackageKey, Vec<toml::Table>>,
    problem: Option<String>,
}

/// Deserialize `Cargo.lock` while skipping allocations for `[[package]]`
/// entries outside `resolved`.
struct LockfileSeed<'a> {
    resolved: &'a HashSet<(&'a str, &'a str)>,
    path: &'a Path,
}

impl<'de> DeserializeSeed<'de> for LockfileSeed<'_> {
    type Value = ParsedLockfile;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for LockfileSeed<'_> {
    type Value = ParsedLockfile;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Cargo.lock table")
    }

    fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut parsed = ParsedLockfile {
            version: None,
            entries: BTreeMap::new(),
            problem: None,
        };
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "version" => {
                    parsed.version = Some(map.next_value()?);
                }
                "package" => {
                    let seed = PackagesSeed {
                        resolved: self.resolved,
                        path: self.path,
                        entries: &mut parsed.entries,
                        problem: &mut parsed.problem,
                    };
                    map.next_value_seed(seed)?;
                }
                _ => {
                    let _: IgnoredAny = map.next_value()?;
                }
            }
        }
        Ok(parsed)
    }
}

/// Deserialize the `package` field of `Cargo.lock`: either an array of
/// package tables or any other TOML value (ignored if not an array).
struct PackagesSeed<'a> {
    resolved: &'a HashSet<(&'a str, &'a str)>,
    path: &'a Path,
    entries: &'a mut BTreeMap<LockPackageKey, Vec<toml::Table>>,
    problem: &'a mut Option<String>,
}

impl<'de> DeserializeSeed<'de> for PackagesSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for PackagesSeed<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Cargo.lock packages array")
    }

    fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq
            .next_element_seed(PackageEntrySeed {
                resolved: self.resolved,
                path: self.path,
                entries: self.entries,
                problem: self.problem,
            })?
            .is_some()
        {}
        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_map<A>(self, mut map: A) -> std::result::Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

/// Deserialize one `[[package]]` entry, skipping its remaining fields as soon
/// as `(name, version)` proves the package is not in `resolved`.
struct PackageEntrySeed<'a> {
    resolved: &'a HashSet<(&'a str, &'a str)>,
    path: &'a Path,
    entries: &'a mut BTreeMap<LockPackageKey, Vec<toml::Table>>,
    problem: &'a mut Option<String>,
}

impl<'de> DeserializeSeed<'de> for PackageEntrySeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for PackageEntrySeed<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Cargo.lock package table")
    }

    fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut table = toml::Table::new();
        let mut name: Option<String> = None;
        let mut version: Option<String> = None;
        let mut keep: Option<bool> = None;
        while let Some(key) = map.next_key::<String>()? {
            if keep == Some(false) {
                let _: IgnoredAny = map.next_value()?;
                continue;
            }
            let value: toml::Value = map.next_value()?;
            if key == "name" {
                name = value.as_str().map(str::to_owned);
            } else if key == "version" {
                version = value.as_str().map(str::to_owned);
            }
            table.insert(key, value);
            if keep.is_none()
                && let (Some(name_ref), Some(version_ref)) = (name.as_deref(), version.as_deref())
            {
                let needed = self.resolved.contains(&(name_ref, version_ref));
                keep = Some(needed);
                if !needed {
                    table.clear();
                }
            }
        }
        let (Some(name), Some(version)) = (name, version) else {
            if self.problem.is_none() {
                *self.problem = Some(format!(
                    "{} holds a package without a name or a version",
                    self.path.display()
                ));
            }
            return Ok(());
        };
        if keep == Some(true) {
            self.entries
                .entry(LockPackageKey { name, version })
                .or_default()
                .push(table);
        }
        Ok(())
    }

    fn visit_bool<E>(mut self, _: bool) -> std::result::Result<(), E> {
        self.record_non_table();
        Ok(())
    }
    fn visit_i64<E>(mut self, _: i64) -> std::result::Result<(), E> {
        self.record_non_table();
        Ok(())
    }
    fn visit_u64<E>(mut self, _: u64) -> std::result::Result<(), E> {
        self.record_non_table();
        Ok(())
    }
    fn visit_f64<E>(mut self, _: f64) -> std::result::Result<(), E> {
        self.record_non_table();
        Ok(())
    }
    fn visit_str<E>(mut self, _: &str) -> std::result::Result<(), E> {
        self.record_non_table();
        Ok(())
    }
    fn visit_seq<A>(mut self, mut seq: A) -> std::result::Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        self.record_non_table();
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

impl PackageEntrySeed<'_> {
    fn record_non_table(&mut self) {
        if self.problem.is_none() {
            *self.problem = Some(format!(
                "{} holds a package that is not a table",
                self.path.display()
            ));
        }
    }
}

/// Hash the entries of `Cargo.lock` for `resolved_packages`, the packages
/// that the application's build can reach, so that the lockfile's entries
/// for the rest of the workspace change nothing. Without a lockfile, its
/// absence is what the fingerprint covers.
///
/// Entries match by name and version, and every entry of a match is hashed:
/// the lockfile percent-encodes a git reference in a source that Cargo's
/// metadata writes decoded, so sources don't compare.
///
/// # Errors
///
/// Returns an error when the lockfile cannot be read or parsed, or lacks a
/// resolved package, as it would be after Cargo failed to write it.
fn add_lockfile(
    fingerprint: &mut Fingerprint,
    workspace_root: &Path,
    resolved_packages: &BTreeSet<LockPackageKey>,
    cache: &mut WorkspaceCache,
    buffer: &mut [u8],
) -> Result<()> {
    let path = workspace_root.join("Cargo.lock");
    let Some(source) = cache.lockfile_source(workspace_root)? else {
        return fingerprint.add_input_with_buffer("manifest:", "Cargo.lock", &path, buffer);
    };
    let resolved_set: HashSet<(&str, &str)> = resolved_packages
        .iter()
        .map(|key| (key.name.as_str(), key.version.as_str()))
        .collect();
    let deserializer = toml::Deserializer::parse(source)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    let parsed = LockfileSeed {
        resolved: &resolved_set,
        path: &path,
    }
    .deserialize(deserializer)
    .with_context(|| format!("failed to parse {}", path.display()))?;
    if let Some(problem) = parsed.problem {
        bail!("{problem}");
    }
    let version = parsed
        .version
        .as_ref()
        .map(toml::Value::to_string)
        .unwrap_or_default();
    fingerprint.add_bytes(b"lockfile:");
    fingerprint.add_bytes(version.as_bytes());
    for key in resolved_packages {
        let matched = parsed.entries.get(key).with_context(|| {
            format!(
                "{} does not list `{} {}`; run `cargo update -p {}`",
                path.display(),
                key.name,
                key.version,
                key.name
            )
        })?;
        for entry in matched {
            let rendered = toml::to_string(entry)
                .with_context(|| format!("failed to render the entry of `{}`", key.name))?;
            fingerprint.add_bytes(rendered.as_bytes());
        }
    }
    Ok(())
}

/// Return the inputs that the source fingerprint covers: the files of the
/// checkout that `reads`, those of the WebAssembly build or of contract
/// discovery without one, name, by their names in `bimetal.toml`, sorted.
pub(super) fn committed_inputs(project: &Project, reads: &Reads) -> Result<Vec<String>> {
    Checkout::new(project).committed_inputs(reads)
}

/// Return what the builds read that the source fingerprint, with these
/// `committed` inputs, does not cover.
pub(super) fn local_inputs(
    project: &Project,
    reads: &[&Reads],
    committed: &[String],
) -> Result<LocalInputs> {
    Checkout::new(project).local_inputs(reads, project.configuration.paths(), committed)
}

/// The files that every checkout of a commit has: those that git would
/// track, hidden ones included, in the git repository that holds the
/// workspace, or in the workspace outside a repository, and in the local
/// packages.
struct Checkout {
    workspace_root: PathBuf,
    /// The Cargo target directory, whose files Cargo writes.
    target: Option<PathBuf>,
    /// One matcher for the repository and one for each local package.
    matchers: Vec<IncrementalIgnore>,
}

impl Checkout {
    #[must_use]
    fn new(project: &Project) -> Self {
        Self::with_roots(
            &project.workspace_root,
            &project.source_roots,
            &project.target_directory,
        )
    }

    #[must_use]
    fn with_roots(
        workspace_root: &Path,
        source_roots: &[SourceRoot],
        target_directory: &Path,
    ) -> Self {
        let workspace_root =
            paths::canonical(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
        let repository = workspace_root
            .ancestors()
            .find(|directory| directory.join(".git").exists())
            .unwrap_or(&workspace_root);
        let mut roots = vec![repository];
        roots.extend(source_roots.iter().map(|root| root.path.as_path()));
        let matchers = output::tracked(&roots).hidden(false).build_matchers();
        Self {
            workspace_root,
            target: paths::canonical(target_directory).ok(),
            matchers,
        }
    }

    /// Return the name in `bimetal.toml` of a file, by canonical path, that
    /// every checkout has: its path relative to the workspace. `None` means
    /// that only this machine has it.
    fn name(&mut self, path: &Path) -> Result<Option<String>> {
        // The deepest directory that holds the file sees it as git does.
        let Some(matcher) = self
            .matchers
            .iter_mut()
            .filter(|matcher| path.starts_with(matcher.root()))
            .max_by_key(|matcher| matcher.root().components().count())
        else {
            return Ok(None);
        };
        let relative = path.strip_prefix(matcher.root())?;
        let in_git = relative
            .components()
            .any(|component| component.as_os_str() == ".git");
        // A file on another drive, such as a path dependency, has no name
        // relative to the workspace.
        let local = !paths::share_root(&self.workspace_root, path);
        if local || in_git || matcher.matched(relative, path.is_dir()).is_ignore() {
            return Ok(None);
        }
        paths::portable_relative(&self.workspace_root, path).map(Some)
    }

    /// Return whether Cargo wrote a file, as it writes the link crate and
    /// what build scripts generate, in its target directory.
    #[must_use]
    fn is_build_product(&self, path: &Path) -> bool {
        self.target
            .as_deref()
            .is_some_and(|target| path.starts_with(target))
    }

    /// See [`committed_inputs`].
    fn committed_inputs(&mut self, reads: &Reads) -> Result<Vec<String>> {
        let mut inputs = BTreeSet::new();
        for path in &reads.files {
            let path = resolved(path)?;
            if self.is_build_product(&path) {
                continue;
            }
            inputs.extend(self.name(&path)?);
        }
        Ok(inputs.into_iter().collect())
    }

    /// See [`local_inputs`]; `configuration` lists the Cargo configuration
    /// files that the builds read.
    fn local_inputs(
        &mut self,
        reads: &[&Reads],
        configuration: &[PathBuf],
        committed: &[String],
    ) -> Result<LocalInputs> {
        let committed: BTreeSet<&str> = committed.iter().map(String::as_str).collect();
        let mut files = BTreeSet::new();
        let mut environment = BTreeSet::new();
        for reads in reads {
            for path in &reads.files {
                let path = resolved(path)?;
                if self.is_build_product(&path) {
                    continue;
                }
                let name = self.name(&path)?;
                if !name.is_some_and(|name| committed.contains(name.as_str())) {
                    files.insert(path);
                }
            }
            environment.extend(reads.environment.iter().cloned());
        }
        for path in configuration {
            let path = resolved(path)?;
            if self.name(&path)?.is_none() {
                files.insert(path);
            }
        }
        Ok(LocalInputs {
            files: files.into_iter().collect(),
            environment: environment.into_iter().collect(),
        })
    }
}

/// Return the canonical path of a file that a build read, which may no
/// longer exist. Cargo reaches a package by the path that names it, which can
/// go through a symlink.
fn resolved(path: &Path) -> Result<PathBuf> {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        let canonical = match paths::canonical(existing) {
            Ok(canonical) => Some(canonical),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("cannot resolve {}", path.display()));
            }
        };
        if let Some(canonical) = canonical {
            return Ok(missing
                .into_iter()
                .rev()
                .fold(canonical, |path, name| path.join(name)));
        }
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            bail!("cannot find {}", path.display());
        };
        missing.push(name);
        existing = parent;
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::slice;

    use super::*;

    /// Write a repository with an application in `app`, which `.gitignore`
    /// files in the repository and in the application ignore parts of.
    fn repository() -> (tempfile::TempDir, PathBuf) {
        let repository = tempfile::tempdir().unwrap();
        let root = paths::canonical(repository.path()).unwrap();
        for (path, contents) in [
            (".git/HEAD", "ref: refs/heads/main\n"),
            (".gitignore", "*.local.rs\nscratch/\n"),
            ("docs/guide.md", "guide\n"),
            ("app/Cargo.toml", "[package]\n"),
            ("app/src/lib.rs", "lib\n"),
            ("app/src/macos.txt", "macos\n"),
            ("app/src/notes.local.rs", "machine-local\n"),
            ("app/src/data.txt", "data\n"),
            ("app/.sqlx/query.json", "{}\n"),
            ("app/assets/logo.svg", "logo\n"),
            ("app/assets/.DS_Store", "finder\n"),
            ("app/assets/draft.secret", "draft\n"),
            ("app/scratch/data.txt", "scratch\n"),
            ("app/target/out.txt", "built\n"),
            ("app/.gitignore", "*.secret\n"),
            ("app/src/key.secret", "secret\n"),
        ] {
            output::write(&root.join(path), contents).unwrap();
        }
        (repository, root)
    }

    /// Return the checkout of a workspace in `root`, with the application in
    /// `root/app` as its one local package.
    fn checkout(root: &Path, workspace: &str) -> Checkout {
        let source_roots = [SourceRoot {
            identity: "app".to_owned(),
            path: root.join("app"),
        }];
        Checkout::with_roots(
            &root.join(workspace),
            &source_roots,
            &root.join("app/target"),
        )
    }

    /// Return the reads of the files at these paths in `root`.
    fn reads(root: &Path, paths: &[&str], environment: &[&str]) -> Reads {
        Reads {
            files: paths.iter().map(|path| root.join(path)).collect(),
            environment: environment.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    #[test]
    fn committed_inputs_are_the_tracked_files_that_the_wasm_build_reads() {
        let (_repository, root) = repository();
        let wasm = reads(
            &root,
            &[
                "app/src/lib.rs",
                "app/src/data.txt",
                "app/.sqlx/query.json",
                "app/assets",
                "docs/guide.md",
                "app/src/notes.local.rs",
                "app/scratch/data.txt",
                "app/src/key.secret",
                "app/target/out.txt",
                ".git/HEAD",
                "app/missing.txt",
            ],
            &[],
        );

        let inputs = checkout(&root, "app").committed_inputs(&wasm).unwrap();
        assert_eq!(
            inputs,
            [
                "../docs/guide.md",
                ".sqlx/query.json",
                "assets",
                "missing.txt",
                "src/data.txt",
                "src/lib.rs"
            ]
        );

        let inputs = checkout(&root, "").committed_inputs(&wasm).unwrap();
        assert_eq!(
            inputs,
            [
                "app/.sqlx/query.json",
                "app/assets",
                "app/missing.txt",
                "app/src/data.txt",
                "app/src/lib.rs",
                "docs/guide.md"
            ]
        );
    }

    #[test]
    fn local_inputs_are_what_only_this_machine_reads() {
        let (_repository, root) = repository();
        let outside = tempfile::tempdir().unwrap();
        let outside = paths::canonical(outside.path())
            .unwrap()
            .join("config.toml");
        fs::write(&outside, "[build]\n").unwrap();
        let mut checkout = checkout(&root, "app");
        let wasm = reads(
            &root,
            &["app/src/lib.rs", "app/src/key.secret"],
            &["API_URL"],
        );
        let host = reads(
            &root,
            &[
                "app/src/lib.rs",
                "app/src/macos.txt",
                "app/target/out.txt",
                ".git/HEAD",
            ],
            &["PYO3_PYTHON"],
        );
        let committed = checkout.committed_inputs(&wasm).unwrap();

        let local = checkout
            .local_inputs(&[&host, &wasm], slice::from_ref(&outside), &committed)
            .unwrap();

        let mut files = vec![
            root.join(".git/HEAD"),
            root.join("app/src/key.secret"),
            root.join("app/src/macos.txt"),
            outside,
        ];
        files.sort();
        assert_eq!(
            local,
            LocalInputs {
                files,
                environment: vec!["API_URL".to_owned(), "PYO3_PYTHON".to_owned()],
            }
        );
    }

    #[test]
    fn a_directory_counts_with_its_tracked_files() {
        let (_repository, root) = repository();
        let assets = root.join("app/assets");
        let fingerprint = || {
            let mut fingerprint = Fingerprint::new();
            let mut buffer = [0_u8; 64 * 1024];
            fingerprint
                .add_input_with_buffer("input:", "assets", &assets, &mut buffer)
                .unwrap();
            fingerprint.finish()
        };
        let first = fingerprint();

        fs::write(assets.join(".DS_Store"), "moved icons\n").unwrap();
        fs::write(assets.join("draft.secret"), "edited\n").unwrap();
        assert_eq!(fingerprint(), first);

        fs::write(assets.join("logo.svg"), "new logo\n").unwrap();
        let edited = fingerprint();
        assert_ne!(edited, first);
        fs::write(assets.join("icon.svg"), "icon\n").unwrap();
        assert_ne!(fingerprint(), edited);
    }

    #[test]
    fn resolved_paths_keep_their_missing_part() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = paths::canonical(directory.path()).unwrap();

        assert_eq!(
            resolved(&directory.path().join("missing/data.txt")).unwrap(),
            canonical.join("missing/data.txt")
        );
    }

    #[test]
    fn the_rest_of_the_workspace_leaves_the_fingerprint_alone() {
        const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";
        let directory = tempfile::tempdir().unwrap();
        let root = paths::canonical(directory.path()).unwrap();
        fs::create_dir(root.join("app")).unwrap();
        let write = |name: &str, source: &str| fs::write(root.join(name), source).unwrap();
        let lockfile = |unrelated: &str, serde: &str| {
            format!(
                "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.200\"\nsource = \"{REGISTRY}\"\nchecksum = \"{serde}\"\n\n[[package]]\nname = \"unrelated\"\nversion = \"{unrelated}\"\nsource = \"{REGISTRY}\"\nchecksum = \"bbb\"\n"
            )
        };
        write(
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = { workspace = true }\n\n[dev-dependencies]\ntesting = { workspace = true }\n",
        );
        write(
            "Cargo.toml",
            "[workspace]\nresolver = \"3\"\nmembers = [\"app\", \"other\"]\n\n[workspace.dependencies]\nserde = \"1.0\"\ntesting = \"1.0\"\nunrelated = \"2.0\"\n",
        );
        write("Cargo.lock", &lockfile("2.0.0", "aaa"));
        let source_roots = [SourceRoot {
            identity: "app".to_owned(),
            path: root.join("app"),
        }];
        let resolved = BTreeSet::from([
            LockPackageKey {
                name: "app".to_owned(),
                version: "0.1.0".to_owned(),
            },
            LockPackageKey {
                name: "serde".to_owned(),
                version: "1.0.200".to_owned(),
            },
        ]);
        let compute = || {
            let mut fingerprint = Fingerprint::new();
            let mut cache = WorkspaceCache::default();
            let mut buffer = [0_u8; 64 * 1024];
            add_workspace_manifest(&mut fingerprint, &root, &source_roots, &mut cache)?;
            add_lockfile(&mut fingerprint, &root, &resolved, &mut cache, &mut buffer)?;
            anyhow::Ok(fingerprint.finish())
        };
        let before = compute().unwrap();

        // Another member, its dependencies, and the app's dev-dependencies.
        write(
            "Cargo.toml",
            "[workspace]\nresolver = \"3\"\nmembers = [\"app\", \"other\", \"shell\"]\n\n[workspace.dependencies]\nserde = \"1.0\"\ntesting = \"2.0\"\nunrelated = \"3.0\"\ntauri = \"2.0\"\n",
        );
        write("Cargo.lock", &lockfile("3.0.0", "aaa"));
        assert_eq!(compute().unwrap(), before);

        // An entry of [workspace.dependencies] that the app inherits.
        write(
            "Cargo.toml",
            "[workspace]\nresolver = \"3\"\nmembers = [\"app\"]\n\n[workspace.dependencies]\nserde = { version = \"1.0\", features = [\"derive\"] }\ntesting = \"2.0\"\n",
        );
        let inherited = compute().unwrap();
        assert_ne!(inherited, before);

        // The lockfile's entry for a package that the build reaches.
        write("Cargo.lock", &lockfile("3.0.0", "zzz"));
        assert_ne!(compute().unwrap(), inherited);

        // A lockfile that lacks one, or that does not parse.
        write("Cargo.lock", "version = 4\n");
        let error = compute().unwrap_err().to_string();
        assert!(error.contains("does not list `app 0.1.0`"), "{error}");
        write("Cargo.lock", "<<<<<<< HEAD\n");
        let error = format!("{:#}", compute().unwrap_err());
        assert!(error.contains("failed to parse"), "{error}");
    }
}
