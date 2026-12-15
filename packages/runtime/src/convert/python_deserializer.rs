//! A Serde deserializer that reads Python values directly into Rust.
//!
//! In native mode, it reads a value by its [`Plan`]: a model instance of its
//! generated class from its fields, a `datetime` and a `date` from theirs, and
//! a duration from its nanoseconds, with no dump through Pydantic, since the
//! instance was validated when it was made. Anything else, such as a dictionary
//! passed for a model, returns [`Error::Revalidate`] so the generated code
//! calls again with Pydantic's dump.
//!
//! In plain mode (used for plain arguments, `Dumped` payloads, and standalone
//! extensions), it reads Python primitives, lists, tuples, sequences, sets,
//! dicts, mappings, and dataclasses directly, reporting `TypeError` and
//! `ValueError` for invalid inputs.

use std::fmt::{self, Display};

use pyo3::exceptions::{PyKeyError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::iter::BoundDictIterator;
use pyo3::types::{
    PyBool, PyBytes, PyDict, PyFloat, PyFrozenSet, PyInt, PyIterator, PyList, PyMapping,
    PySequence, PySet, PyString, PyTuple,
};
use pyo3::{ffi, intern};
use serde::de::{self, DeserializeOwned, DeserializeSeed, Unexpected, Visitor};

use super::python_plan::{ExternalForm, ExternalVariant, ModelPlan, NamedPlan, Plan};
use super::python_time;
use super::short_text::ShortText;

/// How deep nested containers and models may go before stopping, preventing
/// native stack overflow on cyclic or deeply nested Python inputs.
const MAX_DEPTH: usize = 128;

/// Read `value` by `plan` in native mode.
///
/// # Errors
///
/// Returns [`Error::Revalidate`] when the value is not one that the plan reads
/// as it is, or [`Error::Python`] when Python code raises an exception.
pub(crate) fn from_python<T: DeserializeOwned>(
    value: &Bound<'_, PyAny>,
    plan: &Plan,
) -> Result<T, Error> {
    T::deserialize(Reader {
        source: ReaderSource::Native(value.clone(), plan),
        depth: 0,
    })
}

/// Read a plain Python value (a scalar, container, dumped payload, or
/// standalone argument) directly into Rust.
///
/// # Errors
///
/// Returns `TypeError` when `value` has the wrong type, `ValueError` when the
/// value is invalid for `T`, or any exception raised while reading it.
pub(crate) fn from_plain<T: DeserializeOwned>(value: &Bound<'_, PyAny>) -> PyResult<T> {
    T::deserialize(Reader {
        source: ReaderSource::Plain(value.clone()),
        depth: 0,
    })
    .map_err(into_plain_error)
}

#[cold]
#[inline(never)]
fn into_plain_error(error: Error) -> PyErr {
    match error {
        Error::Python(error) => error,
        Error::Revalidate => PyValueError::new_err("invalid value"),
    }
}

/// Why a value could not be read: either a cheap fallback signal in native
/// mode, or a concrete Python exception.
#[derive(Debug)]
pub(crate) enum Error {
    Revalidate,
    Python(PyErr),
}

impl Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Revalidate => formatter.write_str("the argument needs Pydantic's dump"),
            Self::Python(error) => Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for Error {}

impl de::Error for Error {
    fn custom<T: Display>(message: T) -> Self {
        Self::Python(PyValueError::new_err(message.to_string()))
    }
}

impl From<PyErr> for Error {
    fn from(error: PyErr) -> Self {
        Self::Python(error)
    }
}

/// Error handling style for shared plain/native helpers.
#[derive(Clone, Copy)]
enum ErrorStyle {
    Plain,
    Revalidate,
}

fn next_depth(depth: usize, style: ErrorStyle) -> Result<usize, Error> {
    if depth < MAX_DEPTH {
        Ok(depth + 1)
    } else {
        Err(depth_error(style))
    }
}

#[cold]
#[inline(never)]
fn depth_error(style: ErrorStyle) -> Error {
    match style {
        ErrorStyle::Plain => Error::Python(PyValueError::new_err(format!(
            "must nest at most {MAX_DEPTH} levels deep"
        ))),
        ErrorStyle::Revalidate => Error::Revalidate,
    }
}

#[cold]
#[inline(never)]
fn unsupported_type(obj: &Bound<'_, PyAny>) -> Error {
    let name = obj
        .get_type()
        .qualname()
        .map_or_else(|_| "unknown".to_owned(), |name| name.to_string());
    Error::Python(PyTypeError::new_err(format!("unsupported type {name}")))
}

/// Source value carried by [`Reader`]. Keeping field names and duration fields
/// inside the same deserializer avoids monomorphizing Serde visitors over
/// multiple `Deserializer` types per struct field.
enum ReaderSource<'a, 'py> {
    /// Plain Python value, reporting `TypeError`/`ValueError` on mismatch.
    Plain(Bound<'py, PyAny>),
    /// Validated host object guided by a [`Plan`], signaling `Revalidate` on
    /// mismatch without allocating Python exceptions.
    Native(Bound<'py, PyAny>, &'a Plan),
    /// Fields of an externally tagged struct variant's generated model class.
    Fields(Bound<'py, PyAny>, &'a ModelPlan),
    /// Wire field or variant name, avoiding any Python refcount traffic.
    StaticStr(&'a str),
    /// Numeric duration field (`secs` or `nanos`) without allocating a `PyInt`.
    U64(u64),
}

/// Reads one Python or synthesized wire value.
struct Reader<'a, 'py> {
    source: ReaderSource<'a, 'py>,
    depth: usize,
}

/// Pre-dispatched value for [`Reader::deserialize_any`], keeping Python type
/// checks and plan matching non-generic.
enum AnyValue<'a, 'py> {
    Unit,
    Bool(bool),
    U64(u64),
    I64(i64),
    U128(u128),
    I128(i128),
    F64(f64),
    PyStr(Bound<'py, PyString>),
    ShortStr(ShortText),
    StaticStr(&'a str),
    Bytes(Bound<'py, PyBytes>),
    None,
    Some(Reader<'a, 'py>),
    Seq(Items<'a, 'py>),
    Map(PythonMap<'a, 'py>),
}

/// Pre-dispatched string source for [`Reader::deserialize_str`].
enum StrValue<'a, 'py> {
    Py(Bound<'py, PyString>),
    Short(ShortText),
    Static(&'a str),
}

/// Pre-dispatched sequence or bytes source for [`Reader::deserialize_seq`].
enum SeqValue<'a, 'py> {
    Items(Items<'a, 'py>),
    Bytes(Bound<'py, PyBytes>),
}

impl<'a, 'py> Reader<'a, 'py> {
    #[inline(never)]
    fn prepare_any(self) -> Result<AnyValue<'a, 'py>, Error> {
        match self.source {
            ReaderSource::StaticStr(text) => Ok(AnyValue::StaticStr(text)),
            ReaderSource::U64(value) => Ok(AnyValue::U64(value)),
            ReaderSource::Plain(value) => prepare_any_plain(value, self.depth, ErrorStyle::Plain),
            ReaderSource::Fields(value, model) => Ok(AnyValue::Map(PythonMap::Fields(Fields::of(
                &value, model, self.depth,
            )?))),
            ReaderSource::Native(value, Plan::Plain) => {
                prepare_any_plain(value, self.depth, ErrorStyle::Revalidate)
            }
            ReaderSource::Native(value, Plan::DateTime) => Ok(AnyValue::ShortStr(
                python_time::date_time_text(&value)?.ok_or(Error::Revalidate)?,
            )),
            ReaderSource::Native(value, Plan::Date) => Ok(AnyValue::ShortStr(
                python_time::date_text(&value)?.ok_or(Error::Revalidate)?,
            )),
            ReaderSource::Native(value, Plan::Duration) => {
                Ok(AnyValue::Map(PythonMap::Duration(DurationMap::of(&value)?)))
            }
            ReaderSource::Native(value, Plan::Bytes) => Ok(AnyValue::Bytes(
                value
                    .cast_into::<PyBytes>()
                    .map_err(|_| Error::Revalidate)?,
            )),
            ReaderSource::Native(value, Plan::Option(item)) => {
                if value.is_none() {
                    Ok(AnyValue::None)
                } else {
                    Ok(AnyValue::Some(Reader {
                        source: ReaderSource::Native(value, item),
                        depth: self.depth,
                    }))
                }
            }
            ReaderSource::Native(value, Plan::List(item)) => {
                let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                Ok(AnyValue::Seq(Items::native(
                    value,
                    ItemMode::NativeSame(item),
                    depth,
                )?))
            }
            ReaderSource::Native(value, Plan::Tuple(plans)) => {
                let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                Ok(AnyValue::Seq(Items::native_tuple(value, plans, depth)?))
            }
            ReaderSource::Native(value, Plan::Map(plan)) => {
                let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                Ok(AnyValue::Map(PythonMap::Entries(Entries::native_dict(
                    value, plan, depth,
                )?)))
            }
            ReaderSource::Native(value, Plan::Named(named)) => {
                let py = value.py();
                match named.plan(py)? {
                    NamedPlan::Model(model) if model.is_exact(&value) => {
                        let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                        Ok(AnyValue::Map(PythonMap::Fields(Fields::of(
                            &value, model, depth,
                        )?)))
                    }
                    NamedPlan::Tagged { variants, .. } => {
                        let model = variants
                            .values()
                            .find(|model| model.is_exact(&value))
                            .ok_or(Error::Revalidate)?;
                        let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                        Ok(AnyValue::Map(PythonMap::Fields(Fields::of(
                            &value, model, depth,
                        )?)))
                    }
                    NamedPlan::External(variants) => {
                        let (wire_name, variant) = variants
                            .iter()
                            .find(|(_, variant)| variant.model.is_exact(&value))
                            .ok_or(Error::Revalidate)?;
                        match variant.form {
                            ExternalForm::Unit => Ok(AnyValue::StaticStr(wire_name.as_str())),
                            ExternalForm::Value => {
                                let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                                let (payload, plan) =
                                    external_value_payload(&value, &variant.model)?;
                                Ok(AnyValue::Map(PythonMap::Single(SingleEntry::new(
                                    wire_name.as_str(),
                                    payload,
                                    SingleMode::Value(plan),
                                    depth,
                                ))))
                            }
                            ExternalForm::Fields => {
                                let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                                Ok(AnyValue::Map(PythonMap::Single(SingleEntry::new(
                                    wire_name.as_str(),
                                    value,
                                    SingleMode::Fields(&variant.model),
                                    depth,
                                ))))
                            }
                        }
                    }
                    // A member of a string enum is its text.
                    NamedPlan::StringEnum(_) if value.is_instance_of::<PyString>() => {
                        let text = value
                            .cast_into::<PyString>()
                            .map_err(|_| Error::Revalidate)?;
                        Ok(AnyValue::PyStr(text))
                    }
                    _ => Err(Error::Revalidate),
                }
            }
        }
    }

    #[inline(never)]
    fn extract_char(self) -> Result<char, Error> {
        let (value, style) = match self.source {
            ReaderSource::Plain(value) => (value, ErrorStyle::Plain),
            ReaderSource::Native(value, Plan::Plain) => (value, ErrorStyle::Revalidate),
            _ => return Err(Error::Revalidate),
        };
        let text = match style {
            ErrorStyle::Plain => value.cast::<PyString>().map_err(PyErr::from)?.to_cow()?,
            ErrorStyle::Revalidate => value
                .cast::<PyString>()
                .map_err(|_| Error::Revalidate)?
                .to_cow()?,
        };
        let mut chars = text.chars();
        match (chars.next(), chars.next()) {
            (Some(character), None) => Ok(character),
            _ => match style {
                ErrorStyle::Plain => Err(Error::Python(PyValueError::new_err(
                    "expected a str of length 1 for char",
                ))),
                ErrorStyle::Revalidate => Err(Error::Revalidate),
            },
        }
    }

    fn prepare_str(self) -> Result<StrValue<'a, 'py>, Error> {
        match self.source {
            ReaderSource::StaticStr(text) => Ok(StrValue::Static(text)),
            ReaderSource::Plain(value) => Ok(StrValue::Py(
                value.cast_into::<PyString>().map_err(PyErr::from)?,
            )),
            ReaderSource::Native(value, Plan::Plain) => Ok(StrValue::Py(
                value
                    .cast_into::<PyString>()
                    .map_err(|_| Error::Revalidate)?,
            )),
            ReaderSource::Native(value, Plan::DateTime) => Ok(StrValue::Short(
                python_time::date_time_text(&value)?.ok_or(Error::Revalidate)?,
            )),
            ReaderSource::Native(value, Plan::Date) => Ok(StrValue::Short(
                python_time::date_text(&value)?.ok_or(Error::Revalidate)?,
            )),
            ReaderSource::Native(value, Plan::Named(named)) => {
                let py = value.py();
                match named.plan(py)? {
                    NamedPlan::StringEnum(_) if value.is_instance_of::<PyString>() => {
                        Ok(StrValue::Py(
                            value
                                .cast_into::<PyString>()
                                .map_err(|_| Error::Revalidate)?,
                        ))
                    }
                    _ => Err(Error::Revalidate),
                }
            }
            _ => Err(Error::Revalidate),
        }
    }

    #[inline(never)]
    fn prepare_bytes(self) -> Result<Bound<'py, PyBytes>, Error> {
        match self.source {
            ReaderSource::Plain(value) => value
                .cast_into::<PyBytes>()
                .map_err(|e| PyErr::from(e).into()),
            ReaderSource::Native(value, Plan::Plain | Plan::Bytes) => {
                value.cast_into::<PyBytes>().map_err(|_| Error::Revalidate)
            }
            _ => Err(Error::Revalidate),
        }
    }

    #[inline(never)]
    fn expect_unit(self) -> Result<(), Error> {
        match self.source {
            ReaderSource::Plain(value) if value.is_none() => Ok(()),
            ReaderSource::Native(value, Plan::Plain) if value.is_none() => Ok(()),
            ReaderSource::Plain(_) => Err(Error::Python(PyValueError::new_err("expected None"))),
            _ => Err(Error::Revalidate),
        }
    }

    fn prepare_seq(self, expected_len: Option<usize>) -> Result<SeqValue<'a, 'py>, Error> {
        match self.source {
            ReaderSource::Plain(value) => {
                let depth = next_depth(self.depth, ErrorStyle::Plain)?;
                Ok(SeqValue::Items(Items::plain(value, expected_len, depth)?))
            }
            ReaderSource::Native(value, Plan::Plain) => {
                let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                Ok(SeqValue::Items(Items::native(
                    value,
                    ItemMode::NativeSame(&Plan::Plain),
                    depth,
                )?))
            }
            ReaderSource::Native(value, Plan::List(item)) => {
                let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                Ok(SeqValue::Items(Items::native(
                    value,
                    ItemMode::NativeSame(item),
                    depth,
                )?))
            }
            ReaderSource::Native(value, Plan::Tuple(plans)) => {
                let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                Ok(SeqValue::Items(Items::native_tuple(value, plans, depth)?))
            }
            ReaderSource::Native(value, Plan::Bytes) => Ok(SeqValue::Bytes(
                value
                    .cast_into::<PyBytes>()
                    .map_err(|_| Error::Revalidate)?,
            )),
            _ => Err(Error::Revalidate),
        }
    }

    #[inline(never)]
    fn prepare_map(self) -> Result<PythonMap<'a, 'py>, Error> {
        match self.source {
            ReaderSource::Plain(value) => {
                let depth = next_depth(self.depth, ErrorStyle::Plain)?;
                Ok(PythonMap::Entries(Entries::plain(value, depth)?))
            }
            ReaderSource::Native(value, Plan::Plain) => {
                let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                Ok(PythonMap::Entries(Entries::native_dict(
                    value,
                    &Plan::Plain,
                    depth,
                )?))
            }
            ReaderSource::Native(value, Plan::Map(plan)) => {
                let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                Ok(PythonMap::Entries(Entries::native_dict(
                    value, plan, depth,
                )?))
            }
            _ => Err(Error::Revalidate),
        }
    }

    fn prepare_struct(self) -> Result<PythonMap<'a, 'py>, Error> {
        match self.source {
            ReaderSource::Plain(value) => {
                let depth = next_depth(self.depth, ErrorStyle::Plain)?;
                Ok(PythonMap::Entries(Entries::plain(value, depth)?))
            }
            ReaderSource::Fields(value, model) => {
                Ok(PythonMap::Fields(Fields::of(&value, model, self.depth)?))
            }
            ReaderSource::Native(value, Plan::Duration) => {
                Ok(PythonMap::Duration(DurationMap::of(&value)?))
            }
            ReaderSource::Native(value, Plan::Named(named)) => {
                let py = value.py();
                match named.plan(py)? {
                    NamedPlan::Model(model) if model.is_exact(&value) => {
                        let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                        Ok(PythonMap::Fields(Fields::of(&value, model, depth)?))
                    }
                    NamedPlan::Tagged { variants, .. } => {
                        let model = variants
                            .values()
                            .find(|model| model.is_exact(&value))
                            .ok_or(Error::Revalidate)?;
                        let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                        Ok(PythonMap::Fields(Fields::of(&value, model, depth)?))
                    }
                    _ => Err(Error::Revalidate),
                }
            }
            _ => Err(Error::Revalidate),
        }
    }

    #[inline(never)]
    fn prepare_enum(self) -> Result<EnumAccess<'a, 'py>, Error> {
        match self.source {
            ReaderSource::Plain(value) => {
                let depth = next_depth(self.depth, ErrorStyle::Plain)?;
                plain_enum_access(value, depth)
            }
            ReaderSource::Native(value, Plan::Named(named)) => {
                let py = value.py();
                match named.plan(py)? {
                    NamedPlan::StringEnum(_) if value.is_instance_of::<PyString>() => {
                        let text = value
                            .cast_into::<PyString>()
                            .map_err(|_| Error::Revalidate)?;
                        Ok(EnumAccess::Unit(text))
                    }
                    NamedPlan::External(external) => {
                        let (wire_name, variant) = external
                            .iter()
                            .find(|(_, variant)| variant.model.is_exact(&value))
                            .ok_or(Error::Revalidate)?;
                        let depth = next_depth(self.depth, ErrorStyle::Revalidate)?;
                        Ok(EnumAccess::External {
                            wire_name: wire_name.as_str(),
                            variant,
                            value,
                            depth,
                        })
                    }
                    _ => Err(Error::Revalidate),
                }
            }
            _ => Err(Error::Revalidate),
        }
    }

    #[inline(never)]
    fn prepare_py_identifier(self) -> Result<Bound<'py, PyString>, Error> {
        match self.source {
            ReaderSource::Plain(value) => value
                .cast_into::<PyString>()
                .map_err(|_| Error::Python(PyTypeError::new_err("dict keys must have type str"))),
            ReaderSource::Native(value, Plan::Plain) => {
                value.cast_into::<PyString>().map_err(|_| Error::Revalidate)
            }
            _ => Err(Error::Revalidate),
        }
    }
}

fn prepare_any_plain<'a, 'py>(
    value: Bound<'py, PyAny>,
    depth: usize,
    style: ErrorStyle,
) -> Result<AnyValue<'a, 'py>, Error> {
    if value.is_none() {
        return Ok(AnyValue::Unit);
    }
    if let Ok(boolean) = value.cast::<PyBool>() {
        return Ok(AnyValue::Bool(boolean.is_true()));
    }
    if let Ok(int) = value.cast::<PyInt>() {
        return if let Ok(number) = int.extract::<u64>() {
            Ok(AnyValue::U64(number))
        } else if let Ok(number) = int.extract::<i64>() {
            Ok(AnyValue::I64(number))
        } else if let Ok(number) = int.extract::<u128>() {
            Ok(AnyValue::U128(number))
        } else {
            Ok(AnyValue::I128(int.extract()?))
        };
    }
    if value.is_instance_of::<PyList>() || value.is_instance_of::<PyTuple>() {
        let depth = next_depth(depth, style)?;
        let items = match style {
            ErrorStyle::Plain => Items::plain(value, None, depth)?,
            ErrorStyle::Revalidate => {
                Items::native(value, ItemMode::NativeSame(&Plan::Plain), depth)?
            }
        };
        return Ok(AnyValue::Seq(items));
    }
    let value = match value.cast_into::<PyDict>() {
        Ok(dict) => {
            let depth = next_depth(depth, style)?;
            let value_plan = match style {
                ErrorStyle::Plain => None,
                ErrorStyle::Revalidate => Some(&Plan::Plain),
            };
            return Ok(AnyValue::Map(PythonMap::Entries(Entries::from_dict(
                dict, value_plan, depth,
            ))));
        }
        Err(error) => error.into_inner(),
    };
    let value = match value.cast_into::<PyString>() {
        Ok(text) => return Ok(AnyValue::PyStr(text)),
        Err(error) => error.into_inner(),
    };
    let value = match value.cast_into::<PyBytes>() {
        Ok(bytes) => return Ok(AnyValue::Bytes(bytes)),
        Err(error) => error.into_inner(),
    };
    if let Ok(float) = value.cast::<PyFloat>() {
        return Ok(AnyValue::F64(float.value()));
    }
    if matches!(style, ErrorStyle::Revalidate) {
        return Err(Error::Revalidate);
    }
    if value.is_instance_of::<PySet>()
        || value.is_instance_of::<PyFrozenSet>()
        || value.cast::<PySequence>().is_ok()
    {
        let depth = next_depth(depth, style)?;
        return Ok(AnyValue::Seq(Items::plain(value, None, depth)?));
    }
    if value.cast::<PyMapping>().is_ok()
        || value
            .getattr_opt(intern!(value.py(), "__dataclass_fields__"))
            .ok()
            .flatten()
            .is_some()
    {
        let depth = next_depth(depth, style)?;
        return Ok(AnyValue::Map(PythonMap::Entries(Entries::plain(
            value, depth,
        )?)));
    }
    Err(unsupported_type(&value))
}

/// Read a scalar primitive directly via `PyAny::extract`, rejecting non-plain
/// plans without instantiating `deserialize_any`.
macro_rules! plain_scalar {
    ($($method:ident => $visit:ident;)+) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
                match self.source {
                    ReaderSource::Plain(value) | ReaderSource::Native(value, Plan::Plain) => {
                        visitor.$visit(value.extract()?)
                    }
                    _ => Err(Error::Revalidate),
                }
            }
        )+
    };
}

impl<'de> de::Deserializer<'de> for Reader<'_, '_> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.prepare_any()? {
            AnyValue::Unit => visitor.visit_unit(),
            AnyValue::Bool(value) => visitor.visit_bool(value),
            AnyValue::U64(value) => visitor.visit_u64(value),
            AnyValue::I64(value) => visitor.visit_i64(value),
            AnyValue::U128(value) => visitor.visit_u128(value),
            AnyValue::I128(value) => visitor.visit_i128(value),
            AnyValue::F64(value) => visitor.visit_f64(value),
            AnyValue::PyStr(text) => visitor.visit_str(&text.to_cow()?),
            AnyValue::ShortStr(text) => visitor.visit_str(text.as_str()),
            AnyValue::StaticStr(text) => visitor.visit_str(text),
            AnyValue::Bytes(bytes) => visitor.visit_bytes(bytes.as_bytes()),
            AnyValue::None => visitor.visit_none(),
            AnyValue::Some(reader) => visitor.visit_some(reader),
            AnyValue::Seq(items) => visitor.visit_seq(items),
            AnyValue::Map(map) => visitor.visit_map(map),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.source {
            ReaderSource::Plain(ref value) | ReaderSource::Native(ref value, Plan::Plain)
                if value.is_none() =>
            {
                visitor.visit_none()
            }
            ReaderSource::Native(value, Plan::Option(item)) => {
                if value.is_none() {
                    visitor.visit_none()
                } else {
                    visitor.visit_some(Reader {
                        source: ReaderSource::Native(value, item),
                        depth: self.depth,
                    })
                }
            }
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.source {
            ReaderSource::Plain(value) => visitor.visit_bool(value.is_truthy()?),
            ReaderSource::Native(value, Plan::Plain) => match value.cast::<PyBool>() {
                Ok(value) => visitor.visit_bool(value.is_true()),
                Err(_) => Err(Error::Revalidate),
            },
            _ => Err(Error::Revalidate),
        }
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_char(self.extract_char()?)
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.prepare_str()? {
            StrValue::Py(text) => visitor.visit_str(&text.to_cow()?),
            StrValue::Short(text) => visitor.visit_str(text.as_str()),
            StrValue::Static(text) => visitor.visit_str(text),
        }
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        let bytes = self.prepare_bytes()?;
        visitor.visit_bytes(bytes.as_bytes())
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.expect_unit()?;
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.prepare_seq(None)? {
            SeqValue::Items(items) => visitor.visit_seq(items),
            SeqValue::Bytes(bytes) => visitor.visit_bytes(bytes.as_bytes()),
        }
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        length: usize,
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self.prepare_seq(Some(length))? {
            SeqValue::Items(items) => visitor.visit_seq(items),
            SeqValue::Bytes(bytes) => visitor.visit_bytes(bytes.as_bytes()),
        }
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        length: usize,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_tuple(length, visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_map(self.prepare_map()?)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_map(self.prepare_struct()?)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_enum(self.prepare_enum()?)
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if let ReaderSource::StaticStr(text) = self.source {
            return visitor.visit_str(text);
        }
        let text = self.prepare_py_identifier()?;
        visitor.visit_str(&text.to_cow()?)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_unit()
    }

    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.source {
            ReaderSource::U64(value) => {
                visitor.visit_u32(u32::try_from(value).map_err(|_| Error::Revalidate)?)
            }
            ReaderSource::Plain(value) | ReaderSource::Native(value, Plan::Plain) => {
                visitor.visit_u32(value.extract()?)
            }
            _ => Err(Error::Revalidate),
        }
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.source {
            ReaderSource::U64(value) => visitor.visit_u64(value),
            ReaderSource::Plain(value) | ReaderSource::Native(value, Plan::Plain) => {
                visitor.visit_u64(value.extract()?)
            }
            _ => Err(Error::Revalidate),
        }
    }

    plain_scalar! {
        deserialize_i8 => visit_i8;
        deserialize_i16 => visit_i16;
        deserialize_i32 => visit_i32;
        deserialize_i64 => visit_i64;
        deserialize_i128 => visit_i128;
        deserialize_u8 => visit_u8;
        deserialize_u16 => visit_u16;
        deserialize_u128 => visit_u128;
        deserialize_f32 => visit_f32;
        deserialize_f64 => visit_f64;
    }
}

/// Single `MapAccess` type across structs, maps, durations, and tagged unions,
/// keeping one `Visitor::visit_map` monomorphization and one `seed.deserialize`
/// site per key and field.
enum PythonMap<'a, 'py> {
    Fields(Fields<'a, 'py>),
    Entries(Entries<'a, 'py>),
    Duration(DurationMap),
    Single(SingleEntry<'a, 'py>),
}

impl<'a, 'py> PythonMap<'a, 'py> {
    #[inline]
    fn next_key_reader(&mut self) -> Result<Option<Reader<'a, 'py>>, Error> {
        match self {
            Self::Fields(fields) => Ok(fields.next_field_name()?.map(|name| Reader {
                source: ReaderSource::StaticStr(name),
                depth: fields.depth,
            })),
            Self::Entries(entries) => entries.next_key_reader(),
            Self::Duration(duration) => Ok(duration.next_key().map(|name| Reader {
                source: ReaderSource::StaticStr(name),
                depth: 0,
            })),
            Self::Single(single) => Ok(single.next_key().map(|name| Reader {
                source: ReaderSource::StaticStr(name),
                depth: 0,
            })),
        }
    }

    #[inline]
    fn next_value_reader(&mut self) -> Result<Reader<'a, 'py>, Error> {
        match self {
            Self::Fields(fields) => fields.next_value_reader(),
            Self::Entries(entries) => entries.next_value_reader(),
            Self::Duration(duration) => Ok(Reader {
                source: ReaderSource::U64(duration.next_value()?),
                depth: 0,
            }),
            Self::Single(single) => single.next_value_reader(),
        }
    }
}

impl<'de> de::MapAccess<'de> for PythonMap<'_, '_> {
    type Error = Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        let Some(reader) = self.next_key_reader()? else {
            return Ok(None);
        };
        seed.deserialize(reader).map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Error> {
        seed.deserialize(self.next_value_reader()?)
    }

    fn size_hint(&self) -> Option<usize> {
        match self {
            Self::Entries(entries) => Some(entries.source.remaining()),
            _ => None,
        }
    }
}

/// Two-entry `{"secs", "nanos"}` map for `Duration` without a lifetime parameter.
struct DurationMap {
    entries: [(&'static str, u64); 2],
    index: usize,
    pending: Option<u64>,
}

impl DurationMap {
    fn of(value: &Bound<'_, PyAny>) -> Result<Self, Error> {
        // Pydantic reads a duration strictly, so it refuses a bool.
        if value.is_instance_of::<PyBool>() {
            return Err(Error::Revalidate);
        }
        let nanoseconds: u128 = value.extract()?;
        let seconds = u64::try_from(nanoseconds / 1_000_000_000).map_err(|_| Error::Revalidate)?;
        let nanos = u32::try_from(nanoseconds % 1_000_000_000).map_err(|_| Error::Revalidate)?;
        Ok(Self {
            entries: [("secs", seconds), ("nanos", u64::from(nanos))],
            index: 0,
            pending: None,
        })
    }

    fn next_key(&mut self) -> Option<&'static str> {
        let &(key, value) = self.entries.get(self.index)?;
        self.index += 1;
        self.pending = Some(value);
        Some(key)
    }

    fn next_value(&mut self) -> Result<u64, Error> {
        self.pending.take().ok_or(Error::Revalidate)
    }
}

/// Direct index or iterator access over a Python sequence without collecting
/// items into an intermediate Rust `Vec`.
enum SeqItems<'py> {
    List {
        list: Bound<'py, PyList>,
        len: usize,
    },
    Tuple {
        tuple: Bound<'py, PyTuple>,
        len: usize,
    },
    Sequence {
        sequence: Bound<'py, PySequence>,
        len: usize,
    },
    Iter(Bound<'py, PyIterator>),
}

impl<'py> SeqItems<'py> {
    fn native(value: Bound<'py, PyAny>) -> Result<Self, Error> {
        if value.is_exact_instance_of::<PyList>() {
            let list = value.cast_into::<PyList>().map_err(|_| Error::Revalidate)?;
            let len = list.len();
            return Ok(Self::List { list, len });
        }
        if value.is_exact_instance_of::<PyTuple>() {
            let tuple = value
                .cast_into::<PyTuple>()
                .map_err(|_| Error::Revalidate)?;
            let len = tuple.len();
            return Ok(Self::Tuple { tuple, len });
        }
        // Subclasses of `list` or `tuple` may override `__len__`, so query
        // length through Python to preserve exceptions such as interrupts.
        let value = match value.cast_into::<PyList>() {
            Ok(list) => {
                let len = list.as_any().len()?;
                return Ok(Self::List { list, len });
            }
            Err(error) => error.into_inner(),
        };
        if let Ok(tuple) = value.cast_into::<PyTuple>() {
            let len = tuple.as_any().len()?;
            return Ok(Self::Tuple { tuple, len });
        }
        Err(Error::Revalidate)
    }

    fn plain(value: Bound<'py, PyAny>, expected_len: Option<usize>) -> Result<Self, Error> {
        if value.is_exact_instance_of::<PyList>() {
            let list = value.cast_into::<PyList>().map_err(PyErr::from)?;
            let len = list.len();
            check_sequence_len(expected_len, len)?;
            return Ok(Self::List { list, len });
        }
        if value.is_exact_instance_of::<PyTuple>() {
            let tuple = value.cast_into::<PyTuple>().map_err(PyErr::from)?;
            let len = tuple.len();
            check_sequence_len(expected_len, len)?;
            return Ok(Self::Tuple { tuple, len });
        }
        let value = match value.cast_into::<PySequence>() {
            Ok(sequence) => {
                let len = sequence.as_any().len()?;
                check_sequence_len(expected_len, len)?;
                return Ok(Self::Sequence { sequence, len });
            }
            Err(error) => {
                if expected_len.is_some() {
                    return Err(PyErr::from(error).into());
                }
                error.into_inner()
            }
        };
        if value.is_instance_of::<PySet>() || value.is_instance_of::<PyFrozenSet>() {
            return Ok(Self::Iter(PyIterator::from_object(&value)?));
        }
        let error = value
            .cast::<PySequence>()
            .expect_err("non-sequence already failed cast_into");
        Err(PyErr::from(error).into())
    }

    fn len(&self) -> Option<usize> {
        match self {
            Self::List { len, .. } | Self::Tuple { len, .. } | Self::Sequence { len, .. } => {
                Some(*len)
            }
            Self::Iter(_) => None,
        }
    }

    #[inline]
    fn next_item(&mut self, index: &mut usize) -> Result<Option<Bound<'py, PyAny>>, Error> {
        if let Self::List { list, len } = self {
            if *index >= *len {
                return Ok(None);
            }
            let py = list.py();
            let slot =
                ffi::Py_ssize_t::try_from(*index).expect("list index fits within PyList length");
            // SAFETY: `list` is a live `PyList` under the GIL; `PyList_GetItem`
            // returns a borrowed reference or null with an exception set.
            let pointer = unsafe { ffi::PyList_GetItem(list.as_ptr(), slot) };
            if pointer.is_null() {
                return Err(PyErr::fetch(py).into());
            }
            // SAFETY: `pointer` is a valid borrowed reference under the GIL.
            let item = unsafe { Bound::from_borrowed_ptr(py, pointer) };
            *index += 1;
            return Ok(Some(item));
        }
        self.next_item_other(index)
    }

    fn next_item_other(&mut self, index: &mut usize) -> Result<Option<Bound<'py, PyAny>>, Error> {
        match self {
            Self::List { .. } => unreachable!("List handled in next_item"),
            Self::Tuple { tuple, len } => {
                if *index >= *len {
                    return Ok(None);
                }
                let py = tuple.py();
                let slot = ffi::Py_ssize_t::try_from(*index)
                    .expect("tuple index fits within PyTuple length");
                // SAFETY: `tuple` is a live `PyTuple` under the GIL;
                // `PyTuple_GetItem` returns a borrowed reference or null on error.
                let pointer = unsafe { ffi::PyTuple_GetItem(tuple.as_ptr(), slot) };
                if pointer.is_null() {
                    return Err(PyErr::fetch(py).into());
                }
                // SAFETY: `pointer` is a valid borrowed reference under the GIL.
                let item = unsafe { Bound::from_borrowed_ptr(py, pointer) };
                *index += 1;
                Ok(Some(item))
            }
            Self::Sequence { sequence, len } => {
                if *index >= *len {
                    return Ok(None);
                }
                let item = sequence.get_item(*index)?;
                *index += 1;
                Ok(Some(item))
            }
            Self::Iter(iter) => match iter.next() {
                Some(item) => Ok(Some(item?)),
                None => Ok(None),
            },
        }
    }
}

fn check_sequence_len(expected: Option<usize>, got: usize) -> Result<(), Error> {
    if let Some(expected) = expected
        && expected != got
    {
        return Err(Error::Python(PyValueError::new_err(format!(
            "expected sequence of length {expected}, got {got}"
        ))));
    }
    Ok(())
}

/// How each item of a sequence is deserialized.
enum ItemMode<'a> {
    Plain,
    NativeSame(&'a Plan),
    NativeEach(&'a [Plan]),
}

struct Items<'a, 'py> {
    items: SeqItems<'py>,
    mode: ItemMode<'a>,
    index: usize,
    depth: usize,
}

impl<'a, 'py> Items<'a, 'py> {
    fn plain(
        value: Bound<'py, PyAny>,
        expected_len: Option<usize>,
        depth: usize,
    ) -> Result<Self, Error> {
        Ok(Self {
            items: SeqItems::plain(value, expected_len)?,
            mode: ItemMode::Plain,
            index: 0,
            depth,
        })
    }

    fn native(value: Bound<'py, PyAny>, mode: ItemMode<'a>, depth: usize) -> Result<Self, Error> {
        Ok(Self {
            items: SeqItems::native(value)?,
            mode,
            index: 0,
            depth,
        })
    }

    fn native_tuple(
        value: Bound<'py, PyAny>,
        plans: &'a [Plan],
        depth: usize,
    ) -> Result<Self, Error> {
        let items = SeqItems::native(value)?;
        if items.len() != Some(plans.len()) {
            return Err(Error::Revalidate);
        }
        Ok(Self {
            items,
            mode: ItemMode::NativeEach(plans),
            index: 0,
            depth,
        })
    }

    #[inline]
    fn next_reader(&mut self) -> Result<Option<Reader<'a, 'py>>, Error> {
        let slot = self.index;
        let Some(value) = self.items.next_item(&mut self.index)? else {
            return Ok(None);
        };
        let source = match self.mode {
            ItemMode::Plain => ReaderSource::Plain(value),
            ItemMode::NativeSame(plan) => ReaderSource::Native(value, plan),
            ItemMode::NativeEach(plans) => ReaderSource::Native(value, &plans[slot]),
        };
        Ok(Some(Reader {
            source,
            depth: self.depth,
        }))
    }
}

impl<'de> de::SeqAccess<'de> for Items<'_, '_> {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        let Some(reader) = self.next_reader()? else {
            return Ok(None);
        };
        seed.deserialize(reader).map(Some)
    }

    fn size_hint(&self) -> Option<usize> {
        self.items.len().map(|len| len.saturating_sub(self.index))
    }
}

/// Key-value source backing [`Entries`], preferring zero-allocation `PyDict`
/// iteration and falling back to Python mappings or dataclasses in plain mode.
enum MapSource<'py> {
    Dict(BoundDictIterator<'py>),
    Mapping {
        keys: Bound<'py, PyList>,
        values: Bound<'py, PyList>,
        index: usize,
        len: usize,
    },
    Dataclass {
        fields: Bound<'py, PyList>,
        dict: Bound<'py, PyDict>,
        index: usize,
        len: usize,
    },
}

struct MapEntry<'py> {
    key: Bound<'py, PyAny>,
    value: Bound<'py, PyAny>,
}

impl<'py> MapSource<'py> {
    fn next_entry(&mut self) -> Result<Option<MapEntry<'py>>, Error> {
        match self {
            Self::Dict(iter) => Ok(iter.next().map(|(key, value)| MapEntry { key, value })),
            Self::Mapping {
                keys,
                values,
                index,
                len,
            } => {
                if *index >= *len {
                    return Ok(None);
                }
                let key = keys.get_item(*index)?;
                let value = values.get_item(*index)?;
                *index += 1;
                Ok(Some(MapEntry { key, value }))
            }
            Self::Dataclass {
                fields,
                dict,
                index,
                len,
            } => {
                if *index >= *len {
                    return Ok(None);
                }
                let key = fields.get_item(*index)?;
                let value = dict
                    .get_item(&key)?
                    .ok_or_else(|| PyKeyError::new_err(key.clone().unbind()))?;
                *index += 1;
                Ok(Some(MapEntry { key, value }))
            }
        }
    }

    fn remaining(&self) -> usize {
        match self {
            Self::Dict(iter) => iter.len(),
            Self::Mapping { index, len, .. } | Self::Dataclass { index, len, .. } => {
                len.saturating_sub(*index)
            }
        }
    }
}

struct Entries<'a, 'py> {
    source: MapSource<'py>,
    /// `None` for plain mode; `Some(plan)` for native mode.
    value_plan: Option<&'a Plan>,
    pending: Option<Bound<'py, PyAny>>,
    depth: usize,
}

impl<'a, 'py> Entries<'a, 'py> {
    fn from_dict(dict: Bound<'py, PyDict>, value_plan: Option<&'a Plan>, depth: usize) -> Self {
        Self {
            source: MapSource::Dict(dict.iter()),
            value_plan,
            pending: None,
            depth,
        }
    }

    fn native_dict(value: Bound<'py, PyAny>, plan: &'a Plan, depth: usize) -> Result<Self, Error> {
        let dict = value.cast_into::<PyDict>().map_err(|_| Error::Revalidate)?;
        Ok(Self::from_dict(dict, Some(plan), depth))
    }

    fn plain(value: Bound<'py, PyAny>, depth: usize) -> Result<Self, Error> {
        let value = match value.cast_into::<PyDict>() {
            Ok(dict) => return Ok(Self::from_dict(dict, None, depth)),
            Err(error) => error.into_inner(),
        };
        let py = value.py();
        if let Some(fields) = value
            .getattr_opt(intern!(py, "__dataclass_fields__"))
            .ok()
            .flatten()
        {
            let fields = fields.cast::<PyDict>().map_err(PyErr::from)?.keys();
            let dict = value
                .getattr(intern!(py, "__dict__"))?
                .cast_into::<PyDict>()
                .map_err(PyErr::from)?;
            let len = fields.len();
            return Ok(Self {
                source: MapSource::Dataclass {
                    fields,
                    dict,
                    index: 0,
                    len,
                },
                value_plan: None,
                pending: None,
                depth,
            });
        }
        let mapping = value.cast::<PyMapping>().map_err(PyErr::from)?;
        let keys = mapping.keys()?;
        let values = mapping.values()?;
        let len = mapping.len()?;
        Ok(Self {
            source: MapSource::Mapping {
                keys,
                values,
                index: 0,
                len,
            },
            value_plan: None,
            pending: None,
            depth,
        })
    }

    fn next_key_reader(&mut self) -> Result<Option<Reader<'a, 'py>>, Error> {
        let Some(entry) = self.source.next_entry()? else {
            return Ok(None);
        };
        self.pending = Some(entry.value);
        let source = match self.value_plan {
            None => ReaderSource::Plain(entry.key),
            Some(_) => ReaderSource::Native(entry.key, &Plan::Plain),
        };
        Ok(Some(Reader {
            source,
            depth: self.depth,
        }))
    }

    fn next_value_reader(&mut self) -> Result<Reader<'a, 'py>, Error> {
        let value = self.pending.take().ok_or(Error::Revalidate)?;
        let source = match self.value_plan {
            None => ReaderSource::Plain(value),
            Some(plan) => ReaderSource::Native(value, plan),
        };
        Ok(Reader {
            source,
            depth: self.depth,
        })
    }
}

/// The fields of a model instance, from its `__dict__`, under the names
/// that Serde reads.
struct Fields<'a, 'py> {
    dict: Bound<'py, PyDict>,
    model: &'a ModelPlan,
    index: usize,
    pending: Option<(Bound<'py, PyAny>, &'a Plan)>,
    depth: usize,
}

impl<'a, 'py> Fields<'a, 'py> {
    fn of(instance: &Bound<'py, PyAny>, model: &'a ModelPlan, depth: usize) -> Result<Self, Error> {
        let dict = model
            .instance_dict(instance)?
            .cast_into::<PyDict>()
            .map_err(|_| Error::Revalidate)?;
        Ok(Self {
            dict,
            model,
            index: 0,
            pending: None,
            depth,
        })
    }

    #[inline]
    fn next_field_name(&mut self) -> Result<Option<&'a str>, Error> {
        let py = self.dict.py();
        let dict_ptr = self.dict.as_ptr();
        while let Some(field) = self.model.fields.get(self.index) {
            self.index += 1;
            // SAFETY: `dict_ptr` is a live `PyDict` and `field.attribute` is a
            // live `PyString` under the GIL; `PyDict_GetItemWithError` returns
            // a borrowed pointer or null.
            let pointer =
                unsafe { ffi::PyDict_GetItemWithError(dict_ptr, field.attribute.as_ptr()) };
            if !pointer.is_null() {
                // SAFETY: `pointer` is a valid borrowed reference under the GIL.
                let value = unsafe { Bound::from_borrowed_ptr(py, pointer) };
                self.pending = Some((value, &field.plan));
                return Ok(Some(field.wire_name.as_str()));
            }
            if PyErr::occurred(py) {
                return Err(PyErr::fetch(py).into());
            }
        }
        Ok(None)
    }

    #[inline]
    fn next_value_reader(&mut self) -> Result<Reader<'a, 'py>, Error> {
        let (value, plan) = self.pending.take().ok_or(Error::Revalidate)?;
        Ok(Reader {
            source: ReaderSource::Native(value, plan),
            depth: self.depth,
        })
    }
}

