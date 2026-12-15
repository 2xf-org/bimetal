//! A Serde serializer that makes the Python value of a Rust result by its
//! [`Plan`]: plain values as Python primitives, lists, tuples, and dicts, and
//! models, string enums, date-times, dates and durations as Pydantic would
//! validate them.

use std::collections::HashMap;
use std::fmt::{self, Display, Write as _};

use pyo3::IntoPyObjectExt;
use pyo3::exceptions::PyValueError;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyList, PyString, PyTuple};
use serde::ser::{self, Serialize};

use super::python_plan::{ExternalVariant, ModelPlan, NamedPlan, Plan};
use super::python_time;
use super::short_text::ShortText;

/// Make the Python value of `value` by `plan`.
///
/// # Errors
///
/// Returns `ValueError` when Serde writes the value in another shape than
/// its contract type has, or a Python error from making it.
pub(crate) fn to_python<'py, T: Serialize + ?Sized>(
    py: Python<'py>,
    plan: &Plan,
    value: &T,
) -> PyResult<Bound<'py, PyAny>> {
    value
        .serialize(Serializer { py, plan })
        .map_err(|Error(error)| error)
}

/// Make a plain Python value without a plan (for plain types, standalone
/// extensions, and buffer-reaching values validated by Pydantic).
///
/// # Errors
///
/// Returns `ValueError` when serialization fails, or a Python error from
/// constructing the object.
pub(crate) fn to_plain<'py, T: Serialize + ?Sized>(
    py: Python<'py>,
    value: &T,
) -> PyResult<Bound<'py, PyAny>> {
    to_python(py, &Plan::Plain, value)
}

fn to_python_inner<'py, T: Serialize + ?Sized>(
    py: Python<'py>,
    plan: &Plan,
    value: &T,
) -> Result<Bound<'py, PyAny>> {
    value.serialize(Serializer { py, plan })
}

/// A failure while serializing, which carries the Python error.
#[derive(Debug)]
pub(crate) struct Error(PyErr);

impl Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for Error {}

impl ser::Error for Error {
    fn custom<T: Display>(message: T) -> Self {
        Self(PyValueError::new_err(message.to_string()))
    }
}

impl From<PyErr> for Error {
    fn from(error: PyErr) -> Self {
        Self(error)
    }
}

type Result<T> = std::result::Result<T, Error>;

/// A failure with `message`, as a `ValueError`.
#[cold]
fn custom(message: impl Display) -> Error {
    <Error as ser::Error>::custom(message)
}

/// Serializes one value by one plan.
struct Serializer<'a, 'py> {
    py: Python<'py>,
    plan: &'a Plan,
}

impl<'a, 'py> Serializer<'a, 'py> {
    /// Report a value that Serde writes as `wrote` where the plan expects
    /// another shape: a contract type that its `Serialize` does not match.
    #[cold]
    #[inline(never)]
    fn mismatch(&self, wrote: &str) -> Error {
        Error(PyValueError::new_err(format!(
            "Rust wrote {wrote} where its contract type expects {}",
            describe(self.plan)
        )))
    }

    /// The model, string enum or enum with data that the plan names.
    fn named(&self) -> Result<Option<&'a NamedPlan>> {
        Ok(match self.plan {
            Plan::Named(named) => Some(named.plan(self.py)?),
            _ => None,
        })
    }
}

/// Describe a plan for an error.
fn describe(plan: &Plan) -> &'static str {
    match plan {
        Plan::Plain => "a plain value",
        Plan::DateTime => "a date-time",
        Plan::Date => "a date",
        Plan::Duration => "a duration",
        Plan::Bytes => "bytes",
        Plan::Option(_) => "an option",
        Plan::List(_) => "a list",
        Plan::Tuple(_) => "a tuple",
        Plan::Map(_) => "a map",
        Plan::Named(_) => "a model or an enum",
    }
}

macro_rules! plain_number {
    ($($method:ident: $ty:ty => $label:literal;)+) => {
        $(
            #[inline]
            fn $method(self, value: $ty) -> Result<Self::Ok> {
                if matches!(self.plan, Plan::Plain) {
                    return Ok(value.into_bound_py_any(self.py)?);
                }
                Err(self.mismatch($label))
            }
        )+
    };
}

