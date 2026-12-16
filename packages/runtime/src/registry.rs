//! Collect and validate all exports linked into one application.
//!
//! Procedural macros submit lazy registrations through `inventory`. Discovery
//! materializes those records, validates their identities and references,
//! then sorts the resulting manifest so generated packages are deterministic
//! across link orders. The CLI validates the rest, such as wire names and
//! host names, with the problems of the host projects.
//!
//! Only native builds have a registry: discovery, the Python extension, and
//! the Node.js addon read the contract, and the Wasm module, which nothing
//! asks for it, does not carry it.

mod finite;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;

use serde::Serialize;
use serde_json::Value;

use crate::ir::{
    CallableDef, CargoPackageId, ConstantDef, DefinitionId, EnumVariantDef, ErrorCode, ErrorDef,
    ExternalVariantDef, FieldConstraints, FieldDef, FunctionDef, Manifest, MethodDef, Namespace,
    ParamDef, Protocol, ResourceDef, TypeDef, TypeRef, TypeShape, VariantPayload,
};
use crate::runtime::ValueError;

/// A linked type contract produced by [`crate::Model`].
pub struct TypeRegistration(
    /// Construct the type definition at discovery time, and add a problem
    /// for each default of a field that cannot enter the contract.
    pub fn(&mut Vec<String>) -> TypeDef,
);
/// A linked error contract produced by [`crate::Error`].
pub struct ErrorRegistration(
    /// Construct the error definition at discovery time.
    pub fn() -> ErrorDef,
);
/// A linked function contract produced by [`crate::export`].
pub struct FunctionRegistration(
    /// Construct the function definition at discovery time.
    pub fn() -> FunctionDef,
);
/// A linked resource contract produced by [`crate::export`].
pub struct ResourceRegistration(
    /// Construct the resource definition at discovery time.
    pub fn() -> ResourceDef,
);
/// A linked constant contract produced by [`crate::export`].
pub struct ConstantRegistration(
    /// Serialize and construct the constant definition at discovery time.
    pub fn() -> Result<ConstantDef, String>,
);

inventory::collect!(TypeRegistration);
inventory::collect!(ErrorRegistration);
inventory::collect!(FunctionRegistration);
inventory::collect!(ResourceRegistration);
inventory::collect!(ConstantRegistration);

/// Construct a [`TypeDef`] from static macro metadata.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn type_def(
    owner: &'static str,
    rust_module: &'static str,
    id: &'static str,
    name: &'static str,
    docs: Option<&'static str>,
    shape: TypeShape,
) -> TypeDef {
    TypeDef {
        owner: CargoPackageId::new(owner),
        rust_module: rust_module.to_owned(),
        id: id.to_owned(),
        name: name.to_owned(),
        docs: docs.map(str::to_owned),
        shape,
    }
}

/// Static metadata entry for an unconstrained model field without a default.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct SimpleFieldSpec {
    /// Rust field identifier.
    pub rust_name: &'static str,
    /// Wire/JSON field name.
    pub wire_name: &'static str,
    /// Optional rustdoc text.
    pub docs: Option<&'static str>,
    /// Function pointer yielding the field's contract [`TypeRef`].
    pub ty: fn() -> TypeRef,
    /// Whether the field is required on the wire.
    pub required: bool,
}

/// Static metadata entry for a unit enum variant.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct UnitVariantSpec {
    /// Rust variant identifier.
    pub rust_name: &'static str,
    /// Wire/JSON variant name.
    pub wire_name: &'static str,
    /// Optional rustdoc text.
    pub docs: Option<&'static str>,
}

/// Construct unconstrained [`FieldDef`]s from a static slice of field specs.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn simple_fields(specs: &[SimpleFieldSpec]) -> Vec<FieldDef> {
    let mut fields = Vec::with_capacity(specs.len());
    for spec in specs {
        fields.push(FieldDef {
            rust_name: spec.rust_name.to_owned(),
            wire_name: spec.wire_name.to_owned(),
            docs: spec.docs.map(str::to_owned),
            ty: (spec.ty)(),
            required: spec.required,
            default: None,
            constraints: FieldConstraints::default(),
        });
    }
    fields
}