/// Read the single payload value and plan of an externally tagged newtype
/// variant model (`ExternalForm::Value`).
fn external_value_payload<'a, 'py>(
    instance: &Bound<'py, PyAny>,
    model: &'a ModelPlan,
) -> Result<(Bound<'py, PyAny>, &'a Plan), Error> {
    let field = model.fields.first().ok_or(Error::Revalidate)?;
    let dict = model
        .instance_dict(instance)?
        .cast_into::<PyDict>()
        .map_err(|_| Error::Revalidate)?;
    let py = dict.py();
    // SAFETY: `dict` and `field.attribute` are live under the GIL.
    let pointer = unsafe { ffi::PyDict_GetItemWithError(dict.as_ptr(), field.attribute.as_ptr()) };
    if pointer.is_null() {
        if PyErr::occurred(py) {
            return Err(PyErr::fetch(py).into());
        }
        return Err(Error::Revalidate);
    }
    // SAFETY: `pointer` is a valid borrowed reference under the GIL.
    let value = unsafe { Bound::from_borrowed_ptr(py, pointer) };
    Ok((value, &field.plan))
}

/// Parse a plain Python enum (`str` or single-entry `{variant: payload}`
/// dict/mapping) into [`EnumAccess`].
fn plain_enum_access<'py>(
    value: Bound<'py, PyAny>,
    depth: usize,
) -> Result<EnumAccess<'static, 'py>, Error> {
    let value = match value.cast_into::<PyString>() {
        Ok(text) => return Ok(EnumAccess::Unit(text)),
        Err(error) => error.into_inner(),
    };
    let value = match value.cast_into::<PyDict>() {
        Ok(dict) => {
            if dict.len() != 1 {
                return Err(Error::Python(PyValueError::new_err(
                    "expected tagged enum dict to have exactly 1 key",
                )));
            }
            let (key, item) = dict
                .iter()
                .next()
                .expect("dict with length 1 yields an entry");
            let variant = key
                .cast_into::<PyString>()
                .map_err(|_| Error::Python(PyTypeError::new_err("dict keys must have type str")))?;
            return Ok(EnumAccess::PlainMapping {
                variant,
                value: item,
                depth,
            });
        }
        Err(error) => error.into_inner(),
    };
    if let Ok(mapping) = value.cast::<PyMapping>() {
        if mapping.len()? != 1 {
            return Err(Error::Python(PyValueError::new_err(
                "expected tagged enum dict to have exactly 1 key",
            )));
        }
        let variant = mapping
            .keys()?
            .get_item(0)?
            .cast_into::<PyString>()
            .map_err(|_| Error::Python(PyTypeError::new_err("dict keys must have type str")))?;
        let item = mapping.get_item(&variant)?;
        return Ok(EnumAccess::PlainMapping {
            variant,
            value: item,
            depth,
        });
    }
    Err(Error::Python(PyTypeError::new_err(
        "expected either a str or dict for enum",
    )))
}