impl<'a, 'py> ser::Serializer for Serializer<'a, 'py> {
    type Ok = Bound<'py, PyAny>;
    type Error = Error;
    type SerializeSeq = Items<'a, 'py>;
    type SerializeTuple = Items<'a, 'py>;
    type SerializeTupleStruct = Items<'a, 'py>;
    type SerializeTupleVariant = Items<'a, 'py>;
    type SerializeMap = Entries<'a, 'py>;
    type SerializeStruct = Fields<'a, 'py>;
    type SerializeStructVariant = Fields<'a, 'py>;

    #[inline]
    fn serialize_bool(self, value: bool) -> Result<Self::Ok> {
        if matches!(self.plan, Plan::Plain) {
            return Ok(PyBool::new(self.py, value).to_owned().into_any());
        }
        Err(self.mismatch("a bool"))
    }

    plain_number! {
        serialize_i8: i8 => "an integer";
        serialize_i16: i16 => "an integer";
        serialize_i32: i32 => "an integer";
        serialize_i64: i64 => "an integer";
        serialize_i128: i128 => "an integer";
        serialize_u8: u8 => "an integer";
        serialize_u16: u16 => "an integer";
        serialize_u32: u32 => "an integer";
        serialize_u64: u64 => "an integer";
        serialize_u128: u128 => "an integer";
        serialize_f32: f32 => "a float";
        serialize_f64: f64 => "a float";
    }

    fn serialize_char(self, value: char) -> Result<Self::Ok> {
        if matches!(self.plan, Plan::Plain) {
            let mut buffer = [0_u8; 4];
            let text = value.encode_utf8(&mut buffer);
            return Ok(PyString::new(self.py, text).into_any());
        }
        Err(self.mismatch("a character"))
    }

    fn serialize_str(self, text: &str) -> Result<Self::Ok> {
        match self.plan {
            Plan::Plain => Ok(PyString::new(self.py, text).into_any()),
            Plan::DateTime => Ok(python_time::date_time(self.py, text)?),
            Plan::Date => Ok(python_time::date(self.py, text)?),
            _ => match self.named()? {
                Some(NamedPlan::StringEnum(members)) => member(self.py, members, text),
                _ => Err(self.mismatch("text")),
            },
        }
    }

    /// Write text that fits a [`ShortText`], such as a date-time's, on the
    /// stack, and longer text on the heap.
    fn collect_str<T: ?Sized + Display>(self, value: &T) -> Result<Self::Ok> {
        let mut text = ShortText::new();
        if write!(text, "{value}").is_ok() {
            return self.serialize_str(text.as_str());
        }
        self.serialize_str(&value.to_string())
    }

    fn serialize_bytes(self, bytes: &[u8]) -> Result<Self::Ok> {
        match self.plan {
            Plan::Plain | Plan::Bytes => Ok(PyBytes::new(self.py, bytes).into_any()),
            _ => Err(self.mismatch("bytes")),
        }
    }

    fn serialize_none(self) -> Result<Self::Ok> {
        match self.plan {
            Plan::Plain | Plan::Option(_) => Ok(self.py.None().into_bound(self.py)),
            _ => Err(self.mismatch("nothing")),
        }
    }

    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<Self::Ok> {
        match self.plan {
            Plan::Plain => value.serialize(self),
            Plan::Option(item) => to_python_inner(self.py, item, value),
            _ => Err(self.mismatch("an option")),
        }
    }

    fn serialize_unit(self) -> Result<Self::Ok> {
        if matches!(self.plan, Plan::Plain) {
            return Ok(self.py.None().into_bound(self.py));
        }
        Err(self.mismatch("a unit"))
    }

