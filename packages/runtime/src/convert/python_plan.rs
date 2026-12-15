//! How the extension makes the Python value of a Rust result: plans that
//! follow the contract's types, so that a model arrives as an instance of its
//! generated class, a date-time as a `datetime`, and a string enum as its
//! member, with no validation in Python, since Rust checked the value.
//!
//! The generated package registers its classes in its runtime module's
//! `NATIVE_CLASSES`. An extension without that module, as in the runtime's
//! own tests, makes plain Python values (dicts, lists, and scalars).

use std::any::TypeId;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem;
use std::sync::{Arc, Mutex, OnceLock};

use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PySet, PyString, PyType};
use pyo3::{ffi, intern};

use crate::ContractType;
use crate::ir::{DefinitionId, FieldDef, TypeDef, TypeRef, TypeShape, VariantPayload};
use crate::registry::TypeRegistration;
use crate::runtime::CallbackArguments;

/// The plan of one argument or result, kept in a static at its call site so
/// that it is built once.
#[doc(hidden)]
#[derive(Debug)]
pub struct ValuePlan(OnceLock<Planned>);

/// The plan of one contract type, and whether the extension reads its
/// arguments by it.
#[derive(Debug)]
struct Planned {
    /// `None` when the value reaches a numeric buffer, which the generated
    /// code restores and validates itself.
    plan: Option<Plan>,
    /// Whether an argument is read as Python holds it after validation, rather
    /// than from the dump that the generated code passes: true for a value that
    /// is not plain and reaches no buffer.
    reads: bool,
}

impl ValuePlan {
    /// A plan that is built at its first use.
    #[must_use]
    pub const fn new() -> Self {
        Self(OnceLock::new())
    }

    fn planned(&self, reference: fn() -> TypeRef) -> &Planned {
        self.0.get_or_init(|| {
            let reference = reference();
            let plan =
                (!reaches_buffer(&reference, &mut HashSet::new())).then(|| Plan::of(&reference));
            let reads = plan
                .as_ref()
                .is_some_and(|plan| !matches!(plan, Plan::Plain));
            Planned { plan, reads }
        })
    }

    /// The plan by which the extension makes a result of `T`.
    pub(crate) fn of<T: ContractType + ?Sized>(&self) -> Option<&Plan> {
        self.planned(T::type_ref).plan.as_ref()
    }

    /// The plan by which the extension makes the arguments of a callback,
    /// a tuple of `A`'s items.
    pub(crate) fn of_arguments<A: CallbackArguments>(&self) -> Option<&Plan> {
        fn tuple_ref<A: CallbackArguments>() -> TypeRef {
            TypeRef::Tuple {
                items: A::type_refs(),
            }
        }
        self.planned(tuple_ref::<A>).plan.as_ref()
    }

    /// The plan by which the extension reads an argument of `T` as Python
    /// holds it, or `None` when it reads the argument's dump.
    pub(crate) fn reads<T: ContractType + ?Sized>(&self) -> Option<&Plan> {
        let planned = self.planned(T::type_ref);
        planned.plan.as_ref().filter(|_| planned.reads)
    }
}

impl Default for ValuePlan {
    fn default() -> Self {
        Self::new()
    }
}

/// What the extension makes of one contract type.
#[derive(Debug)]
pub(crate) enum Plan {
    /// A plain Python value: a scalar, JSON, or a container of them.
    Plain,
    /// A `datetime` with Pydantic's `TzInfo`, from RFC 3339 text.
    DateTime,
    /// A `date`, from `YYYY-MM-DD` text.
    Date,
    /// An `int` of nanoseconds, from Serde's `{secs, nanos}`.
    Duration,
    /// `bytes`.
    Bytes,
    Option(Box<Plan>),
    List(Box<Plan>),
    Tuple(Vec<Plan>),
    Map(Box<Plan>),
    /// A model, a string enum, or an enum with data.
    Named(Arc<Named>),
}