/// Single Serde `EnumAccess` across string enums, externally tagged native
/// variant models, and plain `{variant: payload}` dicts.
enum EnumAccess<'a, 'py> {
    Unit(Bound<'py, PyString>),
    External {
        wire_name: &'a str,
        variant: &'a ExternalVariant,
        value: Bound<'py, PyAny>,
        depth: usize,
    },
    PlainMapping {
        variant: Bound<'py, PyString>,
        value: Bound<'py, PyAny>,
        depth: usize,
    },
}

impl<'a, 'py> EnumAccess<'a, 'py> {
    #[inline(never)]
    fn into_parts(self) -> (Reader<'a, 'py>, VariantAccess<'a, 'py>) {
        match self {
            Self::Unit(name) => (
                Reader {
                    source: ReaderSource::Plain(name.into_any()),
                    depth: 0,
                },
                VariantAccess::Unit,
            ),
            Self::External {
                wire_name,
                variant,
                value,
                depth,
            } => (
                Reader {
                    source: ReaderSource::StaticStr(wire_name),
                    depth: 0,
                },
                VariantAccess::External {
                    variant,
                    value,
                    depth,
                },
            ),
            Self::PlainMapping {
                variant,
                value,
                depth,
            } => (
                Reader {
                    source: ReaderSource::Plain(variant.into_any()),
                    depth: 0,
                },
                VariantAccess::Plain { value, depth },
            ),
        }
    }
}

impl<'de, 'a, 'py> de::EnumAccess<'de> for EnumAccess<'a, 'py> {
    type Error = Error;
    type Variant = VariantAccess<'a, 'py>;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Error> {
        let (tag, variant) = self.into_parts();
        let parsed = seed.deserialize(tag)?;
        Ok((parsed, variant))
    }
}

enum VariantAccess<'a, 'py> {
    Unit,
    External {
        variant: &'a ExternalVariant,
        value: Bound<'py, PyAny>,
        depth: usize,
    },
    Plain {
        value: Bound<'py, PyAny>,
        depth: usize,
    },
}

impl<'a, 'py> VariantAccess<'a, 'py> {
    #[inline(never)]
    fn into_newtype_reader(self) -> Result<Reader<'a, 'py>, Error> {
        match self {
            Self::Plain { value, depth } => Ok(Reader {
                source: ReaderSource::Plain(value),
                depth,
            }),
            Self::External {
                variant,
                value,
                depth,
            } if variant.form == ExternalForm::Value => {
                let (payload, plan) = external_value_payload(&value, &variant.model)?;
                Ok(Reader {
                    source: ReaderSource::Native(payload, plan),
                    depth,
                })
            }
            Self::Unit => Err(de::Error::invalid_type(
                Unexpected::UnitVariant,
                &"newtype variant",
            )),
            Self::External { .. } => Err(Error::Revalidate),
        }
    }