    fn serialize_unit_struct(self, _: &'static str) -> Result<Self::Ok> {
        self.serialize_unit()
    }

    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<Self::Ok> {
        if matches!(self.plan, Plan::Plain) {
            return Ok(PyString::new(self.py, variant).into_any());
        }
        match self.named()? {
            Some(NamedPlan::StringEnum(members)) => member(self.py, members, variant),
            Some(NamedPlan::External(variants)) => {
                Ok(external_model(variants, variant)?.unit_instance(self.py)?)
            }
            _ => Err(self.mismatch("a unit variant")),
        }
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<Self::Ok> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Self::Ok> {
        if matches!(self.plan, Plan::Plain) {
            let serialized = to_python_inner(self.py, &Plan::Plain, value)?;
            return wrap_variant_dict(self.py, variant, serialized);
        }
        let (model, index, dict) = prepare_external_value(&self, variant)?;
        let serialized = to_python_inner(self.py, &model.fields[index].plan, value)?;
        finish_external_value(self.py, model, index, dict, serialized)
    }

    fn serialize_seq(self, length: Option<usize>) -> Result<Items<'a, 'py>> {
        Items::seq(self, length)
    }

    fn serialize_tuple(self, length: usize) -> Result<Items<'a, 'py>> {
        Items::tuple(self, length)
    }

    fn serialize_tuple_struct(self, _: &'static str, length: usize) -> Result<Items<'a, 'py>> {
        Items::tuple(self, length)
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        length: usize,
    ) -> Result<Items<'a, 'py>> {
        Items::tuple_variant(self, variant, length)
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Entries<'a, 'py>> {
        match self.plan {
            Plan::Plain => Ok(Entries {
                py: self.py,
                plan: &Plan::Plain,
                dict: PyDict::new(self.py),
                key: None,
            }),
            Plan::Map(value) => Ok(Entries {
                py: self.py,
                plan: value,
                dict: PyDict::new(self.py),
                key: None,
            }),
            _ => Err(self.mismatch("a map")),
        }
    }

    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Fields<'a, 'py>> {
        match self.plan {
            Plan::Plain => return Ok(Fields::plain(self.py, None)),
            Plan::Duration => return Ok(Fields::duration(self.py)),
            Plan::Named(_) => {}
            _ => return Err(self.mismatch("a struct")),
        }
        match self.named()? {
            Some(NamedPlan::Model(model)) => Fields::model(self.py, model),
            Some(NamedPlan::Tagged { tag, variants }) => Ok(Fields::tagged(self.py, tag, variants)),
            _ => Err(self.mismatch("a struct")),
        }
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Fields<'a, 'py>> {
        if matches!(self.plan, Plan::Plain) {
            return Ok(Fields::plain(self.py, Some(variant)));
        }
        match self.named()? {
            Some(NamedPlan::External(variants)) => {
                Fields::model(self.py, external_model(variants, variant)?)
            }
            _ => Err(self.mismatch("a struct variant")),
        }
    }
}

fn wrap_variant_dict<'py>(
    py: Python<'py>,
    variant: &'static str,
    value: Bound<'py, PyAny>,
) -> Result<Bound<'py, PyAny>> {
    let dict = PyDict::new(py);
    dict.set_item(variant, value)?;
    Ok(dict.into_any())
}

fn prepare_external_value<'a, 'py>(
    serializer: &Serializer<'a, 'py>,
    variant: &'static str,
) -> Result<(&'a ModelPlan, usize, Bound<'py, PyDict>)> {
    let Some(NamedPlan::External(variants)) = serializer.named()? else {
        return Err(serializer.mismatch("a variant with a value"));
    };
    let model = external_model(variants, variant)?;
    let index = model
        .field("value", 0)
        .ok_or_else(|| serializer.mismatch("a variant with a value"))?;
    let dict = model.blank_dict(serializer.py)?;
    Ok((model, index, dict))
}

fn finish_external_value<'py>(
    py: Python<'py>,
    model: &ModelPlan,
    index: usize,
    dict: Bound<'py, PyDict>,
    value: Bound<'py, PyAny>,
) -> Result<Bound<'py, PyAny>> {
    dict.set_item(model.fields[index].attribute.bind(py), value)?;
    Ok(model.finish(py, dict, 1, |slot| slot == index)?)
}

/// The member of a string enum that Serde writes as `text`.
fn member<'py>(
    py: Python<'py>,
    members: &HashMap<String, Py<PyAny>>,
    text: &str,
) -> Result<Bound<'py, PyAny>> {
    members
        .get(text)
        .map(|member| member.bind(py).clone())
        .ok_or_else(|| custom(format!("`{text}` is no member of its enum")))
}

/// The model of the variant `variant` of a tagged enum.
fn model<'a>(variants: &'a HashMap<String, ModelPlan>, variant: &str) -> Result<&'a ModelPlan> {
    variants
        .get(variant)
        .ok_or_else(|| custom(format!("`{variant}` is no variant of its enum")))
}

/// The model of the variant `variant` of an externally tagged enum.
fn external_model<'a>(
    variants: &'a HashMap<String, ExternalVariant>,
    variant: &str,
) -> Result<&'a ModelPlan> {
    variants
        .get(variant)
        .map(|variant| &variant.model)
        .ok_or_else(|| custom(format!("`{variant}` is no variant of its enum")))
}

