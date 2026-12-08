//! Read-only indexing and traversal helpers for the linked contract IR.
//!
//! Renderers consume declarations by generated namespace rather than by Rust
//! package. [`Contract`] builds that grouping and every definition lookup once,
//! so rendering cost stays linear in the number of references it emits.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::{fmt, iter};

use anyhow::{Context, Result};
use bimetal_ir::{
    ArrowKind, CallableDef, CargoPackageId, ConstantDef, DefinitionId, ErrorDef, FieldDef,
    FunctionDef, Manifest, Namespace, ParamDef, ResourceDef, TypeDef, TypeRef, TypeShape,
    VariantPayload,
};
use serde_json::{Value, json};

use crate::config::Exports;
use crate::namespaces::NamespaceRule;
use crate::project::ExternalApplication;

/// The stream of record batches that a contract type crosses as.
pub(crate) const STREAM: TypeRef = TypeRef::Arrow {
    value: ArrowKind::Stream,
};

/// Return whether `reference` holds a stream of record batches.
#[must_use]
pub(crate) fn holds_stream(reference: &TypeRef) -> bool {
    nodes(reference).any(|node| *node == STREAM)
}

/// Host spellings of one Arrow value.
pub(super) struct ArrowSpelling {
    /// The kind that the TypeScript Arrow adapters take.
    pub(super) key: &'static str,
    /// pyarrow class of a returned value.
    pub(super) pyarrow: &'static str,
    /// Path from the pyarrow module to the function that imports a returned
    /// value.
    pub(super) import: &'static [&'static str],
    /// Generated Python protocol that a parameter accepts.
    pub(super) protocol: &'static str,
    /// apache-arrow class, for parameters and returns alike.
    pub(super) typescript: &'static str,
}

/// Return every host spelling of an Arrow value.
#[must_use]
pub(super) fn arrow_spelling(kind: ArrowKind) -> ArrowSpelling {
    let (key, pyarrow, import, protocol, typescript) = match kind {
        ArrowKind::Array => (
            "array",
            "Array",
            &["array"][..],
            ARROW_ARRAY_PROTOCOL,
            "Vector",
        ),
        ArrowKind::RecordBatch => (
            "recordBatch",
            "RecordBatch",
            &["record_batch"][..],
            ARROW_ARRAY_PROTOCOL,
            "RecordBatch",
        ),
        ArrowKind::Table => (
            "table",
            "Table",
            &["table"][..],
            ARROW_STREAM_PROTOCOL,
            "Table",
        ),
        ArrowKind::Schema => (
            "schema",
            "Schema",
            &["schema"][..],
            ARROW_SCHEMA_PROTOCOL,
            "Schema",
        ),
        // TypeScript names a stream with the types that its models declare,
        // and its own adapters read it, so only the Python spellings apply.
        ArrowKind::Stream => (
            "stream",
            "RecordBatchReader",
            &["RecordBatchReader", "from_stream"][..],
            ARROW_STREAM_PROTOCOL,
            "RecordBatchReader",
        ),
    };
    ArrowSpelling {
        key,
        pyarrow,
        import,
        protocol,
        typescript,
    }
}

/// The Python protocols that Arrow parameters accept: any producer of the
/// Arrow PyCapsule interface.
pub(super) const ARROW_ARRAY_PROTOCOL: &str = "ArrowArrayExportable";
pub(super) const ARROW_STREAM_PROTOCOL: &str = "ArrowStreamExportable";
pub(super) const ARROW_SCHEMA_PROTOCOL: &str = "ArrowSchemaExportable";

/// Borrowed declarations grouped into one generated namespace.
#[derive(Default)]
pub(super) struct NamespaceItems<'manifest> {
    /// Model declarations in this namespace.
    pub(super) types: Vec<&'manifest TypeDef>,
    /// Typed-error declarations in this namespace.
    pub(super) errors: Vec<&'manifest ErrorDef>,
    /// Free functions in this namespace.
    pub(super) functions: Vec<&'manifest FunctionDef>,
    /// Stateful resources in this namespace.
    pub(super) resources: Vec<&'manifest ResourceDef>,
    /// Constants in this namespace.
    pub(super) constants: Vec<&'manifest ConstantDef>,
}