/// Construct a struct [`TypeShape`] whose fields are all unconstrained and
/// default-free, keeping field metadata in a static table rather than per-field
/// constructor calls.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn simple_struct(specs: &[SimpleFieldSpec]) -> TypeShape {
    TypeShape::Struct {
        fields: simple_fields(specs),
    }
}

/// Construct a string-enum [`TypeShape`] from a static slice of unit variants.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn string_enum(specs: &[UnitVariantSpec]) -> TypeShape {
    let mut variants = Vec::with_capacity(specs.len());
    for spec in specs {
        variants.push(EnumVariantDef {
            rust_name: spec.rust_name.to_owned(),
            wire_name: spec.wire_name.to_owned(),
            docs: spec.docs.map(str::to_owned),
            fields: Vec::new(),
        });
    }
    TypeShape::StringEnum { variants }
}

/// Construct an unconstrained [`FieldDef`] without a default value.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn simple_field(
    rust_name: &'static str,
    wire_name: &'static str,
    docs: Option<&'static str>,
    ty: TypeRef,
    required: bool,
) -> FieldDef {
    FieldDef {
        rust_name: rust_name.to_owned(),
        wire_name: wire_name.to_owned(),
        docs: docs.map(str::to_owned),
        ty,
        required,
        default: None,
        constraints: FieldConstraints::default(),
    }
}

/// Construct a [`FieldDef`] with an optional default and constraints.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn field_def(
    rust_name: &'static str,
    wire_name: &'static str,
    docs: Option<&'static str>,
    ty: TypeRef,
    required: bool,
    default: Option<Value>,
    constraints: FieldConstraints,
) -> FieldDef {
    FieldDef {
        rust_name: rust_name.to_owned(),
        wire_name: wire_name.to_owned(),
        docs: docs.map(str::to_owned),
        ty,
        required,
        default,
        constraints,
    }
}

/// Construct a unit [`EnumVariantDef`] with no fields.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn unit_variant_def(
    rust_name: &'static str,
    wire_name: &'static str,
    docs: Option<&'static str>,
) -> EnumVariantDef {
    EnumVariantDef {
        rust_name: rust_name.to_owned(),
        wire_name: wire_name.to_owned(),
        docs: docs.map(str::to_owned),
        fields: Vec::new(),
    }
}

/// Construct an [`EnumVariantDef`] with named fields.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn enum_variant_def(
    rust_name: &'static str,
    wire_name: &'static str,
    docs: Option<&'static str>,
    fields: Vec<FieldDef>,
) -> EnumVariantDef {
    EnumVariantDef {
        rust_name: rust_name.to_owned(),
        wire_name: wire_name.to_owned(),
        docs: docs.map(str::to_owned),
        fields,
    }
}

/// Construct a [`TypeShape::TaggedEnum`] from a static tag field name.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn tagged_enum(tag: &'static str, variants: Vec<EnumVariantDef>) -> TypeShape {
    TypeShape::TaggedEnum {
        tag: tag.to_owned(),
        variants,
    }
}

/// Construct an [`ExternalVariantDef`] from static macro metadata.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn external_variant_def(
    rust_name: &'static str,
    wire_name: &'static str,
    docs: Option<&'static str>,
    payload: VariantPayload,
) -> ExternalVariantDef {
    ExternalVariantDef {
        rust_name: rust_name.to_owned(),
        wire_name: wire_name.to_owned(),
        docs: docs.map(str::to_owned),
        payload,
    }
}

/// Construct a [`ParamDef`] from static macro metadata.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn param_def(
    rust_name: &'static str,
    host_name: &'static str,
    ty: TypeRef,
    default: Option<Value>,
) -> ParamDef {
    ParamDef {
        rust_name: rust_name.to_owned(),
        host_name: host_name.to_owned(),
        ty,
        default,
    }
}

/// Construct a [`CallableDef`] from static macro metadata.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn callable_def(
    rust_name: &'static str,
    host_name: &'static str,
    docs: Option<&'static str>,
    params: Vec<ParamDef>,
    error: Option<DefinitionId>,
    is_async: bool,
    brief: bool,
) -> CallableDef {
    CallableDef {
        rust_name: rust_name.to_owned(),
        host_name: host_name.to_owned(),
        docs: docs.map(str::to_owned),
        params,
        error,
        is_async,
        brief,
    }
}