/// How each item's plan is selected while building a sequence.
#[derive(Clone, Copy)]
enum ItemPlan<'a> {
    Same(&'a Plan),
    Each(&'a [Plan]),
}

/// Output container for [`Items`]. Known-length lists write directly into a
/// pre-allocated `PyList`, avoiding an intermediate `Vec` and second pass.
enum SequenceTarget<'py> {
    PreallocList {
        list: Bound<'py, PyList>,
        len: usize,
        index: usize,
    },
    GrowList(Bound<'py, PyList>),
    Tuple(Vec<Bound<'py, PyAny>>),
    TupleVariant {
        variant: &'static str,
        items: Vec<Bound<'py, PyAny>>,
    },
    Bytes(Vec<Bound<'py, PyAny>>),
}

impl<'py> SequenceTarget<'py> {
    fn prealloc_list(py: Python<'py>, len: usize) -> Result<Self> {
        if len == 0 {
            return Ok(Self::GrowList(PyList::empty(py)));
        }
        let Ok(size) = ffi::Py_ssize_t::try_from(len) else {
            return Ok(Self::GrowList(PyList::empty(py)));
        };
        // SAFETY: `py` holds the GIL and `size` is positive. `PyList_New`
        // allocates a `PyList` with NULL-initialized slots (or returns NULL
        // with an exception set), and CPython's `list_dealloc` uses
        // `Py_XDECREF`, so dropping before every slot is filled is safe.
        // Avoiding an intermediate `Vec` removes a heap allocation and a
        // second copy pass over every list returned to Python.
        let list = unsafe {
            let ptr = ffi::PyList_New(size);
            Bound::from_owned_ptr_or_err(py, ptr)?.cast_into_unchecked::<PyList>()
        };
        Ok(Self::PreallocList {
            list,
            len,
            index: 0,
        })
    }

    fn current_len(&self) -> usize {
        match self {
            Self::PreallocList { index, .. } => *index,
            Self::GrowList(list) => list.len(),
            Self::Tuple(items) | Self::TupleVariant { items, .. } | Self::Bytes(items) => {
                items.len()
            }
        }
    }
}

/// The items of a list, a tuple, a tuple variant, or bytes.
pub(crate) struct Items<'a, 'py> {
    py: Python<'py>,
    item_plan: ItemPlan<'a>,
    target: SequenceTarget<'py>,
}

impl<'a, 'py> Items<'a, 'py> {
    fn seq(serializer: Serializer<'a, 'py>, length: Option<usize>) -> Result<Self> {
        let (item_plan, target) = match serializer.plan {
            Plan::Plain => (
                ItemPlan::Same(&Plan::Plain),
                match length {
                    Some(len) => SequenceTarget::prealloc_list(serializer.py, len)?,
                    None => SequenceTarget::GrowList(PyList::empty(serializer.py)),
                },
            ),
            Plan::List(item) => (
                ItemPlan::Same(item),
                match length {
                    Some(len) => SequenceTarget::prealloc_list(serializer.py, len)?,
                    None => SequenceTarget::GrowList(PyList::empty(serializer.py)),
                },
            ),
            Plan::Tuple(items) => (
                ItemPlan::Each(items),
                SequenceTarget::Tuple(Vec::with_capacity(length.unwrap_or(0))),
            ),
            Plan::Bytes => (
                ItemPlan::Same(&Plan::Plain),
                SequenceTarget::Bytes(Vec::with_capacity(length.unwrap_or(0))),
            ),
            _ => return Err(serializer.mismatch("a sequence")),
        };
        Ok(Self {
            py: serializer.py,
            item_plan,
            target,
        })
    }

    fn tuple(serializer: Serializer<'a, 'py>, length: usize) -> Result<Self> {
        let (item_plan, target) = match serializer.plan {
            Plan::Plain => (
                ItemPlan::Same(&Plan::Plain),
                SequenceTarget::Tuple(Vec::with_capacity(length)),
            ),
            Plan::Tuple(items) => (
                ItemPlan::Each(items),
                SequenceTarget::Tuple(Vec::with_capacity(length)),
            ),
            Plan::List(item) => (
                ItemPlan::Same(item),
                SequenceTarget::prealloc_list(serializer.py, length)?,
            ),
            Plan::Bytes => (
                ItemPlan::Same(&Plan::Plain),
                SequenceTarget::Bytes(Vec::with_capacity(length)),
            ),
            _ => return Err(serializer.mismatch("a sequence")),
        };
        Ok(Self {
            py: serializer.py,
            item_plan,
            target,
        })
    }

    fn tuple_variant(
        serializer: Serializer<'a, 'py>,
        variant: &'static str,
        length: usize,
    ) -> Result<Self> {
        if !matches!(serializer.plan, Plan::Plain) {
            return Err(serializer.mismatch("a tuple variant"));
        }
        Ok(Self {
            py: serializer.py,
            item_plan: ItemPlan::Same(&Plan::Plain),
            target: SequenceTarget::TupleVariant {
                variant,
                items: Vec::with_capacity(length),
            },
        })
    }

    #[inline]
    fn next_plan(&self) -> Result<&'a Plan> {
        match self.item_plan {
            ItemPlan::Same(plan) => Ok(plan),
            ItemPlan::Each(plans) => self.next_tuple_plan(plans),
        }
    }

    #[cold]
    #[inline(never)]
    fn next_tuple_plan(&self, plans: &'a [Plan]) -> Result<&'a Plan> {
        plans
            .get(self.target.current_len())
            .ok_or_else(|| custom("a tuple has more items than its type"))
    }

    #[inline]
    fn push_value(&mut self, value: Bound<'py, PyAny>) -> Result<()> {
        match &mut self.target {
            SequenceTarget::PreallocList { list, len, index } if *index < *len => {
                let slot = *index as ffi::Py_ssize_t;
                *index += 1;
                // SAFETY: `list` is a `PyList` of length `*len`, `slot` is in
                // bounds and NULL-initialized, and `PyList_SetItem` steals
                // `value`'s owned reference without refcount churn.
                let status = unsafe { ffi::PyList_SetItem(list.as_ptr(), slot, value.into_ptr()) };
                if status != 0 {
                    return Err(PyErr::fetch(self.py).into());
                }
                Ok(())
            }
            _ => self.push_value_slow(value),
        }
    }

    #[inline(never)]
    fn push_value_slow(&mut self, value: Bound<'py, PyAny>) -> Result<()> {
        match &mut self.target {
            SequenceTarget::PreallocList { list, .. } | SequenceTarget::GrowList(list) => {
                list.append(value)?;
            }
            SequenceTarget::Tuple(items)
            | SequenceTarget::TupleVariant { items, .. }
            | SequenceTarget::Bytes(items) => items.push(value),
        }
        Ok(())
    }

    fn push<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<()> {
        let plan = self.next_plan()?;
        let item = to_python_inner(self.py, plan, value)?;
        self.push_value(item)
    }

    fn finish(self) -> Result<Bound<'py, PyAny>> {
        Ok(match self.target {
            SequenceTarget::PreallocList { list, len, index } => {
                if index < len {
                    list.del_slice(index, len)?;
                }
                list.into_any()
            }
            SequenceTarget::GrowList(list) => list.into_any(),
            SequenceTarget::Tuple(items) => PyTuple::new(self.py, items)?.into_any(),
            SequenceTarget::TupleVariant { variant, items } => {
                let tuple = PyTuple::new(self.py, items)?.into_any();
                return wrap_variant_dict(self.py, variant, tuple);
            }
            SequenceTarget::Bytes(items) => {
                let bytes: Vec<u8> = items
                    .iter()
                    .map(|item| item.extract::<u8>())
                    .collect::<PyResult<_>>()?;
                PyBytes::new(self.py, &bytes).into_any()
            }
        })
    }
}

impl<'py> ser::SerializeSeq for Items<'_, 'py> {
    type Ok = Bound<'py, PyAny>;
    type Error = Error;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<()> {
        self.push(value)
    }

    fn end(self) -> Result<Self::Ok> {
        self.finish()
    }
}

impl<'py> ser::SerializeTuple for Items<'_, 'py> {
    type Ok = Bound<'py, PyAny>;
    type Error = Error;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<()> {
        self.push(value)
    }

    fn end(self) -> Result<Self::Ok> {
        self.finish()
    }
}