impl<'manifest> NamespaceItems<'manifest> {
    /// Return every name that the namespace's API module exports, in
    /// declaration order: each error and the type of its codes, then the
    /// resources, the functions, and the constants.
    #[must_use]
    pub(super) fn api_names(&self) -> Vec<ApiName<'manifest>> {
        let same = |name: &str, item: Item<'manifest>| ApiName {
            python: name.to_owned(),
            typescript: name.to_owned(),
            item,
        };
        let mut names = Vec::new();
        for error in &self.errors {
            names.push(same(&error.name, Item::Error(error)));
            names.push(same(&error_code_alias(error), Item::ErrorCodes(error)));
        }
        for resource in &self.resources {
            names.push(same(&resource.name, Item::Resource(resource)));
        }
        for function in &self.functions {
            names.push(ApiName {
                python: function.callable.rust_name.clone(),
                typescript: function.callable.host_name.clone(),
                item: Item::Function(function),
            });
        }
        for constant in &self.constants {
            names.push(same(&constant.host_name, Item::Constant(constant)));
        }
        names
    }

    /// Return every callable of the namespace, in the order of
    /// [`Manifest::callables`]: each function's, then each resource's
    /// constructors and methods.
    #[must_use]
    pub(super) fn callables(&self) -> Vec<NamespaceCallable<'manifest>> {
        let mut callables: Vec<NamespaceCallable<'manifest>> = self
            .functions
            .iter()
            .map(|function| NamespaceCallable {
                item: Item::Function(function),
                callable: &function.callable,
                returns: Some(&function.returns),
            })
            .collect();
        for resource in &self.resources {
            for constructor in resource.constructors() {
                callables.push(NamespaceCallable {
                    item: Item::Constructor {
                        resource,
                        constructor,
                    },
                    callable: constructor,
                    returns: None,
                });
            }
            for method in &resource.methods {
                callables.push(NamespaceCallable {
                    item: Item::Method {
                        resource,
                        method: &method.callable,
                    },
                    callable: &method.callable,
                    returns: Some(&method.returns),
                });
            }
        }
        callables
    }
}

/// A function, a constructor, or a method of one namespace.
pub(super) struct NamespaceCallable<'manifest> {
    /// The Rust item that it is.
    pub(super) item: Item<'manifest>,
    pub(super) callable: &'manifest CallableDef,
    /// What it returns, which for a constructor is its resource.
    pub(super) returns: Option<&'manifest TypeRef>,
}

/// One name that a namespace's API module exports.
pub(super) struct ApiName<'manifest> {
    /// The name in Python, where functions keep their Rust names.
    pub(super) python: String,
    /// The name in TypeScript.
    pub(super) typescript: String,
    /// The Rust item that it comes from.
    pub(super) item: Item<'manifest>,
}

/// A Rust item, which diagnostics describe by its kind and path, such as
/// "function `app::stats::mean`".
#[derive(Clone, Copy)]
pub(crate) enum Item<'manifest> {
    Model(&'manifest TypeDef),
    /// A variant of a tagged or string enum.
    Variant {
        model: &'manifest TypeDef,
        variant: &'manifest str,
    },
    Error(&'manifest ErrorDef),
    /// The generated type that lists an error's codes.
    ErrorCodes(&'manifest ErrorDef),
    Function(&'manifest FunctionDef),
    Resource(&'manifest ResourceDef),
    /// The class constructor or a factory of a resource.
    Constructor {
        resource: &'manifest ResourceDef,
        constructor: &'manifest CallableDef,
    },
    Method {
        resource: &'manifest ResourceDef,
        method: &'manifest CallableDef,
    },
    Constant(&'manifest ConstantDef),
}

impl fmt::Display for Item<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Model(model) => {
                write!(formatter, "model `{}::{}`", model.rust_module, model.name)
            }
            Self::Variant { model, variant } => write!(
                formatter,
                "variant `{}::{}::{variant}`",
                model.rust_module, model.name
            ),
            Self::Error(error) => {
                write!(formatter, "error `{}::{}`", error.rust_module, error.name)
            }
            Self::ErrorCodes(error) => write!(
                formatter,
                "the code type `{}` of {}",
                error_code_alias(error),
                Self::Error(error)
            ),
            Self::Function(function) => write!(
                formatter,
                "function `{}::{}`",
                function.rust_module, function.callable.rust_name
            ),
            Self::Resource(resource) => write!(
                formatter,
                "resource `{}::{}`",
                resource.rust_module, resource.name
            ),
            Self::Constructor {
                resource,
                constructor,
            } => write!(
                formatter,
                "constructor `{}::{}::{}`",
                resource.rust_module, resource.name, constructor.rust_name
            ),
            Self::Method { resource, method } => write!(
                formatter,
                "method `{}::{}::{}`",
                resource.rust_module, resource.name, method.rust_name
            ),
            Self::Constant(constant) => write!(
                formatter,
                "constant `{}::{}`",
                constant.rust_module, constant.host_name
            ),
        }
    }
}

/// Where a declaration's generated module lives: inside this application's
/// package or inside a dependency Bimetal application's package.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TargetNamespace {
    /// A namespace emitted inside this application's package.
    Local(Namespace),
    /// A namespace owned by a dependency Bimetal application.
    External {
        /// Stable index into [`Contract::external_apps`].
        app: usize,
        /// The namespace inside that dependency's package.
        namespace: Namespace,
    },
}

/// Declarations in dependency Bimetal applications reached by this
/// application's local declarations.
#[derive(Default)]
pub(crate) struct ReferencedExternals<'manifest> {
    /// Dependency apps whose models or errors are directly referenced by any
    /// local declaration.
    pub(crate) direct: BTreeSet<usize>,
    /// Dependency apps whose models are transitively reachable from any local
    /// declaration.
    pub(crate) transitive: BTreeSet<usize>,
    /// External errors returned by any local callable, deduplicated in order.
    pub(crate) errors: Vec<&'manifest ErrorDef>,
    /// The models of dependency apps that a local declaration reaches,
    /// directly or through other models and the details of errors.
    pub(crate) models: Vec<&'manifest TypeDef>,
    /// Local declarations that reference a resource owned by a dependency app.
    pub(crate) resources: Vec<(Item<'manifest>, &'manifest ResourceDef, usize)>,
}