/// Construct a [`FunctionDef`] from static macro metadata.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn function_def(
    owner: &'static str,
    rust_module: &'static str,
    native_name: &'static str,
    callable: CallableDef,
    returns: TypeRef,
) -> FunctionDef {
    FunctionDef {
        owner: CargoPackageId::new(owner),
        rust_module: rust_module.to_owned(),
        native_name: native_name.to_owned(),
        callable,
        returns,
    }
}

/// Construct a [`MethodDef`] from macro metadata.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn method_def(
    callable: CallableDef,
    returns: TypeRef,
    protocol: Option<Protocol>,
) -> MethodDef {
    MethodDef {
        callable,
        returns,
        protocol,
    }
}

/// Construct a [`ResourceDef`] from static macro metadata.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors ResourceDef fields to keep macro expansions compact"
)]
pub fn resource_def(
    owner: &'static str,
    rust_module: &'static str,
    id: &'static str,
    name: &'static str,
    native_name: &'static str,
    docs: Option<&'static str>,
    constructor: Option<CallableDef>,
    factories: Vec<CallableDef>,
    methods: Vec<MethodDef>,
) -> ResourceDef {
    ResourceDef {
        owner: CargoPackageId::new(owner),
        rust_module: rust_module.to_owned(),
        id: id.to_owned(),
        name: name.to_owned(),
        native_name: native_name.to_owned(),
        docs: docs.map(str::to_owned),
        constructor,
        factories,
        methods,
    }
}

/// Construct an [`ErrorCode`] from static macro metadata.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn error_code(
    code: &'static str,
    docs: Option<&'static str>,
    details: Option<DefinitionId>,
) -> ErrorCode {
    ErrorCode {
        code: code.to_owned(),
        docs: docs.map(str::to_owned),
        details,
    }
}

/// Construct an [`ErrorDef`] from static macro metadata.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn error_def(
    owner: &'static str,
    rust_module: &'static str,
    id: &'static str,
    name: &'static str,
    docs: Option<&'static str>,
    codes: Vec<ErrorCode>,
) -> ErrorDef {
    ErrorDef {
        owner: CargoPackageId::new(owner),
        rust_module: rust_module.to_owned(),
        id: id.to_owned(),
        name: name.to_owned(),
        docs: docs.map(str::to_owned),
        codes,
    }
}

/// Construct a [`ConstantDef`] from static macro metadata.
#[doc(hidden)]
#[cold]
#[inline(never)]
#[must_use]
pub fn constant_def(
    owner: &'static str,
    rust_module: &'static str,
    host_name: &'static str,
    docs: Option<&'static str>,
    ty: TypeRef,
    value: Value,
) -> ConstantDef {
    ConstantDef {
        owner: CargoPackageId::new(owner),
        rust_module: rust_module.to_owned(),
        host_name: host_name.to_owned(),
        docs: docs.map(str::to_owned),
        ty,
        value,
    }
}

/// One problem with the exports linked into an application.
#[must_use]
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// Two exports share the name that the host modules register them under.
    #[error("two exports share the native name `{name}`")]
    DuplicateNativeName {
        /// The repeated native name.
        name: String,
    },
    /// Two linked model or error declarations share one identity.
    #[error("two linked {kind} declarations are both `{}`", identity.id)]
    DuplicateIdentity {
        /// Kind of declaration that collided.
        kind: &'static str,
        /// Repeated identity.
        identity: DefinitionId,
    },
    /// An export uses a type that no linked crate derives `Model` for.
    #[error("an export uses `{}`, but no linked crate derives `Model` for it", identity.id)]
    MissingType {
        /// The type's identity.
        identity: DefinitionId,
    },
    /// An export returns an error that no linked crate derives `bimetal::Error`
    /// for.
    #[error(
        "an export returns `{}`, but no linked crate derives `bimetal::Error` for it",
        identity.id
    )]
    MissingError {
        /// The error's identity.
        identity: DefinitionId,
    },
    /// An exported constant could not be serialized into the contract.
    #[error("{0}")]
    InvalidConstant(String),
    /// The default of a field could not enter the contract.
    #[error("{0}")]
    InvalidDefault(String),
}