impl Plan {
    /// The plan of `reference`, which reaches no buffer.
    fn of(reference: &TypeRef) -> Self {
        match reference {
            TypeRef::DateTime => Self::DateTime,
            TypeRef::Date => Self::Date,
            TypeRef::Duration => Self::Duration,
            TypeRef::Bytes | TypeRef::FixedBytes { .. } => Self::Bytes,
            TypeRef::Option { item } => Self::of(item).wrapped(Self::Option),
            TypeRef::List { item } => Self::of(item).wrapped(Self::List),
            TypeRef::Map { value } => Self::of(value).wrapped(Self::Map),
            TypeRef::Tuple { items } => {
                let items: Vec<Self> = items.iter().map(Self::of).collect();
                if items.iter().all(|item| matches!(item, Self::Plain)) {
                    Self::Plain
                } else {
                    Self::Tuple(items)
                }
            }
            TypeRef::Named { identity } => match named(&identity.to_string()) {
                Some(named) => match &named.definition.shape {
                    TypeShape::Alias { target } => Self::of(target),
                    _ => Self::Named(Arc::clone(named)),
                },
                // A type that no linked crate derives `Model` for cannot
                // reach a host: the registry refuses the contract.
                None => Self::Plain,
            },
            TypeRef::Unit
            | TypeRef::Bool
            | TypeRef::Int { .. }
            | TypeRef::Float { .. }
            | TypeRef::String
            | TypeRef::Json
            | TypeRef::Buffer { .. }
            | TypeRef::Arrow { .. }
            | TypeRef::Resource { .. }
            | TypeRef::Callback { .. } => Self::Plain,
        }
    }

    /// `wrap` around this plan, unless the whole value is plain.
    fn wrapped(self, wrap: fn(Box<Self>) -> Self) -> Self {
        match self {
            Self::Plain => Self::Plain,
            item => wrap(Box::new(item)),
        }
    }
}

/// Whether `reference` reaches a numeric buffer, through the types it names,
/// each looked at once.
fn reaches_buffer(reference: &TypeRef, seen: &mut HashSet<&'static str>) -> bool {
    match reference {
        TypeRef::Buffer { .. } => true,
        TypeRef::Named { identity } => {
            let key = identity.to_string();
            let Some(named) = named(&key) else {
                return false;
            };
            if !seen.insert(named.key.as_str()) {
                return false;
            }
            named
                .definition
                .type_refs()
                .any(|reference| reaches_buffer(reference, seen))
        }
        _ => reference
            .children()
            .iter()
            .any(|reference| reaches_buffer(reference, seen)),
    }
}

/// One linked type of the contract, and what the extension makes of it once
/// the generated package has registered its class.
pub(crate) struct Named {
    key: String,
    definition: TypeDef,
    plan: PyOnceLock<NamedPlan>,
}

impl std::fmt::Debug for Named {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_tuple("Named").field(&self.key).finish()
    }
}

/// Every linked type indexed by its registered class key, populated once from
/// `registry::contract_hash_and_types` at module init or lazily on first use.
static NAMED: OnceLock<HashMap<String, Arc<Named>>> = OnceLock::new();

/// Populate the linked type table from the manifest built during module
/// registration so `TypeRegistration` functions do not run a second time.
pub(crate) fn seed_types(types: Vec<TypeDef>) {
    let _ = NAMED.set(index_types(types));
}

fn index_types(types: Vec<TypeDef>) -> HashMap<String, Arc<Named>> {
    types
        .into_iter()
        .map(|definition| {
            let key = definition.identity().to_string();
            let named = Named {
                key: key.clone(),
                definition,
                plan: PyOnceLock::new(),
            };
            (key, Arc::new(named))
        })
        .collect()
}

/// The linked type with `key`, the key that the generated package registers
/// its class under.
fn named(key: &str) -> Option<&'static Arc<Named>> {
    NAMED
        .get_or_init(|| {
            let mut defaults = Vec::new();
            let types: Vec<TypeDef> = inventory::iter::<TypeRegistration>
                .into_iter()
                .map(|registration| (registration.0)(&mut defaults))
                .collect();
            index_types(types)
        })
        .get(key)
}

impl Named {
    /// What the extension makes of this type, built at its first use.
    ///
    /// # Errors
    ///
    /// Returns `RuntimeError` when the generated package registered no class
    /// for the type, or when the class differs from the contract.
    pub(crate) fn plan<'a>(&'a self, py: Python<'_>) -> PyResult<&'a NamedPlan> {
        self.plan
            .get_or_try_init(py, || NamedPlan::build(py, &self.key, &self.definition))
    }
}

/// The shape of one externally tagged enum variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExternalForm {
    Unit,
    Value,
    Fields,
}

/// One variant of an externally tagged enum, with its generated model plan.
#[derive(Debug)]
pub(crate) struct ExternalVariant {
    pub(crate) form: ExternalForm,
    pub(crate) model: ModelPlan,
}