impl<'py> ser::SerializeTupleStruct for Items<'_, 'py> {
    type Ok = Bound<'py, PyAny>;
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<()> {
        self.push(value)
    }

    fn end(self) -> Result<Self::Ok> {
        self.finish()
    }
}

impl<'py> ser::SerializeTupleVariant for Items<'_, 'py> {
    type Ok = Bound<'py, PyAny>;
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<()> {
        self.push(value)
    }

    fn end(self) -> Result<Self::Ok> {
        self.finish()
    }
}

/// The entries of a string-keyed map.
pub(crate) struct Entries<'a, 'py> {
    py: Python<'py>,
    plan: &'a Plan,
    dict: Bound<'py, PyDict>,
    key: Option<Bound<'py, PyAny>>,
}

impl<'py> Entries<'_, 'py> {
    fn store_value(&mut self, value: Bound<'py, PyAny>) -> Result<()> {
        let key = self
            .key
            .take()
            .ok_or_else(|| custom("a map's value came before its key"))?;
        self.dict.set_item(key, value)?;
        Ok(())
    }
}

impl<'py> ser::SerializeMap for Entries<'_, 'py> {
    type Ok = Bound<'py, PyAny>;
    type Error = Error;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<()> {
        self.key = Some(to_python_inner(self.py, &Plan::Plain, key)?);
        Ok(())
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<()> {
        let serialized = to_python_inner(self.py, self.plan, value)?;
        self.store_value(serialized)
    }

    fn end(self) -> Result<Self::Ok> {
        Ok(self.dict.into_any())
    }
}