/// Every problem with the exports linked into an application, each once, so
/// that one build reports them all.
#[must_use]
#[derive(Debug)]
pub struct RegistryErrors {
    problems: Vec<RegistryError>,
}

impl fmt::Display for RegistryErrors {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let [problem] = self.problems.as_slice() {
            return write!(formatter, "{problem}");
        }
        write!(
            formatter,
            "the Rust API has {} problems:",
            self.problems.len()
        )?;
        for problem in &self.problems {
            write!(formatter, "\n  - {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for RegistryErrors {}

/// Serialize the application's contract, as discovery returns it to the CLI
/// and as the Python extension and the Node.js addon hash it.
///
/// # Errors
///
/// Returns [`RegistryErrors`] when [`manifest`] does.
///
/// # Panics
///
/// Never in practice: a manifest has only string keys, so it serializes.
pub fn contract_json(package_name: &str, package_version: &str) -> Result<String, RegistryErrors> {
    let manifest = manifest(package_name, package_version)?;
    Ok(
        serde_json::to_string(&manifest)
            .expect("a manifest has only string keys, so it serializes"),
    )
}

/// Return the hash of the application's contract, which the Node.js addon
/// carries for the generated package to check at import.
///
/// # Errors
///
/// Returns [`RegistryErrors`] when [`manifest`] does.
#[cfg(feature = "node")]
pub(crate) fn contract_hash(
    package_name: &str,
    package_version: &str,
) -> Result<String, RegistryErrors> {
    let manifest = manifest(package_name, package_version)?;
    Ok(manifest_hash(&manifest))
}

/// Return the contract hash together with the collected type definitions so
/// Python's plan cache reuses them without running `TypeRegistration` twice.
///
/// # Errors
///
/// Returns [`RegistryErrors`] when [`manifest`] does.
#[cfg(feature = "python")]
pub(crate) fn contract_hash_and_types(
    package_name: &str,
    package_version: &str,
) -> Result<(String, Vec<TypeDef>), RegistryErrors> {
    let manifest = manifest(package_name, package_version)?;
    let hash = manifest_hash(&manifest);
    Ok((hash, manifest.types))
}

/// Stream `manifest`'s JSON representation through an 8 KiB buffer into FNV-1a
/// without allocating the full JSON string.
#[cfg(any(feature = "python", feature = "node", test))]
fn manifest_hash(manifest: &Manifest) -> String {
    use std::io::BufWriter;

    let mut writer = BufWriter::with_capacity(8192, crate::ir::hash::Fnv1a::new());
    serde_json::to_writer(&mut writer, manifest)
        .expect("a manifest has only string keys, so it serializes");
    let hasher = writer
        .into_inner()
        .expect("in-memory FNV-1a writes never fail");
    format!("{:016x}", hasher.finish())
}

/// Collect and validate every export linked into an application.
///
/// # Errors
///
/// Returns every [`RegistryError`] found: exports that share a native name,
/// that use an unlinked type or error, or that contain a constant or a field
/// default that cannot enter the contract.
pub fn manifest(package_name: &str, package_version: &str) -> Result<Manifest, RegistryErrors> {
    let mut problems = Vec::new();
    let mut manifest = collect(package_name, package_version, &mut problems);
    validate(&manifest, &mut problems);
    if !problems.is_empty() {
        // Exports that share a type report its problem once.
        let mut seen = BTreeSet::new();
        problems.retain(|problem| seen.insert(problem.to_string()));
        return Err(RegistryErrors { problems });
    }
    sort(&mut manifest);
    Ok(manifest)
}

/// Build the manifest of every linked registration, and add a problem for
/// each constant and each field default that cannot enter the contract.
fn collect(
    package_name: &str,
    package_version: &str,
    problems: &mut Vec<RegistryError>,
) -> Manifest {
    let mut constants = Vec::new();
    for registration in inventory::iter::<ConstantRegistration> {
        match (registration.0)() {
            Ok(constant) => constants.push(constant),
            Err(message) => problems.push(RegistryError::InvalidConstant(message)),
        }
    }
    let mut defaults = Vec::new();
    let types = inventory::iter::<TypeRegistration>
        .into_iter()
        .map(|item| (item.0)(&mut defaults))
        .collect();
    // The registrations come in link order, which differs between builds.
    defaults.sort();
    problems.extend(defaults.into_iter().map(RegistryError::InvalidDefault));
    Manifest {
        package_name: package_name.to_owned(),
        package_version: package_version.to_owned(),
        types,
        errors: inventory::iter::<ErrorRegistration>
            .into_iter()
            .map(|item| (item.0)())
            .collect(),
        functions: inventory::iter::<FunctionRegistration>
            .into_iter()
            .map(|item| (item.0)())
            .collect(),
        resources: inventory::iter::<ResourceRegistration>
            .into_iter()
            .map(|item| (item.0)())
            .collect(),
        constants,
    }
}

/// Return what an absent `field` of the declaration `owner` holds: what
/// `make`, the function that `name` names, returns, as Serde writes it.
/// `check` checks the field's rules and the rules inside the value. A
/// default that cannot enter the contract, such as one that holds a NaN that
/// JSON would write as `null`, gives `None` and adds to `problems`.
///
/// A package rebuilds its contract when it loads and compares it with the
/// one that the build read, so `make` must return the same value on every
/// call.
#[doc(hidden)]
#[cold]
#[inline(never)]
pub fn field_default<T>(
    owner: &str,
    field: &str,
    make: fn() -> T,
    name: &str,
    check: fn(&T) -> Result<(), ValueError>,
    problems: &mut Vec<String>,
) -> Option<Value>
where
    T: Serialize,
{
    let default = make();
    if let Err(violation) = check(&default) {
        record_field_default_violation(owner, field, &violation, problems);
        return None;
    }
    if finite::has_non_finite_float(&default) {
        record_field_default_non_finite(owner, field, problems);
        return None;
    }
    finish_field_default(
        owner,
        field,
        name,
        serde_json::to_value(default),
        serde_json::to_value(make()),
        problems,
    )
}

#[cold]
#[inline(never)]
fn record_field_default_violation(
    owner: &str,
    field: &str,
    violation: &ValueError,
    problems: &mut Vec<String>,
) {
    problems.push(format!(
        "the default of field `{field}` of `{owner}` breaks a field rule: {violation}"
    ));
}

#[cold]
#[inline(never)]
fn record_field_default_non_finite(owner: &str, field: &str, problems: &mut Vec<String>) {
    problems.push(format!(
        "the default of field `{field}` of `{owner}` holds a NaN or an infinity, which the generated packages cannot represent; use a finite value"
    ));
}

#[cold]
#[inline(never)]
fn finish_field_default(
    owner: &str,
    field: &str,
    name: &str,
    first: Result<Value, serde_json::Error>,
    second: Result<Value, serde_json::Error>,
    problems: &mut Vec<String>,
) -> Option<Value> {
    let problem = match (first, second) {
        (Ok(first), Ok(second)) => {
            let first = sorted(first);
            if first == sorted(second) {
                return Some(first);
            }
            format!("changes from one call of `{name}` to the next")
        }
        (Err(error), _) | (_, Err(error)) => format!("could not serialize as JSON: {error}"),
    };
    problems.push(format!(
        "the default of field `{field}` of `{owner}` {problem}"
    ));
    None
}

/// Return `value`, the default of a parameter of the contract type
/// `reference`, as the hosts write it in their signatures: as Serde writes it,
/// but a duration as its nanoseconds, which the hosts pass for one.
///
/// # Panics
///
/// Panics if Serde cannot write `value` as JSON, which no contract type does.
#[doc(hidden)]
#[must_use]
pub fn parameter_default<T: Serialize + ?Sized>(value: &T, reference: &TypeRef) -> Value {
    let written = serde_json::to_value(value).expect("a parameter's default serializes as JSON");
    nanoseconds(written, reference)
}

/// Write the Serde form of a duration, or of an option of one, as its
/// nanoseconds.
fn nanoseconds(value: Value, reference: &TypeRef) -> Value {
    match reference {
        TypeRef::Option { item } => nanoseconds(value, item),
        TypeRef::Duration => {
            let part = |name: &str| value.get(name).and_then(Value::as_u64);
            // A duration past `u64` nanoseconds keeps Serde's form, which the
            // build refuses as a default.
            match (part("secs"), part("nanos")) {
                (Some(secs), Some(nanos)) => secs
                    .checked_mul(1_000_000_000)
                    .and_then(|whole| whole.checked_add(nanos))
                    .map_or(value, Value::from),
                _ => value,
            }
        }
        _ => value,
    }
}

/// Return `value` with the keys of every object in order. Serde writes a
/// `HashMap` in an order that changes from one process to the next, which
/// `serde_json` keeps when a crate turns on its `preserve_order`.
fn sorted(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        Value::Object(entries) => {
            let entries: BTreeMap<String, Value> = entries
                .into_iter()
                .map(|(key, value)| (key, sorted(value)))
                .collect();
            Value::Object(entries.into_iter().collect())
        }
        scalar => scalar,
    }
}

/// Add a problem for each pair of exports that share a native name, each
/// repeated identity, and each type or error that no linked crate registered.
fn validate(manifest: &Manifest, problems: &mut Vec<RegistryError>) {
    let mut native_names =
        HashSet::with_capacity(manifest.functions.len() + manifest.resources.len());
    let exports = manifest
        .functions
        .iter()
        .map(|item| item.native_name.as_str())
        .chain(
            manifest
                .resources
                .iter()
                .map(|item| item.native_name.as_str()),
        );
    for name in exports {
        if !native_names.insert(name) {
            problems.push(RegistryError::DuplicateNativeName {
                name: name.to_owned(),
            });
        }
    }
    let type_ids = unique_ids(
        "model",
        manifest.types.len(),
        manifest
            .types
            .iter()
            .map(|item| (item.owner.0.as_str(), item.id.as_str())),
        problems,
    );
    let error_ids = unique_ids(
        "error",
        manifest.errors.len(),
        manifest
            .errors
            .iter()
            .map(|item| (item.owner.0.as_str(), item.id.as_str())),
        problems,
    );
    let mut missing_types = BTreeSet::new();
    for reference in manifest.type_refs() {
        collect_missing_types(reference, &type_ids, &mut missing_types);
    }
    problems.extend(
        missing_types
            .into_iter()
            .map(|identity| RegistryError::MissingType { identity }),
    );
    let missing_errors: BTreeSet<&DefinitionId> = manifest
        .callables()
        .filter_map(|callable| callable.error.as_ref())
        .filter(|identity| !error_ids.contains(&(identity.owner.0.as_str(), identity.id.as_str())))
        .collect();
    problems.extend(
        missing_errors
            .into_iter()
            .map(|identity| RegistryError::MissingError {
                identity: identity.clone(),
            }),
    );
}

/// Sort every list of the manifest by namespace and name, so that the
/// generated packages do not depend on the link order.
fn sort(manifest: &mut Manifest) {
    let rule = manifest.namespace_rule();
    // Compute each unique `(owner, rust_module)` namespace once and rank them
    // so sorting does not allocate `Namespace` or clone names per item.
    let mut unique: HashMap<(&str, &str), Namespace> = HashMap::new();
    let origins = manifest
        .types
        .iter()
        .map(|item| (&item.owner, item.rust_module.as_str()))
        .chain(
            manifest
                .errors
                .iter()
                .map(|item| (&item.owner, item.rust_module.as_str())),
        )
        .chain(
            manifest
                .functions
                .iter()
                .map(|item| (&item.owner, item.rust_module.as_str())),
        )
        .chain(
            manifest
                .resources
                .iter()
                .map(|item| (&item.owner, item.rust_module.as_str())),
        )
        .chain(
            manifest
                .constants
                .iter()
                .map(|item| (&item.owner, item.rust_module.as_str())),
        );
    for (owner, rust_module) in origins {
        unique
            .entry((owner.0.as_str(), rust_module))
            .or_insert_with(|| rule.namespace(owner, rust_module));
    }
    let mut ordered: Vec<Namespace> = unique.values().cloned().collect();
    ordered.sort();
    ordered.dedup();
    let mut ranks: HashMap<String, HashMap<String, usize>> = HashMap::new();
    for ((owner, rust_module), namespace) in unique {
        let rank = ordered
            .binary_search(&namespace)
            .expect("every namespace in unique is in ordered");
        ranks
            .entry(owner.to_owned())
            .or_default()
            .insert(rust_module.to_owned(), rank);
    }
    let rank_of = |owner: &CargoPackageId, rust_module: &str| -> usize {
        ranks[owner.0.as_str()][rust_module]
    };
    manifest.types.sort_by(|left, right| {
        rank_of(&left.owner, &left.rust_module)
            .cmp(&rank_of(&right.owner, &right.rust_module))
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.id.cmp(&right.id))
    });
    manifest.errors.sort_by(|left, right| {
        rank_of(&left.owner, &left.rust_module)
            .cmp(&rank_of(&right.owner, &right.rust_module))
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.id.cmp(&right.id))
    });
    manifest.functions.sort_by(|left, right| {
        rank_of(&left.owner, &left.rust_module)
            .cmp(&rank_of(&right.owner, &right.rust_module))
            .then_with(|| left.callable.host_name.cmp(&right.callable.host_name))
            .then_with(|| left.callable.rust_name.cmp(&right.callable.rust_name))
    });
    manifest.resources.sort_by(|left, right| {
        rank_of(&left.owner, &left.rust_module)
            .cmp(&rank_of(&right.owner, &right.rust_module))
            .then_with(|| left.name.cmp(&right.name))
    });
    manifest.constants.sort_by(|left, right| {
        rank_of(&left.owner, &left.rust_module)
            .cmp(&rank_of(&right.owner, &right.rust_module))
            .then_with(|| left.host_name.cmp(&right.host_name))
    });
}