/// What the extension makes of one model, string enum, or enum with data.
#[derive(Debug)]
pub(crate) enum NamedPlan {
    Model(ModelPlan),
    /// Each member, by the text that Serde writes for it.
    StringEnum(HashMap<String, Py<PyAny>>),
    /// The model of each variant, by the value of its tag field.
    Tagged {
        tag: String,
        variants: HashMap<String, ModelPlan>,
    },
    /// The model of each variant, by its wire name.
    External(HashMap<String, ExternalVariant>),
}

impl NamedPlan {
    fn build(py: Python<'_>, key: &str, definition: &TypeDef) -> PyResult<Self> {
        let registered = find_class(py, key)?.ok_or_else(|| {
            PyRuntimeError::new_err(format!(
                "the generated package registers no class for `{key}`; run `bimetal build`"
            ))
        })?;
        Ok(match &definition.shape {
            TypeShape::Struct { fields } => {
                Self::Model(ModelPlan::build(registered.cast_into::<PyType>()?, fields)?)
            }
            TypeShape::StringEnum { .. } => {
                let mut members = HashMap::new();
                for member in registered.try_iter()? {
                    let member = member?;
                    let text: String = member.getattr(intern!(py, "value"))?.extract()?;
                    members.insert(text, member.unbind());
                }
                Self::StringEnum(members)
            }
            TypeShape::TaggedEnum { tag, variants } => {
                let classes = registered.cast::<PyDict>()?;
                let mut built = HashMap::new();
                for variant in variants {
                    let class = variant_class(classes, &variant.wire_name)?;
                    built.insert(
                        variant.wire_name.clone(),
                        ModelPlan::build(class, &variant.fields)?,
                    );
                }
                Self::Tagged {
                    tag: tag.clone(),
                    variants: built,
                }
            }
            TypeShape::ExternalEnum { variants } => {
                let classes = registered.cast::<PyDict>()?;
                let mut built = HashMap::new();
                for variant in variants {
                    let class = variant_class(classes, &variant.wire_name)?;
                    let (form, fields) = match &variant.payload {
                        VariantPayload::Unit => (ExternalForm::Unit, Vec::new()),
                        VariantPayload::Value { ty } => (
                            ExternalForm::Value,
                            vec![FieldDef {
                                rust_name: "value".to_owned(),
                                wire_name: "value".to_owned(),
                                docs: None,
                                ty: ty.clone(),
                                required: true,
                                default: None,
                                constraints: Default::default(),
                            }],
                        ),
                        VariantPayload::Fields { fields } => (ExternalForm::Fields, fields.clone()),
                    };
                    built.insert(
                        variant.wire_name.clone(),
                        ExternalVariant {
                            form,
                            model: ModelPlan::build(class, &fields)?,
                        },
                    );
                }
                Self::External(built)
            }
            TypeShape::Alias { .. } => {
                return Err(PyRuntimeError::new_err(format!(
                    "`{key}` is an alias, which has no class"
                )));
            }
        })
    }
}

/// The class of the variant `wire_name` of an enum with data.
fn variant_class<'py>(
    classes: &Bound<'py, PyDict>,
    wire_name: &str,
) -> PyResult<Bound<'py, PyType>> {
    classes
        .get_item(wire_name)?
        .ok_or_else(|| {
            PyRuntimeError::new_err(format!(
                "the generated package registers no class for the variant `{wire_name}`"
            ))
        })?
        .cast_into::<PyType>()
        .map_err(PyErr::from)
}

/// Cached C descriptor getter for an attribute found in a type's MRO.
#[derive(Debug)]
pub(crate) struct SlotGetter {
    descriptor: Py<PyAny>,
    get: ffi::descrgetfunc,
}

impl SlotGetter {
    /// Look up `name` in `class.__mro__` and extract its `tp_descr_get` slot.
    pub(crate) fn require(class: &Bound<'_, PyType>, name: &Bound<'_, PyString>) -> PyResult<Self> {
        let descriptor = find_descriptor(class, name)?.ok_or_else(|| {
            PyRuntimeError::new_err(format!("type lacks a descriptor for `{name}`"))
        })?;
        // SAFETY: `descriptor` is a live Python object under the GIL.
        let slot = unsafe {
            let descriptor_type = ffi::Py_TYPE(descriptor.as_ptr());
            ffi::PyType_GetSlot(descriptor_type, ffi::Py_tp_descr_get)
        };
        if slot.is_null() {
            return Err(PyRuntimeError::new_err(format!(
                "descriptor for `{name}` has no C getter slot"
            )));
        }
        // SAFETY: `PyType_GetSlot` for `Py_tp_descr_get` returns a
        // `descrgetfunc` pointer when non-null.
        let get: ffi::descrgetfunc = unsafe { mem::transmute(slot) };
        Ok(Self {
            descriptor: descriptor.unbind(),
            get,
        })
    }