    #[inline(never)]
    fn into_tuple_items(self, length: usize) -> Result<Items<'a, 'py>, Error> {
        match self {
            Self::Plain { value, depth } => Items::plain(value, Some(length), depth),
            Self::Unit => Err(de::Error::invalid_type(
                Unexpected::UnitVariant,
                &"tuple variant",
            )),
            Self::External { .. } => Err(Error::Revalidate),
        }
    }

    #[inline(never)]
    fn into_struct_map(self) -> Result<PythonMap<'a, 'py>, Error> {
        match self {
            Self::Plain { value, depth } => Ok(PythonMap::Entries(Entries::plain(value, depth)?)),
            Self::External {
                variant,
                value,
                depth,
            } if variant.form == ExternalForm::Fields => Ok(PythonMap::Fields(Fields::of(
                &value,
                &variant.model,
                depth,
            )?)),
            Self::Unit => Err(de::Error::invalid_type(
                Unexpected::UnitVariant,
                &"struct variant",
            )),
            Self::External { .. } => Err(Error::Revalidate),
        }
    }
}

impl<'de> de::VariantAccess<'de> for VariantAccess<'_, '_> {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        match self {
            Self::Unit | Self::Plain { .. } => Ok(()),
            Self::External { variant, .. } if variant.form == ExternalForm::Unit => Ok(()),
            Self::External { .. } => Err(Error::Revalidate),
        }
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Error> {
        seed.deserialize(self.into_newtype_reader()?)
    }

