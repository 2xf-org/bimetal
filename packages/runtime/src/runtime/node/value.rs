//! [`Value`], a JavaScript value of one environment during one call into
//! Rust, and what Rust reads from and writes to it.

use std::ffi::{CStr, c_char, c_void};
use std::{mem, ptr};

use bimetal_ir::BufferElement;
use napi_sys as sys;

use super::env::{Env, napi};
use super::error::{self, Error};

/// A JavaScript value of one environment, during one call into Rust.
#[derive(Clone, Copy)]
pub struct Value<'env> {
    pub(super) env: Env<'env>,
    pub(super) raw: sys::napi_value,
}

/// What `typeof` says about a value, with `null` apart from objects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Undefined,
    Null,
    Boolean,
    Number,
    BigInt,
    String,
    Symbol,
    Object,
    Function,
    External,
}

/// Result of attempting to read a JavaScript value directly as a 64-bit BigInt.
pub(crate) enum BigIntValue<T> {
    /// The value is not a `BigInt`.
    NotBigInt,
    /// The value is a `BigInt` outside `T`'s range.
    OutOfRange,
    /// The exact integer value.
    Value(T),
}

/// The element type of a typed array.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArrayType(pub(super) sys::napi_typedarray_type);

mod sealed {
    pub trait Sealed {}
}

/// A primitive that a Bimetal numeric buffer holds, which crosses as the typed
/// array of its type.
#[doc(hidden)]
pub trait Element: sealed::Sealed + Copy {
    /// The typed array's name, such as `Float64Array`.
    const ARRAY: &'static str;
    /// The typed array's element type.
    #[doc(hidden)]
    const TYPE: ArrayType;
}

macro_rules! element {
    ($($ty:ty => $element:ident, $kind:ident),+ $(,)?) => {
        $(
            impl sealed::Sealed for $ty {}
            impl Element for $ty {
                const ARRAY: &'static str = BufferElement::$element.typed_array();
                const TYPE: ArrayType = ArrayType(sys::TypedarrayType::$kind);
            }
        )+
    };
}

element!(
    u8 => U8, uint8_array,
    i8 => I8, int8_array,
    u16 => U16, uint16_array,
    i16 => I16, int16_array,
    u32 => U32, uint32_array,
    i32 => I32, int32_array,
    u64 => U64, biguint64_array,
    i64 => I64, bigint64_array,
    f32 => F32, float32_array,
    f64 => F64, float64_array,
);