    /// Invoke the cached descriptor getter on `instance` of `class`.
    #[inline]
    pub(crate) fn get<'py>(
        &self,
        py: Python<'py>,
        instance: *mut ffi::PyObject,
        class: *mut ffi::PyObject,
    ) -> PyResult<Bound<'py, PyAny>> {
        // SAFETY: the caller holds the GIL and `instance` is an exact instance
        // of `class`, matching the type from which this descriptor was fetched.
        let result = unsafe { (self.get)(self.descriptor.as_ptr(), instance, class) };
        // SAFETY: `tp_descr_get` returns a new reference or null with an error.
        unsafe { Bound::from_owned_ptr_or_err(py, result) }
    }

    /// Read a small non-negative integer attribute without creating a `Bound`.
    #[inline]
    pub(crate) fn get_u32(
        &self,
        py: Python<'_>,
        instance: *mut ffi::PyObject,
        class: *mut ffi::PyObject,
    ) -> PyResult<u32> {
        // SAFETY: the caller holds the GIL and `instance` is an exact instance
        // of `class`.
        let object = unsafe { (self.get)(self.descriptor.as_ptr(), instance, class) };
        if object.is_null() {
            return Err(PyErr::fetch(py));
        }
        // SAFETY: `object` is an owned reference; `PyLong_AsLong` borrows it
        // and we release it unconditionally.
        let value = unsafe {
            let number = ffi::PyLong_AsLong(object);
            ffi::Py_DecRef(object);
            number
        };
        if value < 0 {
            if PyErr::occurred(py) {
                return Err(PyErr::fetch(py));
            }
            return Err(PyValueError::new_err("the date or time is out of range"));
        }
        u32::try_from(value).map_err(|_| PyValueError::new_err("the date or time is out of range"))
    }
}

/// Cached C descriptor setter for an attribute found in a type's MRO.
#[derive(Debug)]
struct SlotSetter {
    descriptor: Py<PyAny>,
    set: ffi::descrsetfunc,
}

impl SlotSetter {
    /// Look up `name` in `class.__mro__` and extract its `tp_descr_set` slot.
    fn require(class: &Bound<'_, PyType>, name: &Bound<'_, PyString>) -> PyResult<Self> {
        let descriptor = find_descriptor(class, name)?.ok_or_else(|| {
            PyRuntimeError::new_err(format!("type lacks a descriptor for `{name}`"))
        })?;
        // SAFETY: `descriptor` is a live Python object under the GIL.
        let slot = unsafe {
            let descriptor_type = ffi::Py_TYPE(descriptor.as_ptr());
            ffi::PyType_GetSlot(descriptor_type, ffi::Py_tp_descr_set)
        };
        if slot.is_null() {
            return Err(PyRuntimeError::new_err(format!(
                "descriptor for `{name}` has no C setter slot"
            )));
        }
        // SAFETY: `PyType_GetSlot` for `Py_tp_descr_set` returns a
        // `descrsetfunc` pointer when non-null.
        let set: ffi::descrsetfunc = unsafe { mem::transmute(slot) };
        Ok(Self {
            descriptor: descriptor.unbind(),
            set,
        })
    }

    /// Invoke the cached `tp_descr_set` function pointer on `instance`.
    #[inline]
    fn set(&self, instance: &Bound<'_, PyAny>, value: *mut ffi::PyObject) -> PyResult<()> {
        // SAFETY: `instance` is a freshly allocated instance of the class from
        // which this setter was resolved; `value` is a live Python object under
        // the GIL, which `tp_descr_set` borrows and increments.
        let status = unsafe { (self.set)(self.descriptor.as_ptr(), instance.as_ptr(), value) };
        if status == 0 {
            Ok(())
        } else {
            Err(PyErr::fetch(instance.py()))
        }
    }
}