/// A linked contract with its namespace grouping and definition lookups.
pub(crate) struct Contract<'manifest> {
    /// The linked contract.
    pub(crate) manifest: &'manifest Manifest,
    rule: NamespaceRule,
    /// Dependency Bimetal applications whose declarations are imported rather
    /// than emitted here.
    external_apps: &'manifest [ExternalApplication],
    /// Maps each Cargo package owned by a dependency app to its index in
    /// `external_apps`.
    external_owners: HashMap<CargoPackageId, usize>,
    namespaces: BTreeMap<Namespace, NamespaceItems<'manifest>>,
    /// The Cargo package and the Rust module of each local declaration, once each.
    origins: BTreeSet<(&'manifest CargoPackageId, &'manifest str)>,
    /// Model definitions by owning package and Rust path (local and external).
    types: HashMap<(&'manifest str, &'manifest str), &'manifest TypeDef>,
    /// Error definitions by owning package and Rust path (local and external).
    errors: HashMap<(&'manifest str, &'manifest str), &'manifest ErrorDef>,
    /// Resource definitions by owning package and Rust path (local and external).
    resources: HashMap<(&'manifest str, &'manifest str), &'manifest ResourceDef>,
}

impl<'manifest> Contract<'manifest> {
    /// Index every declaration in the namespace that `rule` derives, and
    /// every namespace above one, with no external dependency applications.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new(manifest: &'manifest Manifest, rule: NamespaceRule) -> Self {
        Self::with_externals(manifest, rule, &[])
    }

    /// Index every declaration of `manifest`, keeping declarations owned by
    /// `external_apps` available for definition lookups while emitting
    /// namespaces only for this application's own declarations.
    #[must_use]
    pub(crate) fn with_externals(
        manifest: &'manifest Manifest,
        rule: NamespaceRule,
        external_apps: &'manifest [ExternalApplication],
    ) -> Self {
        let mut external_owners = HashMap::new();
        for (index, app) in external_apps.iter().enumerate() {
            for owner in app.owners.keys() {
                external_owners.insert(owner.clone(), index);
            }
        }
        let mut contract = Self {
            manifest,
            rule,
            external_apps,
            external_owners,
            namespaces: BTreeMap::new(),
            origins: BTreeSet::new(),
            types: manifest
                .types
                .iter()
                .map(|item| ((item.owner.0.as_str(), item.id.as_str()), item))
                .collect(),
            errors: manifest
                .errors
                .iter()
                .map(|item| ((item.owner.0.as_str(), item.id.as_str()), item))
                .collect(),
            resources: manifest
                .resources
                .iter()
                .map(|item| ((item.owner.0.as_str(), item.id.as_str()), item))
                .collect(),
        };
        let mut namespaces: BTreeMap<Namespace, NamespaceItems<'manifest>> = BTreeMap::new();
        namespaces.entry(Namespace::root()).or_default();
        let mut namespace = |owner: &'manifest CargoPackageId, rust_module: &'manifest str| {
            contract.origins.insert((owner, rust_module));
            contract.rule.namespace(owner, rust_module)
        };
        for item in &manifest.types {
            if contract.external_owners.contains_key(&item.owner) {
                continue;
            }
            let items = namespaces.entry(namespace(&item.owner, &item.rust_module));
            items.or_default().types.push(item);
        }
        for item in &manifest.errors {
            if contract.external_owners.contains_key(&item.owner) {
                continue;
            }
            let items = namespaces.entry(namespace(&item.owner, &item.rust_module));
            items.or_default().errors.push(item);
        }
        for item in &manifest.functions {
            if contract.external_owners.contains_key(&item.owner) {
                continue;
            }
            let items = namespaces.entry(namespace(&item.owner, &item.rust_module));
            items.or_default().functions.push(item);
        }
        for item in &manifest.resources {
            if contract.external_owners.contains_key(&item.owner) {
                continue;
            }
            let items = namespaces.entry(namespace(&item.owner, &item.rust_module));
            items.or_default().resources.push(item);
        }
        for item in &manifest.constants {
            if contract.external_owners.contains_key(&item.owner) {
                continue;
            }
            let items = namespaces.entry(namespace(&item.owner, &item.rust_module));
            items.or_default().constants.push(item);
        }
        let declared: Vec<Namespace> = namespaces.keys().cloned().collect();
        for namespace in declared {
            for length in 1..=namespace.package.len() {
                namespaces
                    .entry(Namespace {
                        package: namespace.package[..length].to_vec(),
                        modules: Vec::new(),
                    })
                    .or_default();
            }
            for length in 1..namespace.modules.len() {
                namespaces
                    .entry(Namespace {
                        package: namespace.package.clone(),
                        modules: namespace.modules[..length].to_vec(),
                    })
                    .or_default();
            }
        }
        contract.namespaces = namespaces;
        contract
    }

    /// Return whether `owner` belongs to a dependency Bimetal application.
    #[must_use]
    pub(crate) fn is_external(&self, owner: &CargoPackageId) -> bool {
        self.external_owners.contains_key(owner)
    }

    /// Return the index of the dependency Bimetal application that owns
    /// `owner`, when one does.
    #[must_use]
    pub(crate) fn external_index(&self, owner: &CargoPackageId) -> Option<usize> {
        self.external_owners.get(owner).copied()
    }

    /// Return the dependency Bimetal application at `index`.
    #[must_use]
    pub(crate) fn external_app(&self, index: usize) -> &'manifest ExternalApplication {
        &self.external_apps[index]
    }

    /// Return the target namespace (local or external) of a declaration owned
    /// by `owner` in `rust_module`.
    #[must_use]
    pub(crate) fn target_namespace(
        &self,
        owner: &CargoPackageId,
        rust_module: &str,
    ) -> TargetNamespace {
        if let Some(&app) = self.external_owners.get(owner) {
            TargetNamespace::External {
                app,
                namespace: self.external_apps[app].namespace(owner, rust_module),
            }
        } else {
            TargetNamespace::Local(self.rule.namespace(owner, rust_module))
        }
    }

    /// Return the Rust-shaped public namespace for one local exported
    /// declaration.
    #[must_use]
    pub(crate) fn namespace(&self, owner: &CargoPackageId, rust_module: &str) -> Namespace {
        self.rule.namespace(owner, rust_module)
    }

    /// Return the rule that derives the namespaces.
    #[must_use]
    pub(crate) fn rule(&self) -> &NamespaceRule {
        &self.rule
    }

    /// Return every generated namespace with its declarations, ordered by
    /// their package segments, then by their Rust module segments. Under
    /// `namespaces = "folders"` that is not the order of the host paths:
    /// `sources::quotes` comes before `sources/data`.
    #[must_use]
    pub(crate) fn namespaces(&self) -> &BTreeMap<Namespace, NamespaceItems<'manifest>> {
        &self.namespaces
    }

    /// Return the Cargo package and the Rust module that declare something,
    /// once each, in order.
    pub(crate) fn origins(
        &self,
    ) -> impl Iterator<Item = (&'manifest CargoPackageId, &'manifest str)> {
        self.origins.iter().copied()
    }

    /// Return what the applications that depend on this one import: the
    /// namespace of each Cargo package that declares something here, as
    /// segments below the package root, and the [`declaration_hash`] of each
    /// local model and error, both by package name.
    pub(crate) fn exports(&self) -> Result<Exports> {
        let namespaces = self
            .origins
            .iter()
            .map(|(owner, _)| (owner.0.clone(), self.rule.namespace(owner, "").package))
            .collect();
        let mut declarations: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let local = |owner: &CargoPackageId| !self.external_owners.contains_key(owner);
        for model in self
            .manifest
            .types
            .iter()
            .filter(|model| local(&model.owner))
        {
            declarations
                .entry(model.owner.0.clone())
                .or_default()
                .insert(
                    model.id.clone(),
                    declaration_hash(&(&model.id, &model.shape))?,
                );
        }
        for error in self
            .manifest
            .errors
            .iter()
            .filter(|error| local(&error.owner))
        {
            declarations
                .entry(error.owner.0.clone())
                .or_default()
                .insert(
                    error.id.clone(),
                    declaration_hash(&(&error.id, &error.codes))?,
                );
        }
        Ok(Exports {
            namespaces,
            declarations,
        })
    }

    /// Return a namespace's stable position among all generated namespaces.
    #[must_use]
    pub(crate) fn namespace_index(&self, namespace: &Namespace) -> usize {
        debug_assert!(
            self.namespaces.contains_key(namespace),
            "callers pass only namespaces that this contract derived"
        );
        self.namespaces.range(..namespace).count()
    }

    /// Resolve a named type identity to its linked definition.
    pub(crate) fn type_definition(&self, identity: &DefinitionId) -> Result<&'manifest TypeDef> {
        self.types
            .get(&(identity.owner.0.as_str(), identity.id.as_str()))
            .copied()
            .with_context(|| format!("missing type `{identity}`"))
    }

    /// Resolve a named error identity to its linked definition.
    pub(crate) fn error_definition(&self, identity: &DefinitionId) -> Result<&'manifest ErrorDef> {
        self.errors
            .get(&(identity.owner.0.as_str(), identity.id.as_str()))
            .copied()
            .with_context(|| format!("missing error `{identity}`"))
    }

    /// Resolve a resource identity to its linked definition.
    pub(crate) fn resource_definition(
        &self,
        identity: &DefinitionId,
    ) -> Result<&'manifest ResourceDef> {
        self.resources
            .get(&(identity.owner.0.as_str(), identity.id.as_str()))
            .copied()
            .with_context(|| format!("missing resource `{identity}`"))
    }

    /// Return whether this application's own declarations pass Arrow values.
    /// Arrow values appear only at the top level of a parameter or return.
    #[must_use]
    pub(crate) fn uses_arrow(&self) -> bool {
        self.namespaces
            .values()
            .flat_map(namespace_refs)
            .any(|reference| matches!(reference, TypeRef::Arrow { .. }))
    }

    /// Return whether this application's own declarations reach numeric
    /// buffers, directly or inside a model (including a dependency model).
    pub(crate) fn uses_buffer(&self) -> Result<bool> {
        for items in self.namespaces.values() {
            for reference in namespace_refs(items) {
                if self.reaches(reference, |node| matches!(node, TypeRef::Buffer { .. }))? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Collect all dependency Bimetal applications and external declarations
    /// referenced by this application's local declarations.
    pub(crate) fn referenced_externals(&self) -> Result<ReferencedExternals<'manifest>> {
        let mut referenced = ReferencedExternals::default();
        if self.external_apps.is_empty() {
            return Ok(referenced);
        }
        let mut seen_errors = BTreeSet::new();
        let mut pending_models = Vec::new();
        let mut visited_models = BTreeSet::new();

        let visit_ref = |item: Item<'manifest>,
                         reference: &'manifest TypeRef,
                         referenced: &mut ReferencedExternals<'manifest>,
                         pending_models: &mut Vec<&'manifest TypeDef>,
                         visited_models: &mut BTreeSet<&'manifest DefinitionId>|
         -> Result<()> {
            for node in nodes(reference) {
                match node {
                    TypeRef::Named { identity } => {
                        let definition = self.type_definition(identity)?;
                        if let Some(&app) = self.external_owners.get(&definition.owner) {
                            referenced.direct.insert(app);
                            referenced.transitive.insert(app);
                        }
                        if visited_models.insert(identity) {
                            pending_models.push(definition);
                        }
                    }
                    TypeRef::Resource { identity } => {
                        let definition = self.resource_definition(identity)?;
                        if let Some(&app) = self.external_owners.get(&definition.owner) {
                            referenced.resources.push((item, definition, app));
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        };

        for items in self.namespaces.values() {
            for model in &items.types {
                for reference in model.type_refs() {
                    visit_ref(
                        Item::Model(model),
                        reference,
                        &mut referenced,
                        &mut pending_models,
                        &mut visited_models,
                    )?;
                }
            }
            for error in &items.errors {
                for code in &error.codes {
                    if let Some(details) = &code.details {
                        let definition = self.type_definition(details)?;
                        if let Some(&app) = self.external_owners.get(&definition.owner) {
                            referenced.direct.insert(app);
                            referenced.transitive.insert(app);
                        }
                        if visited_models.insert(details) {
                            pending_models.push(definition);
                        }
                    }
                }
            }
            for callable in items.callables() {
                for param in &callable.callable.params {
                    visit_ref(
                        callable.item,
                        &param.ty,
                        &mut referenced,
                        &mut pending_models,
                        &mut visited_models,
                    )?;
                }
                if let Some(returns) = callable.returns {
                    visit_ref(
                        callable.item,
                        returns,
                        &mut referenced,
                        &mut pending_models,
                        &mut visited_models,
                    )?;
                }
                if let Some(error_id) = &callable.callable.error {
                    let error = self.error_definition(error_id)?;
                    if let Some(&app) = self.external_owners.get(&error.owner) {
                        referenced.direct.insert(app);
                        if seen_errors.insert(error_id) {
                            referenced.errors.push(error);
                            for details in
                                error.codes.iter().filter_map(|code| code.details.as_ref())
                            {
                                if visited_models.insert(details) {
                                    pending_models.push(self.type_definition(details)?);
                                }
                            }
                        }
                    }
                }
            }
            for constant in &items.constants {
                visit_ref(
                    Item::Constant(constant),
                    &constant.ty,
                    &mut referenced,
                    &mut pending_models,
                    &mut visited_models,
                )?;
            }
        }

        // Walk transitively referenced models so Python's NATIVE_DEPENDENCIES
        // covers nested models from transitive dependency apps too.
        while let Some(definition) = pending_models.pop() {
            for reference in definition.type_refs() {
                for node in nodes(reference) {
                    if let TypeRef::Named { identity } = node {
                        let target = self.type_definition(identity)?;
                        if let Some(&app) = self.external_owners.get(&target.owner) {
                            referenced.transitive.insert(app);
                        }
                        if visited_models.insert(identity) {
                            pending_models.push(target);
                        }
                    }
                }
            }
        }
        for identity in visited_models {
            let definition = self.type_definition(identity)?;
            if self.external_owners.contains_key(&definition.owner) {
                referenced.models.push(definition);
            }
        }
        Ok(referenced)
    }

    /// Return whether `reference`, or a reference inside it or inside a
    /// model that it reaches, matches `predicate`.
    pub(crate) fn reaches(
        &self,
        reference: &TypeRef,
        predicate: impl Fn(&TypeRef) -> bool,
    ) -> Result<bool> {
        let mut pending = vec![reference];
        let mut visited = BTreeSet::new();
        while let Some(reference) = pending.pop() {
            for node in nodes(reference) {
                if predicate(node) {
                    return Ok(true);
                }
                if let TypeRef::Named { identity } = node
                    && visited.insert(identity)
                {
                    pending.extend(self.type_definition(identity)?.type_refs());
                }
            }
        }
        Ok(false)
    }
}

/// Return the hash that `[generated.declarations]` records for one model or
/// error: of its Rust path with its shape or its codes, which a Cargo feature
/// can change while the path stays.
pub(crate) fn declaration_hash(declaration: &impl serde::Serialize) -> Result<String> {
    let bytes = serde_json::to_vec(declaration).context("serialize a declaration")?;
    Ok(format!("{:016x}", bimetal_ir::hash::fnv1a(&bytes)))
}

/// Return `reference` and every reference inside it, depth first: the items
/// of options, lists, and tuples, and the values of maps. The models that
/// named references name are not followed; see [`Contract::reaches`].
pub(super) fn nodes(reference: &TypeRef) -> impl Iterator<Item = &TypeRef> {
    let mut pending = vec![reference];
    iter::from_fn(move || {
        let reference = pending.pop()?;
        pending.extend(reference.children().iter().rev());
        Some(reference)
    })
}

/// Return every type reference that one namespace's declarations use
/// directly: model fields and aliases, callables' parameters and returns,
/// and constants.
#[must_use]
pub(super) fn namespace_refs<'a>(items: &NamespaceItems<'a>) -> Vec<&'a TypeRef> {
    let types = items
        .types
        .iter()
        .flat_map(|definition| definition.type_refs());
    let functions = items
        .functions
        .iter()
        .flat_map(|function| function.type_refs());
    let resources = items
        .resources
        .iter()
        .flat_map(|resource| resource.type_refs());
    let constants = items.constants.iter().map(|constant| &constant.ty);
    types
        .chain(functions)
        .chain(resources)
        .chain(constants)
        .collect()
}

/// Return the public name of the type that lists an error's codes.
#[must_use]
pub(super) fn error_code_alias(error: &ErrorDef) -> String {
    format!("{}Code", error.name)
}

/// Return the generated class/interface name for a tagged-enum variant.
#[must_use]
pub(super) fn tagged_variant_name(type_name: &str, variant_name: &str) -> String {
    format!("{type_name}{variant_name}")
}

/// Return the Rust names of the variants that the hosts declare as types of
/// their own: those of tagged and externally tagged enums.
#[must_use]
pub(super) fn declared_variants(definition: &TypeDef) -> Vec<&str> {
    match &definition.shape {
        TypeShape::TaggedEnum { variants, .. } => variants
            .iter()
            .map(|variant| variant.rust_name.as_str())
            .collect(),
        TypeShape::ExternalEnum { variants } => variants
            .iter()
            .map(|variant| variant.rust_name.as_str())
            .collect(),
        TypeShape::Struct { .. } | TypeShape::StringEnum { .. } | TypeShape::Alias { .. } => {
            Vec::new()
        }
    }
}

/// The schemas that one generated host package's runtime keeps in its indexed
/// table (`nativeSchemas` in TypeScript, `NATIVE_SCHEMAS` in Python), recorded
/// on first use in deterministic order.
///
/// Only models that a wrapper or constant actually reaches take a slot. String
/// enums and transparent aliases resolve in place without taking a slot, and
/// fields or variants whose schema is `null` are omitted.
#[derive(Default)]
pub(crate) struct SchemaTable {
    indices: BTreeMap<DefinitionId, usize>,
    entries: Vec<Value>,
}

impl SchemaTable {
    /// Return the schema of `reference`, recording every named model it
    /// reaches.
    #[must_use]
    pub(crate) fn spec(&mut self, reference: &TypeRef, contract: &Contract<'_>) -> Value {
        match reference {
            TypeRef::Option { item } => self.spec(item, contract),
            TypeRef::List { item } => json!(["list", self.spec(item, contract)]),
            TypeRef::Map { value } => json!(["map", self.spec(value, contract)]),
            TypeRef::Tuple { items } => {
                let items: Vec<Value> =
                    items.iter().map(|item| self.spec(item, contract)).collect();
                json!(["tuple", items])
            }
            TypeRef::Named { identity } => self.named(identity, contract),
            TypeRef::Bytes | TypeRef::FixedBytes { .. } => json!(["bytes"]),
            TypeRef::Duration => json!(["duration"]),
            TypeRef::Buffer { element } => json!(["buffer", element.numpy_name()]),
            TypeRef::Json => json!(["json"]),
            // A date-time argument may be a JavaScript `Date`.
            TypeRef::DateTime => json!(["date"]),
            TypeRef::Unit
            | TypeRef::Bool
            | TypeRef::Int { .. }
            | TypeRef::Float { .. }
            | TypeRef::String
            | TypeRef::Date
            | TypeRef::Arrow { .. }
            | TypeRef::Resource { .. }
            | TypeRef::Callback { .. } => Value::Null,
        }
    }

    /// Return the recorded model schemas in index order.
    #[must_use]
    pub(crate) fn entries(&self) -> &[Value] {
        &self.entries
    }

    /// Return the schema of the named type `identity`, recording a slot for
    /// models and enums with data.
    fn named(&mut self, identity: &DefinitionId, contract: &Contract<'_>) -> Value {
        let Ok(definition) = contract.type_definition(identity) else {
            return Value::Null;
        };
        match &definition.shape {
            TypeShape::StringEnum { .. } => return Value::Null,
            TypeShape::Alias { target } => return self.spec(target, contract),
            _ => {}
        }
        if let Some(&index) = self.indices.get(identity) {
            return json!(["named", index]);
        }
        // Reserve the slot before recursing so self- and mutually-recursive
        // models resolve to this index.
        let index = self.entries.len();
        self.indices.insert(identity.clone(), index);
        self.entries.push(Value::Null);
        let schema = self.named_schema(definition, contract);
        self.entries[index] = schema;
        json!(["named", index])
    }

    /// Build the schema of `definition`, omitting fields and variants whose
    /// own schema is `null`.
    ///
    /// A struct's schema, a struct variant's, and a tagged enum's by variant
    /// also list the `Option` fields marked `required`: Serde reads a missing
    /// `Option` as `None`, so the TypeScript runtime checks that they are
    /// present.
    fn named_schema(&mut self, definition: &TypeDef, contract: &Contract<'_>) -> Value {
        match &definition.shape {
            TypeShape::Struct { fields } => self.struct_schema(fields, contract),
            TypeShape::TaggedEnum { tag, variants } => {
                let mut variant_fields = serde_json::Map::new();
                let mut required = serde_json::Map::new();
                for variant in variants {
                    let fields = self.field_specs(&variant.fields, contract);
                    if !fields.is_empty() {
                        variant_fields.insert(variant.wire_name.clone(), Value::Object(fields));
                    }
                    let options = required_options(&variant.fields);
                    if !options.is_empty() {
                        required.insert(variant.wire_name.clone(), json!(options));
                    }
                }
                match (variant_fields.is_empty(), required.is_empty()) {
                    (true, true) => json!(["tagged"]),
                    (false, true) => json!(["tagged", tag, Value::Object(variant_fields)]),
                    (true, false) => json!(["tagged", tag, Value::Null, Value::Object(required)]),
                    (false, false) => json!([
                        "tagged",
                        tag,
                        Value::Object(variant_fields),
                        Value::Object(required)
                    ]),
                }
            }
            TypeShape::ExternalEnum { variants } => {
                let mut payloads = serde_json::Map::new();
                for variant in variants {
                    let payload = match &variant.payload {
                        VariantPayload::Unit => Value::Null,
                        VariantPayload::Value { ty } => self.spec(ty, contract),
                        VariantPayload::Fields { fields } => self.struct_schema(fields, contract),
                    };
                    if !payload.is_null() {
                        payloads.insert(variant.wire_name.clone(), payload);
                    }
                }
                if payloads.is_empty() {
                    json!(["external"])
                } else {
                    json!(["external", Value::Object(payloads)])
                }
            }
            TypeShape::Alias { .. } | TypeShape::StringEnum { .. } => Value::Null,
        }
    }

    fn field_specs(
        &mut self,
        fields: &[FieldDef],
        contract: &Contract<'_>,
    ) -> serde_json::Map<String, Value> {
        let mut map = serde_json::Map::new();
        for field in fields {
            let schema = self.spec(&field.ty, contract);
            if !schema.is_null() {
                map.insert(field.wire_name.clone(), schema);
            }
        }
        map
    }

    fn struct_schema(&mut self, fields: &[FieldDef], contract: &Contract<'_>) -> Value {
        let map = self.field_specs(fields, contract);
        let required = required_options(fields);
        match (map.is_empty(), required.is_empty()) {
            (true, true) => json!(["struct"]),
            (false, true) => json!(["struct", Value::Object(map)]),
            (true, false) => json!(["struct", Value::Null, required]),
            (false, false) => json!(["struct", Value::Object(map), required]),
        }
    }
}

/// Return, for each of `params`, whether callers may omit it: a parameter
/// with a default, or an option, when every parameter after it may be omitted
/// too. Hosts cannot skip a parameter that has a required one after it.
#[must_use]
pub(super) fn omissible_params(params: &[ParamDef]) -> Vec<bool> {
    let mut omissible = vec![false; params.len()];
    for (slot, param) in omissible.iter_mut().zip(params).rev() {
        if param.default.is_none() && !matches!(param.ty, TypeRef::Option { .. }) {
            break;
        }
        *slot = param.default.is_none();
    }
    omissible
}

/// Return the name of the property that a setter method assigns: its name
/// without the `set_` that Rust's naming asks for.
#[must_use]
pub(super) fn property_name(setter: &str) -> &str {
    setter.strip_prefix("set_").unwrap_or(setter)
}

/// Return the wire names of the `Option` fields marked `required`.
fn required_options(fields: &[FieldDef]) -> Vec<&str> {
    fields
        .iter()
        .filter(|field| field.required && matches!(field.ty, TypeRef::Option { .. }))
        .map(|field| field.wire_name.as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use bimetal_ir::{BufferElement, EnumVariantDef};

    use super::*;
    use crate::fixtures;
    use crate::namespaces::Folders;

    /// Return the Python path of every namespace of `contract`, in order.
    fn python_paths(contract: &Contract<'_>) -> Vec<String> {
        contract
            .namespaces()
            .keys()
            .map(|namespace| namespace.python_segments().join("."))
            .collect()
    }

    #[test]
    fn packages_name_their_namespaces_without_the_shared_prefix() {
        let mut manifest = fixtures::manifest();
        manifest.functions.push(fixtures::declared(
            "test-geometry",
            "test_geometry::shapes",
            "area",
        ));

        let contract = fixtures::contract(&manifest);

        assert_eq!(python_paths(&contract), ["", "geometry", "geometry.shapes"]);
    }

    #[test]
    fn every_folder_above_a_package_is_a_namespace() {
        let mut manifest = fixtures::manifest();
        manifest.functions.extend([
            fixtures::declared("xf-polymarket", "xf_polymarket::markets::fees", "fee"),
            fixtures::declared("xf-sports", "xf_sports", "score"),
        ]);
        let folders = Folders::new(
            Path::new("/work"),
            ("test", Path::new("/work/packages/bindings")),
            &[
                (
                    "xf-polymarket",
                    Path::new("/work/packages/sources/venues/polymarket"),
                ),
                ("xf-sports", Path::new("/work/packages/sources/data/sports")),
            ],
        )
        .unwrap();

        let contract = Contract::new(
            &manifest,
            folders.rule(&manifest, &BTreeSet::new()).unwrap(),
        );

        assert_eq!(
            python_paths(&contract),
            [
                "",
                "sources",
                "sources.data",
                "sources.data.sports",
                "sources.venues",
                "sources.venues.polymarket",
                "sources.venues.polymarket.markets",
                "sources.venues.polymarket.markets.fees",
            ]
        );
        let fees = contract.namespace(
            &CargoPackageId::new("xf-polymarket"),
            "xf_polymarket::markets::fees",
        );
        assert_eq!(contract.namespaces()[&fees].functions.len(), 1);
        let sources = Namespace {
            package: vec!["sources".to_owned()],
            modules: Vec::new(),
        };
        assert!(contract.namespaces()[&sources].functions.is_empty());
    }

    fn named_schema_of(definition: TypeDef) -> Value {
        let mut manifest = fixtures::manifest();
        let identity = definition.identity();
        manifest.types.push(definition);
        let contract = fixtures::contract(&manifest);
        let mut table = SchemaTable::default();
        assert_eq!(
            table.spec(&TypeRef::Named { identity }, &contract),
            json!(["named", 0])
        );
        table.entries()[0].clone()
    }

    #[test]
    fn external_enums_restore_what_each_variant_carries() {
        assert_eq!(
            named_schema_of(fixtures::external_enum()),
            json!(["external", {"circle": ["struct"]}])
        );
    }

    #[test]
    fn schemas_list_the_required_options_that_serde_would_read_as_none() {
        let optional = |name: &str| FieldDef {
            required: false,
            ..fixtures::typed_field(
                name,
                TypeRef::Option {
                    item: Box::new(TypeRef::String),
                },
            )
        };
        let required = |name: &str| FieldDef {
            required: true,
            ..optional(name)
        };
        let fields = vec![
            required("note"),
            optional("hint"),
            fixtures::typed_field("label", TypeRef::String),
        ];
        let review = fixtures::model("Review", fields.clone());
        assert_eq!(named_schema_of(review), json!(["struct", null, ["note"]]));

        let variant = |name: &str, fields: Vec<FieldDef>| EnumVariantDef {
            rust_name: name.to_owned(),
            wire_name: name.to_lowercase(),
            docs: None,
            fields,
        };
        let event = TypeDef {
            shape: TypeShape::TaggedEnum {
                tag: "kind".to_owned(),
                variants: vec![variant("Noted", fields), variant("Plain", Vec::new())],
            },
            ..fixtures::model("Event", Vec::new())
        };
        assert_eq!(
            named_schema_of(event),
            json!(["tagged", "kind", null, {"noted": ["note"]}])
        );
        assert_eq!(
            named_schema_of(fixtures::model("Plain", vec![optional("hint")])),
            json!(["struct"])
        );
    }

    #[test]
    fn reaching_follows_named_aliases() {
        let mut manifest = fixtures::manifest();
        manifest.types.push(TypeDef {
            shape: TypeShape::Alias {
                target: TypeRef::Buffer {
                    element: BufferElement::F64,
                },
            },
            ..fixtures::model("Samples", Vec::new())
        });
        let reference = TypeRef::List {
            item: Box::new(fixtures::named("Samples")),
        };
        let contract = fixtures::contract(&manifest);
        let buffer = |reference: &TypeRef| matches!(reference, TypeRef::Buffer { .. });

        assert!(
            contract
                .reaches(&reference, buffer)
                .expect("resolve named alias")
        );
        assert!(!nodes(&reference).any(buffer));
        assert!(
            !contract
                .reaches(&reference, |reference| matches!(reference, TypeRef::Bytes))
                .expect("resolve named alias")
        );
    }
}