/// Collect borrowed `(owner, id)` identities, reporting each one that repeats.
fn unique_ids<'a>(
    kind: &'static str,
    capacity: usize,
    values: impl Iterator<Item = (&'a str, &'a str)>,
    problems: &mut Vec<RegistryError>,
) -> HashSet<(&'a str, &'a str)> {
    let mut seen = HashSet::with_capacity(capacity);
    for (owner, id) in values {
        if !seen.insert((owner, id)) {
            problems.push(RegistryError::DuplicateIdentity {
                kind,
                identity: DefinitionId::new(owner, id),
            });
        }
    }
    seen
}

/// Collect the named types that a reference uses but no linked crate
/// registered.
fn collect_missing_types(
    reference: &TypeRef,
    types: &HashSet<(&str, &str)>,
    missing: &mut BTreeSet<DefinitionId>,
) {
    if let TypeRef::Named { identity } = reference
        && !types.contains(&(identity.owner.0.as_str(), identity.id.as_str()))
    {
        missing.insert(identity.clone());
    }
    for child in reference.children() {
        collect_missing_types(child, types, missing);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::discovery;

    #[test]
    fn every_problem_is_reported_after_a_count() {
        let errors = RegistryErrors {
            problems: vec![
                RegistryError::InvalidConstant("constant `A` breaks a field rule".to_owned()),
                RegistryError::DuplicateNativeName {
                    name: "__bimetal_function_app_0".to_owned(),
                },
            ],
        };

        assert_eq!(
            errors.to_string(),
            "the Rust API has 2 problems:\n  - constant `A` breaks a field rule\n  - two exports share the native name `__bimetal_function_app_0`"
        );
    }

    #[test]
    fn streaming_manifest_hash_matches_contract_json_hash() {
        let manifest = Manifest {
            package_name: "demo".to_owned(),
            package_version: "1.0.0".to_owned(),
            types: vec![type_def(
                "demo",
                "demo::models",
                "demo::models::Item",
                "Item",
                Some("An item."),
                TypeShape::Struct {
                    fields: vec![simple_field("id", "id", None, TypeRef::String, true)],
                },
            )],
            errors: Vec::new(),
            functions: Vec::new(),
            resources: Vec::new(),
            constants: Vec::new(),
        };
        let json = serde_json::to_string(&manifest).expect("manifest serializes");
        assert_eq!(
            manifest_hash(&manifest),
            discovery::contract_hash(json.as_bytes())
        );
    }
}