/// Find the descriptor object for `name` by walking `class.__mro__`.
fn find_descriptor<'py>(
    class: &Bound<'py, PyType>,
    name: &Bound<'py, PyString>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let py = class.py();
    let mro = class.getattr(intern!(py, "__mro__"))?;
    for base in mro.try_iter()? {
        let base = base?;
        let dict = base.getattr(intern!(py, "__dict__"))?;
        if let Ok(descriptor) = dict.get_item(name) {
            return Ok(Some(descriptor));
        }
    }
    Ok(None)
}

/// How the extension makes an instance of one generated model class.
#[derive(Debug)]
pub(crate) struct ModelPlan {
    pub(crate) class: Py<PyType>,
    /// Cached `tp_alloc` function pointer for allocating model instances.
    alloc: ffi::allocfunc,
    dict_getter: SlotGetter,
    dict_setter: SlotSetter,
    fields_set_setter: SlotSetter,
    extra_setter: SlotSetter,
    private_setter: SlotSetter,
    /// The class's fields, in its order.
    pub(crate) fields: Vec<FieldPlan>,
    /// Each field's attribute mapped to `None`, in the class's order: the
    /// `__dict__` that an instance copies, table and all, before it sets the
    /// values.
    blank: Py<PyDict>,
    /// Each field's attribute: the fields set of an instance whose fields
    /// Serde all wrote.
    every_field: Py<PySet>,
}

/// One field of a [`ModelPlan`].
#[derive(Debug)]
pub(crate) struct FieldPlan {
    /// The name that Serde writes.
    pub(crate) wire_name: String,
    /// The attribute, which keys the instance's `__dict__`.
    pub(crate) attribute: Py<PyString>,
    /// Pydantic's `FieldInfo`, which gives the field's default.
    pub(crate) info: Py<PyAny>,
    pub(crate) plan: Plan,
}

impl ModelPlan {
    /// The plan of `class`, a model whose fields Serde writes as `fields`.
    /// A field of the class that `fields` lacks is a tag, which is a string.
    fn build(class: Bound<'_, PyType>, fields: &[FieldDef]) -> PyResult<Self> {
        let py = class.py();
        let model_fields = class.getattr(intern!(py, "model_fields"))?;
        let model_fields = model_fields.cast::<PyDict>()?;
        let by_wire: HashMap<&str, &FieldDef> = fields
            .iter()
            .map(|field| (field.wire_name.as_str(), field))
            .collect();
        let mut planned = Vec::with_capacity(model_fields.len());
        let blank = PyDict::new(py);
        for (attribute, info) in model_fields.iter() {
            blank.set_item(&attribute, py.None())?;
            let alias = info.getattr(intern!(py, "serialization_alias"))?;
            let wire_name: String = if alias.is_none() {
                attribute.extract()?
            } else {
                alias.extract()?
            };
            let plan = by_wire
                .get(wire_name.as_str())
                .map_or(Plan::Plain, |field| Plan::of(&field.ty));
            planned.push(FieldPlan {
                wire_name,
                attribute: attribute.cast_into::<PyString>()?.unbind(),
                info: info.unbind(),
                plan,
            });
        }
        // SAFETY: `class` is a live `PyType` under the GIL; `PyType_GetSlot`
        // for `Py_tp_alloc` returns an `allocfunc` pointer when non-null.
        let alloc = unsafe {
            let slot = ffi::PyType_GetSlot(class.as_ptr().cast(), ffi::Py_tp_alloc);
            if slot.is_null() {
                return Err(PyRuntimeError::new_err("model class has no tp_alloc slot"));
            }
            mem::transmute::<*mut c_void, ffi::allocfunc>(slot)
        };
        let dict_name = intern!(py, "__dict__");
        let dict_getter = SlotGetter::require(&class, dict_name)?;
        let dict_setter = SlotSetter::require(&class, dict_name)?;
        let fields_set_setter =
            SlotSetter::require(&class, intern!(py, "__pydantic_fields_set__"))?;
        let extra_setter = SlotSetter::require(&class, intern!(py, "__pydantic_extra__"))?;
        let private_setter = SlotSetter::require(&class, intern!(py, "__pydantic_private__"))?;
        Ok(Self {
            class: class.unbind(),
            alloc,
            dict_getter,
            dict_setter,
            fields_set_setter,
            extra_setter,
            private_setter,
            fields: planned,
            every_field: PySet::new(py, blank.keys())?.unbind(),
            blank: blank.unbind(),
        })
    }