/// Tracks which fields of a model Serde wrote without allocating for models
/// with up to 64 fields.
pub(crate) enum WrittenFields {
    Bits(u64),
    Flags(Vec<bool>),
}

impl WrittenFields {
    fn new(count: usize) -> Self {
        if count <= 64 {
            Self::Bits(0)
        } else {
            Self::Flags(vec![false; count])
        }
    }

    fn mark(&mut self, index: usize) -> bool {
        match self {
            Self::Bits(bits) => {
                let bit = 1_u64 << index;
                let fresh = (*bits & bit) == 0;
                *bits |= bit;
                fresh
            }
            Self::Flags(flags) => {
                let fresh = !flags[index];
                flags[index] = true;
                fresh
            }
        }
    }

    fn is_set(&self, index: usize) -> bool {
        match self {
            Self::Bits(bits) => (*bits & (1_u64 << index)) != 0,
            Self::Flags(flags) => flags[index],
        }
    }
}

/// Non-generic target slot computed before serializing a struct field's value.
enum FieldSlot {
    Model(usize),
    Plain,
    Tagged,
    Duration,
}

/// The fields of a model, a plain dict/struct variant, a variant of a tagged
/// enum (whose first field's tag picks the model), or a duration.
pub(crate) enum Fields<'a, 'py> {
    Model {
        py: Python<'py>,
        model: &'a ModelPlan,
        dict: Bound<'py, PyDict>,
        written: WrittenFields,
        written_count: usize,
        /// The field after the last that Serde wrote, which is where the
        /// next is looked for first.
        next: usize,
    },
    Plain {
        py: Python<'py>,
        dict: Bound<'py, PyDict>,
        variant: Option<&'static str>,
    },
    Tagged {
        py: Python<'py>,
        tag: &'a str,
        variants: &'a HashMap<String, ModelPlan>,
    },
    Duration {
        py: Python<'py>,
        nanoseconds: u128,
    },
}

impl<'a, 'py> Fields<'a, 'py> {
    fn model(py: Python<'py>, model: &'a ModelPlan) -> Result<Self> {
        Ok(Self::Model {
            py,
            model,
            dict: model.blank_dict(py)?,
            written: WrittenFields::new(model.fields.len()),
            written_count: 0,
            next: 0,
        })
    }

    fn plain(py: Python<'py>, variant: Option<&'static str>) -> Self {
        Self::Plain {
            py,
            dict: PyDict::new(py),
            variant,
        }
    }

    fn tagged(py: Python<'py>, tag: &'a str, variants: &'a HashMap<String, ModelPlan>) -> Self {
        Self::Tagged { py, tag, variants }
    }

    fn duration(py: Python<'py>) -> Self {
        Self::Duration { py, nanoseconds: 0 }
    }