impl<'env> Value<'env> {
    /// The environment that holds the value.
    pub(crate) fn env(self) -> Env<'env> {
        self.env
    }

    /// What `typeof` says about the value.
    pub(crate) fn kind(self) -> Result<Kind, Error> {
        Ok(match napi!(self.env, napi_typeof(self.raw) -> out)? {
            sys::ValueType::napi_undefined => Kind::Undefined,
            sys::ValueType::napi_null => Kind::Null,
            sys::ValueType::napi_boolean => Kind::Boolean,
            sys::ValueType::napi_number => Kind::Number,
            sys::ValueType::napi_bigint => Kind::BigInt,
            sys::ValueType::napi_string => Kind::String,
            sys::ValueType::napi_symbol => Kind::Symbol,
            sys::ValueType::napi_function => Kind::Function,
            sys::ValueType::napi_external => Kind::External,
            _ => Kind::Object,
        })
    }

    /// Read a boolean in one Node-API call, returning `None` for other types.
    pub(crate) fn try_bool(self) -> Result<Option<bool>, Error> {
        let mut out = false;
        // SAFETY: `self.env.raw` is a live environment on this thread and
        // `self.raw` is a handle in its current scope.
        let status = unsafe { sys::napi_get_value_bool(self.env.raw, self.raw, &mut out) };
        if status == sys::Status::napi_boolean_expected {
            return Ok(None);
        }
        error::check(self.env.raw, status)?;
        Ok(Some(out))
    }

    /// Read a number in one Node-API call, returning `None` for other types.
    pub(crate) fn try_f64(self) -> Result<Option<f64>, Error> {
        let mut out = 0.0;
        // SAFETY: `self.env.raw` is a live environment on this thread and
        // `self.raw` is a handle in its current scope.
        let status = unsafe { sys::napi_get_value_double(self.env.raw, self.raw, &mut out) };
        if status == sys::Status::napi_number_expected {
            return Ok(None);
        }
        error::check(self.env.raw, status)?;
        Ok(Some(out))
    }

    /// Read a non-negative 32-bit integer in one Node-API call, returning
    /// `None` for non-numbers.
    pub(super) fn try_u32(self) -> Result<Option<u32>, Error> {
        let mut out = 0;
        // SAFETY: `self.env.raw` is a live environment on this thread and
        // `self.raw` is a handle in its current scope.
        let status = unsafe { sys::napi_get_value_uint32(self.env.raw, self.raw, &mut out) };
        if status == sys::Status::napi_number_expected {
            return Ok(None);
        }
        error::check(self.env.raw, status)?;
        Ok(Some(out))
    }

    /// Read a string as UTF-8, with every lone surrogate replaced.
    pub(crate) fn as_string(self) -> Result<String, Error> {
        self.try_string()?
            .ok_or_else(|| Error::Message("expected a string".to_owned()))
    }

    /// Read a string as UTF-8 in one Node-API call for short strings, returning
    /// `None` for non-strings without a separate `napi_typeof` call.
    pub(crate) fn try_string(self) -> Result<Option<String>, Error> {
        // Short strings finish in one Node-API call; a 4-byte margin rules out
        // truncation before a multi-byte UTF-8 sequence.
        let mut stack = [0_u8; 256];
        let mut written = 0;
        // SAFETY: `self.env.raw` is a live environment on this thread and
        // `self.raw` is a handle in its current scope.
        let status = unsafe {
            sys::napi_get_value_string_utf8(
                self.env.raw,
                self.raw,
                stack.as_mut_ptr().cast::<c_char>(),
                stack.len(),
                &mut written,
            )
        };
        if status == sys::Status::napi_string_expected {
            return Ok(None);
        }
        error::check(self.env.raw, status)?;
        if written + 4 < stack.len() {
            let bytes = &stack[..written];
            return Ok(Some(match std::str::from_utf8(bytes) {
                Ok(text) => text.to_owned(),
                Err(_) => String::from_utf8_lossy(bytes).into_owned(),
            }));
        }
        let length = napi!(
            self.env,
            napi_get_value_string_utf8(self.raw, ptr::null_mut(), 0) -> out
        )?;
        let mut bytes: Vec<u8> = Vec::with_capacity(length + 1);
        let written = napi!(
            self.env,
            napi_get_value_string_utf8(
                self.raw,
                bytes.as_mut_ptr().cast::<c_char>(),
                length + 1
            ) -> out
        )?;
        // SAFETY: Node-API wrote `written` bytes, at most `length`, and a NUL
        // after them into the vector's capacity of `length + 1`.
        unsafe { bytes.set_len(written.min(length)) };
        Ok(Some(String::from_utf8(bytes).unwrap_or_else(|error| {
            String::from_utf8_lossy(error.as_bytes()).into_owned()
        })))
    }

    /// Read a bigint as an `i64` in one Node-API call without a separate
    /// `napi_typeof` check.
    pub(crate) fn try_i64(self) -> Result<BigIntValue<i64>, Error> {
        let mut value = 0;
        let mut lossless = false;
        // SAFETY: `self.env.raw` is a live environment on this thread and
        // `self.raw` is a handle in its current scope.
        let status = unsafe {
            sys::napi_get_value_bigint_int64(self.env.raw, self.raw, &mut value, &mut lossless)
        };
        if status == sys::Status::napi_bigint_expected {
            return Ok(BigIntValue::NotBigInt);
        }
        error::check(self.env.raw, status)?;
        Ok(if lossless {
            BigIntValue::Value(value)
        } else {
            BigIntValue::OutOfRange
        })
    }

    /// Read a bigint as a `u64` in one Node-API call without a separate
    /// `napi_typeof` check.
    pub(crate) fn try_u64(self) -> Result<BigIntValue<u64>, Error> {
        let mut value = 0;
        let mut lossless = false;
        // SAFETY: `self.env.raw` is a live environment on this thread and
        // `self.raw` is a handle in its current scope.
        let status = unsafe {
            sys::napi_get_value_bigint_uint64(self.env.raw, self.raw, &mut value, &mut lossless)
        };
        if status == sys::Status::napi_bigint_expected {
            return Ok(BigIntValue::NotBigInt);
        }
        error::check(self.env.raw, status)?;
        Ok(if lossless {
            BigIntValue::Value(value)
        } else {
            BigIntValue::OutOfRange
        })
    }

    /// Return whether the value is an array, as `Array.isArray` does.
    pub(crate) fn is_array(self) -> Result<bool, Error> {
        napi!(self.env, napi_is_array(self.raw) -> out)
    }

    /// Return the length of a JavaScript array.
    pub(crate) fn array_length(self) -> Result<u32, Error> {
        napi!(self.env, napi_get_array_length(self.raw) -> out)
    }

    /// Return `value[index]`.
    pub(crate) fn element(self, index: u32) -> Result<Value<'env>, Error> {
        napi!(self.env, napi_get_element(self.raw, index) -> value)
    }

    /// Run `value[index] = element`.
    pub(crate) fn set_element(self, index: u32, element: Value<'env>) -> Result<(), Error> {
        napi!(self.env, napi_set_element(self.raw, index, element.raw))
    }

    /// Return `value[name]`.
    pub(crate) fn named(self, name: &CStr) -> Result<Value<'env>, Error> {
        napi!(self.env, napi_get_named_property(self.raw, name.as_ptr()) -> value)
    }

    /// Run `value[key] = property`.
    pub(crate) fn set_property(self, key: Value<'env>, property: Value<'env>) -> Result<(), Error> {
        napi!(self.env, napi_set_property(self.raw, key.raw, property.raw))
    }

    /// Run `value[name] = property`.
    pub(crate) fn set_named(self, name: &CStr, property: Value<'env>) -> Result<(), Error> {
        napi!(
            self.env,
            napi_set_named_property(self.raw, name.as_ptr(), property.raw)
        )
    }

    /// Return whether this value is `null` or `undefined`.
    pub(crate) fn is_nullish(self) -> Result<bool, Error> {
        Ok(matches!(self.kind()?, Kind::Null | Kind::Undefined))
    }

    /// Return whether this value is a function.
    pub(crate) fn is_function(self) -> Result<bool, Error> {
        Ok(self.kind()? == Kind::Function)
    }

    /// Call this function with `this` and `arguments`.
    pub(crate) fn call<const N: usize>(
        self,
        this: Value<'env>,
        arguments: [Value<'env>; N],
    ) -> Result<Value<'env>, Error> {
        let arguments = arguments.map(|value| value.raw);
        napi!(
            self.env,
            napi_call_function(this.raw, self.raw, N, arguments.as_ptr()) -> value
        )
    }

    /// Construct an instance of this constructor with `arguments`.
    pub(crate) fn construct<const N: usize>(
        self,
        arguments: [Value<'env>; N],
    ) -> Result<Value<'env>, Error> {
        let arguments = arguments.map(|value| value.raw);
        napi!(
            self.env,
            napi_new_instance(self.raw, N, arguments.as_ptr()) -> value
        )
    }

    /// Return `String(value)`.
    pub(crate) fn to_js_string(self) -> Result<String, Error> {
        napi!(self.env, napi_coerce_to_string(self.raw) -> value)?.as_string()
    }

    /// Return the element type, the length, and the data of a typed array,
    /// or `None` for another value.
    pub(super) fn typed_array(self) -> Result<Option<(ArrayType, usize, *mut c_void)>, Error> {
        if !napi!(self.env, napi_is_typedarray(self.raw) -> out)? {
            return Ok(None);
        }
        let mut kind = 0;
        let mut length = 0;
        let mut data = ptr::null_mut();
        napi!(
            self.env,
            napi_get_typedarray_info(
                self.raw,
                &mut kind,
                &mut length,
                &mut data,
                ptr::null_mut(),
                ptr::null_mut()
            )
        )?;
        Ok(Some((ArrayType(kind), length, data)))
    }

    /// Copy the elements of a typed array of `T`, or return `None` for
    /// another value.
    pub(crate) fn typed_array_values<T: Element>(self) -> Result<Option<Vec<T>>, Error> {
        let Some((kind, length, data)) = self.typed_array()? else {
            return Ok(None);
        };
        if kind != T::TYPE {
            return Ok(None);
        }
        // SAFETY: a typed array of `T`'s element type holds `length` values
        // at `data`, which no JavaScript code runs to detach during the copy.
        // A `SharedArrayBuffer` can change meanwhile, but every bit pattern is
        // a valid `T`.
        Ok(Some(unsafe { copy_values(data, length) }))
    }

    /// Copy the bytes of a `Uint8Array` directly into a 64-byte-aligned Arrow
    /// [`arrow_buffer::Buffer`], or return `None` for another value.
    #[cfg(feature = "arrow-api")]
    pub(crate) fn arrow_buffer(self) -> Result<Option<arrow_buffer::Buffer>, Error> {
        let Some((kind, length, data)) = self.typed_array()? else {
            return Ok(None);
        };
        if kind != u8::TYPE {
            return Ok(None);
        }
        if length == 0 {
            return Ok(Some(arrow_buffer::Buffer::from(
                arrow_buffer::MutableBuffer::new(0),
            )));
        }
        let mut buffer = arrow_buffer::MutableBuffer::with_capacity(length);
        // SAFETY: a `Uint8Array` holds `length` bytes at `data`, which no
        // JavaScript code runs to detach during the copy, and `buffer` has
        // writable capacity `length` that nothing else references before `set_len`.
        unsafe {
            ptr::copy_nonoverlapping(data.cast::<u8>(), buffer.as_mut_ptr(), length);
            buffer.set_len(length);
        }
        Ok(Some(arrow_buffer::Buffer::from(buffer)))
    }
}

/// Copy `length` values of `T` from `data`.
///
/// # Safety
///
/// Unless `length` is 0, `data` must point at `length` values of `T` that
/// stay readable during the copy.
unsafe fn copy_values<T: Element>(data: *const c_void, length: usize) -> Vec<T> {
    if length == 0 {
        return Vec::new();
    }
    let mut values: Vec<T> = Vec::with_capacity(length);
    // SAFETY: the caller guarantees the source. The byte copy needs no
    // alignment, and fills the new vector's capacity, which nothing else
    // references, before `set_len`.
    unsafe {
        ptr::copy_nonoverlapping(
            data.cast::<u8>(),
            values.as_mut_ptr().cast::<u8>(),
            length * mem::size_of::<T>(),
        );
        values.set_len(length);
    }
    values
}