    /// Return whether `value` is an exact instance of this model class without
    /// refcounting its type object.
    #[inline]
    pub(crate) fn is_exact(&self, value: &Bound<'_, PyAny>) -> bool {
        // SAFETY: both `value` and `self.class` are live Python objects under the GIL.
        unsafe { ffi::Py_TYPE(value.as_ptr()) == self.class.as_ptr().cast() }
    }

    /// Read the `__dict__` attribute of an exact instance of this model via its
    /// cached descriptor getter.
    #[inline]
    pub(crate) fn instance_dict<'py>(
        &self,
        instance: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.dict_getter
            .get(instance.py(), instance.as_ptr(), self.class.as_ptr())
    }

    /// Return a fresh copy of this model's pre-sized `__dict__`, ready for
    /// field values to be written directly as Serde serializes them.
    pub(crate) fn blank_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.blank.bind(py).copy()
    }

    /// Make an instance of a unit model (no fields).
    pub(crate) fn unit_instance<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let dict = self.blank_dict(py)?;
        self.finish(py, dict, 0, |_| false)
    }

    /// Build a frozen Pydantic model instance from a populated `dict`, filling
    /// class defaults only for fields that Serde omitted.
    pub(crate) fn finish<'py>(
        &self,
        py: Python<'py>,
        dict: Bound<'py, PyDict>,
        written_count: usize,
        is_written: impl Fn(usize) -> bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let written = if written_count == self.fields.len() {
            copy_set(self.every_field.bind(py))?
        } else {
            static DEFAULT_OPTIONS: PyOnceLock<Py<PyDict>> = PyOnceLock::new();
            let options = DEFAULT_OPTIONS
                .get_or_try_init(py, || {
                    let options = PyDict::new(py);
                    options.set_item(intern!(py, "call_default_factory"), true)?;
                    Ok::<_, PyErr>(options.unbind())
                })?
                .bind(py);
            let set = PySet::empty(py)?;
            for (index, field) in self.fields.iter().enumerate() {
                let attribute = field.attribute.bind(py);
                if is_written(index) {
                    set.add(attribute)?;
                } else {
                    let default = field.info.bind(py).call_method(
                        intern!(py, "get_default"),
                        (),
                        Some(options),
                    )?;
                    // SAFETY: `dict`, `attribute`, and `default` are live under the GIL.
                    if unsafe {
                        ffi::PyDict_SetItem(dict.as_ptr(), attribute.as_ptr(), default.as_ptr())
                    } != 0
                    {
                        return Err(PyErr::fetch(py));
                    }
                }
            }
            set
        };
        // SAFETY: `self.alloc` is `self.class`'s `tp_alloc` slot and the GIL is held.
        let pointer = unsafe { (self.alloc)(self.class.as_ptr().cast(), 0) };
        // SAFETY: `tp_alloc` returns a new reference or null with an error set.
        let instance = unsafe { Bound::from_owned_ptr_or_err(py, pointer)? };
        // SAFETY: `Py_None()` returns a borrowed pointer to the singleton `None`.
        let none = unsafe { ffi::Py_None() };
        self.dict_setter.set(&instance, dict.as_ptr())?;
        self.fields_set_setter.set(&instance, written.as_ptr())?;
        self.extra_setter.set(&instance, none)?;
        self.private_setter.set(&instance, none)?;
        Ok(instance)
    }

    /// The index of the field that Serde writes as `wire_name`, looked for
    /// from `from` on first, since Serde writes a struct's fields in the
    /// order that its class has them.
    pub(crate) fn field(&self, wire_name: &str, from: usize) -> Option<usize> {
        if self
            .fields
            .get(from)
            .is_some_and(|field| field.wire_name == wire_name)
        {
            return Some(from);
        }
        let (before, after) = self.fields.split_at(from.min(self.fields.len()));
        let named = |field: &FieldPlan| field.wire_name == wire_name;
        after
            .iter()
            .position(named)
            .map(|index| from + index)
            .or_else(|| before.iter().position(named))
    }
}

/// A new set with the items of `set`, whose table it copies as it is.
fn copy_set<'py>(set: &Bound<'py, PySet>) -> PyResult<Bound<'py, PySet>> {
    // SAFETY: the `Bound` proves the interpreter lock is held; `PySet_New` returns a new
    // reference to a `set`, so the unchecked cast holds, or null with an error set.
    unsafe {
        Bound::from_owned_ptr_or_err(set.py(), ffi::PySet_New(set.as_ptr()))
            .map(|copy| copy.cast_into_unchecked())
    }
}