    fn prepare_field(&self, key: &'static str) -> Result<(Python<'py>, &'a Plan, FieldSlot)> {
        match self {
            Self::Model {
                py, model, next, ..
            } => {
                let index = model
                    .field(key, *next)
                    .ok_or_else(|| custom(format!("`{key}` is no field of its model")))?;
                Ok((*py, &model.fields[index].plan, FieldSlot::Model(index)))
            }
            Self::Plain { py, .. } => Ok((*py, &Plan::Plain, FieldSlot::Plain)),
            Self::Tagged { py, tag, .. } => {
                if key != *tag {
                    return Err(custom(format!(
                        "a tagged enum writes its tag `{tag}` before `{key}`"
                    )));
                }
                Ok((*py, &Plan::Plain, FieldSlot::Tagged))
            }
            Self::Duration { py, .. } => Ok((*py, &Plan::Plain, FieldSlot::Duration)),
        }
    }

    fn finish_field(
        &mut self,
        key: &'static str,
        slot: FieldSlot,
        serialized: Bound<'py, PyAny>,
    ) -> Result<()> {
        match (self, slot) {
            (
                Self::Model {
                    py,
                    model,
                    dict,
                    written,
                    written_count,
                    next,
                },
                FieldSlot::Model(index),
            ) => {
                dict.set_item(model.fields[index].attribute.bind(*py), serialized)?;
                if written.mark(index) {
                    *written_count += 1;
                }
                *next = index + 1;
                Ok(())
            }
            (Self::Plain { dict, .. }, FieldSlot::Plain) => {
                dict.set_item(key, serialized)?;
                Ok(())
            }
            (state @ Self::Tagged { .. }, FieldSlot::Tagged) => {
                let Self::Tagged { py, variants, .. } = *state else {
                    unreachable!("matched Self::Tagged above");
                };
                let tag_text = serialized
                    .cast::<PyString>()
                    .map_err(|_| custom("expected a string tag"))?
                    .to_cow()?;
                let variant = model(variants, &tag_text)?;
                let mut fields = Self::model(py, variant)?;
                let index = variant
                    .field(key, 0)
                    .ok_or_else(|| custom(format!("`{key}` is no field of its model")))?;
                if let Self::Model {
                    dict,
                    written,
                    written_count,
                    next,
                    ..
                } = &mut fields
                {
                    dict.set_item(variant.fields[index].attribute.bind(py), serialized)?;
                    if written.mark(index) {
                        *written_count += 1;
                    }
                    *next = index + 1;
                }
                *state = fields;
                Ok(())
            }
            (Self::Duration { nanoseconds, .. }, FieldSlot::Duration) => {
                let part: u128 = serialized
                    .extract()
                    .map_err(|_| custom("expected a duration integer"))?;
                match key {
                    "secs" => *nanoseconds += part * 1_000_000_000,
                    "nanos" => *nanoseconds += part,
                    _ => return Err(custom(format!("`{key}` is no part of a duration"))),
                }
                Ok(())
            }
            _ => unreachable!("prepare_field and finish_field match the same state"),
        }
    }

    fn field<T: ?Sized + Serialize>(&mut self, key: &'static str, value: &T) -> Result<()> {
        let (py, plan, slot) = self.prepare_field(key)?;
        let serialized = to_python_inner(py, plan, value)?;
        self.finish_field(key, slot, serialized)
    }

    fn finish(self) -> Result<Bound<'py, PyAny>> {
        match self {
            Self::Model {
                py,
                model,
                dict,
                written,
                written_count,
                ..
            } => Ok(model.finish(py, dict, written_count, |index| written.is_set(index))?),
            Self::Plain { py, dict, variant } => match variant {
                Some(variant) => wrap_variant_dict(py, variant, dict.into_any()),
                None => Ok(dict.into_any()),
            },
            Self::Tagged { .. } => Err(custom("a tagged enum wrote no tag")),
            Self::Duration { py, nanoseconds } => Ok(nanoseconds.into_bound_py_any(py)?),
        }
    }
}

impl<'py> ser::SerializeStruct for Fields<'_, 'py> {
    type Ok = Bound<'py, PyAny>;
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<()> {
        self.field(key, value)
    }

    fn end(self) -> Result<Self::Ok> {
        self.finish()
    }
}

impl<'py> ser::SerializeStructVariant for Fields<'_, 'py> {
    type Ok = Bound<'py, PyAny>;
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<()> {
        self.field(key, value)
    }

    fn end(self) -> Result<Self::Ok> {
        self.finish()
    }
}