    fn tuple_variant<V: Visitor<'de>>(self, length: usize, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_seq(self.into_tuple_items(length)?)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_map(self.into_struct_map()?)
    }
}

/// Payload shape for a single-entry `{wire_name: payload}` map read through
/// `deserialize_any`.
enum SingleMode<'a> {
    Value(&'a Plan),
    Fields(&'a ModelPlan),
}

enum SingleState<'a, 'py> {
    Ready {
        name: &'a str,
        value: Bound<'py, PyAny>,
        mode: SingleMode<'a>,
    },
    Pending {
        value: Bound<'py, PyAny>,
        mode: SingleMode<'a>,
    },
    Done,
}

struct SingleEntry<'a, 'py> {
    state: SingleState<'a, 'py>,
    depth: usize,
}

impl<'a, 'py> SingleEntry<'a, 'py> {
    fn new(name: &'a str, value: Bound<'py, PyAny>, mode: SingleMode<'a>, depth: usize) -> Self {
        Self {
            state: SingleState::Ready { name, value, mode },
            depth,
        }
    }

    fn next_key(&mut self) -> Option<&'a str> {
        let state = std::mem::replace(&mut self.state, SingleState::Done);
        match state {
            SingleState::Ready { name, value, mode } => {
                self.state = SingleState::Pending { value, mode };
                Some(name)
            }
            other => {
                self.state = other;
                None
            }
        }
    }

    fn next_value_reader(&mut self) -> Result<Reader<'a, 'py>, Error> {
        let state = std::mem::replace(&mut self.state, SingleState::Done);
        match state {
            SingleState::Pending { value, mode } => {
                let source = match mode {
                    SingleMode::Value(plan) => ReaderSource::Native(value, plan),
                    SingleMode::Fields(model) => ReaderSource::Fields(value, model),
                };
                Ok(Reader {
                    source,
                    depth: self.depth,
                })
            }
            _ => Err(Error::Revalidate),
        }
    }
}

/// The marker around an argument that Pydantic dumped, which the extension
/// reads in plain mode.
#[pyclass(frozen, module = "bimetal", name = "Dumped", skip_from_py_object)]
pub(crate) struct Dumped(pub(crate) Py<PyAny>);

#[pymethods]
impl Dumped {
    #[new]
    fn new(value: Py<PyAny>) -> Self {
        Self(value)
    }
}

/// Register the marker and the exception that asks for it on `module`.
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<Dumped>()?;
    module.add("Revalidate", module.py().get_type::<Revalidate>())
}

pyo3::create_exception!(
    bimetal,
    Revalidate,
    pyo3::exceptions::PyException,
    "An argument that the extension cannot read as it is: the generated code calls again with Pydantic's dump."
);