/// The package name of the extension, from its module, such as `probe` for
/// `probe.native`, which `register` records.
pub(crate) static PACKAGE: OnceLock<String> = OnceLock::new();

/// The generated package's `NATIVE_CLASSES`, or `None` when the extension
/// has no generated package.
pub(crate) fn classes(py: Python<'_>) -> Option<&Py<PyDict>> {
    static CLASSES: PyOnceLock<Option<Py<PyDict>>> = PyOnceLock::new();
    CLASSES
        .get_or_init(py, || runtime_table(py, intern!(py, "NATIVE_CLASSES")))
        .as_ref()
}

/// Return the class, or the table of variant classes, that `key` names in
/// the package's `NATIVE_CLASSES`, or in that of a package that its
/// `NATIVE_DEPENDENCIES` names, whose models the package imports.
fn find_class<'py>(py: Python<'py>, key: &str) -> PyResult<Option<Bound<'py, PyAny>>> {
    let local = classes(py)
        .ok_or_else(|| PyRuntimeError::new_err("the package registers no model classes"))?;
    if let Some(found) = local.bind(py).get_item(key)? {
        return Ok(Some(found));
    }
    for dependency in dependency_classes(py)? {
        if let Some(found) = dependency.bind(py).get_item(key)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// The `NATIVE_CLASSES` of each package that the generated package's
/// `NATIVE_DEPENDENCIES` names, found once.
fn dependency_classes(py: Python<'_>) -> PyResult<&[Py<PyDict>]> {
    static DEPENDENCIES: PyOnceLock<Vec<Py<PyDict>>> = PyOnceLock::new();
    let runtime = |package: &str| {
        py.import(format!(
            "{package}.{}",
            crate::ir::python_names::RUNTIME_MODULE
        ))
    };
    DEPENDENCIES
        .get_or_try_init(py, || {
            let Some(package) = PACKAGE.get() else {
                return Ok(Vec::new());
            };
            let packages: Vec<String> = runtime(package)?
                .getattr(intern!(py, "NATIVE_DEPENDENCIES"))?
                .extract()?;
            packages
                .iter()
                .map(|dependency| {
                    let table = runtime(dependency)?.getattr(intern!(py, "NATIVE_CLASSES"))?;
                    Ok(table.cast_into::<PyDict>()?.unbind())
                })
                .collect()
        })
        .map(Vec::as_slice)
}

/// The exception class of the contract error identified by `type_id` and
/// `identity`, from the module that the generated package's `NATIVE_ERRORS`
/// names for it, found once, or `None` when the extension has no generated
/// package.
#[cold]
#[inline(never)]
pub(crate) fn error_class_by_id(
    py: Python<'_>,
    type_id: TypeId,
    identity: fn() -> DefinitionId,
) -> Option<Bound<'_, PyAny>> {
    static ERRORS: PyOnceLock<Option<Py<PyDict>>> = PyOnceLock::new();
    static FOUND: OnceLock<Mutex<HashMap<TypeId, Py<PyAny>>>> = OnceLock::new();
    let found = FOUND.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(class) = found
        .lock()
        .expect("no code panics with the classes locked")
        .get(&type_id)
    {
        return Some(class.bind(py).clone());
    }
    let errors = ERRORS
        .get_or_init(py, || runtime_table(py, intern!(py, "NATIVE_ERRORS")))
        .as_ref()?;
    let key = identity().to_string();
    let (module, name): (String, String) = errors.bind(py).get_item(key).ok()??.extract().ok()?;
    let class = py.import(module).ok()?.getattr(name).ok()?;
    found
        .lock()
        .expect("no code panics with the classes locked")
        .insert(type_id, class.clone().unbind());
    Some(class)
}

/// The dictionary `name` of the generated package's runtime module.
fn runtime_table(py: Python<'_>, name: &Bound<'_, PyString>) -> Option<Py<PyDict>> {
    let package = PACKAGE.get()?;
    let runtime = py
        .import(format!(
            "{package}.{}",
            crate::ir::python_names::RUNTIME_MODULE
        ))
        .ok()?;
    let table = runtime.getattr(name).ok()?;
    table.cast_into::<PyDict>().ok().map(Bound::unbind)
}
