//! JavaScript conversion primitives used by generated WebAssembly wrappers.
//!
//! Failures cross as JavaScript exceptions that the generated wrappers can
//! tell apart: an untyped failure is an `Error`, a `TypeError` when an
//! argument has the wrong shape, or a `RangeError` when it breaks a field
//! rule, and a typed contract error is a plain payload object that the
//! wrapper turns into its error class.
//!
//! A panic traps the module instead, with a `WebAssembly.RuntimeError` that
//! carries no message, and leaves the module's locks, async executor, and
//! stack as they were partway through a call. The hook that [`record_panics`]
//! installs first hands the panic's message to the listener that the
//! generated JavaScript registered through [`on_panic`]. That JavaScript
//! reports the trap with the message, rejects the promises of the pending
//! async calls, whose futures cannot finish, and keeps every later call out
//! of the module.

use std::any::Any;
use std::borrow::Borrow;
use std::cell::{Cell, OnceCell, RefCell};
use std::fmt::Display;
use std::future::{self, Future};
use std::ops::Deref;
use std::panic::{self, PanicHookInfo};
use std::sync::Arc;

use bimetal_ir::typescript_names;
use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsError, JsValue};
use wasm_bindgen_futures::js_sys::{Array, Function, Object, Reflect};

use super::js_wire::{self, WireError};
pub use super::parameter::Parameter;
#[cfg(feature = "arrow-api")]
pub use super::wasm_arrow::{arrow_from_host, arrow_to_host};
use crate::convert::parameter;
use crate::owned::Owned;
use crate::runtime::local_lock::{OwnedRwLockReadGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use crate::runtime::{
    self, Callback, CallbackError, ContractError, ReachedResources, Resource, ResourceError,
    ValueError, rules,
};
use crate::{ContractType, crossing};

#[wasm_bindgen]
extern "C" {
    /// JavaScript's `TypeError`, for an argument of the wrong shape.
    #[wasm_bindgen(js_name = TypeError)]
    type JsTypeError;

    #[wasm_bindgen(constructor, js_class = "TypeError")]
    fn new(message: &str) -> JsTypeError;

    /// JavaScript's `RangeError`, for an argument that breaks a field rule.
    #[wasm_bindgen(js_name = RangeError)]
    type JsRangeError;

    #[wasm_bindgen(constructor, js_class = "RangeError")]
    fn new(message: &str) -> JsRangeError;
}

#[wasm_bindgen(raw_module = "../wire.js")]
extern "C" {
    #[wasm_bindgen(js_name = decodeWire)]
    fn decode_wire(ptr: u32, len: u32) -> JsValue;

    #[wasm_bindgen(js_name = encodeWire)]
    fn encode_wire(value: &JsValue) -> u32;

    #[wasm_bindgen(js_name = finishThrownWire)]
    fn finish_thrown_wire(rethrow_id: i32) -> JsValue;
}

/// High bit set by `encodeWire` when at least one JavaScript exception was
/// deferred in `wire.js`'s thrown-error table.
const WIRE_HAS_THROWN: u32 = 0x8000_0000;

/// Bit set by `encodeWire` when the payload exceeded [`WIRE_FIXED_CAPACITY`]
/// and was copied into the temporary large buffer.
const WIRE_LARGE_BUF: u32 = 0x4000_0000;

/// Payload byte-length mask for the value returned by `encodeWire`.
const WIRE_LEN_MASK: u32 = 0x3fff_ffff;

/// Fixed inbound linear-memory buffer capacity cached permanently by `wire.js`.
const WIRE_FIXED_CAPACITY: usize = 65_536;

/// Inbound linear-memory buffers written by `wire.js` before Rust decodes them.
struct WireIn {
    /// Permanent 64 KiB buffer whose linear-memory pointer never moves.
    fixed: Option<Box<[u8]>>,
    /// Temporary buffer for payloads larger than 64 KiB, freed after each call.
    large: Vec<u8>,
}

impl WireIn {
    const fn new() -> Self {
        Self {
            fixed: None,
            large: Vec::new(),
        }
    }

    #[inline(never)]
    fn reserve(&mut self, capacity: usize) -> usize {
        if capacity <= WIRE_FIXED_CAPACITY {
            let buf = self
                .fixed
                .get_or_insert_with(|| vec![0_u8; WIRE_FIXED_CAPACITY].into_boxed_slice());
            return buf.as_mut_ptr() as usize;
        }
        if self.large.len() < capacity {
            self.large.resize(capacity, 0);
        }
        self.large.as_mut_ptr() as usize
    }

    #[inline(never)]
    fn payload(&self, encoded: u32) -> &[u8] {
        let len = (encoded & WIRE_LEN_MASK) as usize;
        if (encoded & WIRE_LARGE_BUF) != 0 {
            &self.large[..len]
        } else {
            let buf = self
                .fixed
                .as_ref()
                .expect("encodeWire reserved the fixed inbound buffer before returning");
            &buf[..len]
        }
    }
}

thread_local! {
    static WIRE_IN: RefCell<WireIn> = const { RefCell::new(WireIn::new()) };
}

/// Reserve inbound wire linear memory for `capacity` bytes and return its base
/// pointer: the permanent 64 KiB buffer when `capacity <= 65_536`, or the
/// temporary large buffer otherwise.
#[must_use]
pub fn wire_reserve(capacity: usize) -> usize {
    WIRE_IN.with(|cell| cell.borrow_mut().reserve(capacity))
}

#[cold]
#[inline(never)]
fn release_large_wire_in() {
    WIRE_IN.with(|cell| {
        cell.borrow_mut().large = Vec::new();
    });
}

#[cold]
#[inline(never)]
fn clear_thrown_wire() {
    let _ = finish_thrown_wire(-1);
}

#[inline(never)]
fn decode_wire_bytes(value: &JsValue, decode: &mut dyn FnMut(&mut js_wire::WireReader<'_>)) -> u32 {
    let encoded = encode_wire(value);
    WIRE_IN.with(|cell| {
        let buffers = cell.borrow();
        let mut reader = js_wire::WireReader::new(buffers.payload(encoded));
        decode(&mut reader);
    });
    if (encoded & WIRE_LARGE_BUF) != 0 {
        release_large_wire_in();
    }
    encoded
}

#[cold]
#[inline(never)]
fn finish_argument_decode_err(
    encoded: u32,
    error: Option<WireError>,
    parameter: &Parameter,
) -> JsValue {
    let Some(error) = error else {
        return argument_error(&parameter.javascript_message("missing wire payload"));
    };
    match error.into_kind() {
        js_wire::WireErrorKind::Thrown(id) => {
            let rethrow_id = i32::try_from(id).unwrap_or(-1);
            finish_thrown_wire(rethrow_id)
        }
        js_wire::WireErrorKind::Message(message) => {
            if (encoded & WIRE_HAS_THROWN) != 0 {
                clear_thrown_wire();
            }
            argument_error(&parameter.javascript_message(&message))
        }
    }
}

#[cold]
#[inline(never)]
fn finish_callback_decode_err(encoded: u32, error: Option<WireError>) -> JsValue {
    let Some(error) = error else {
        return runtime_error_message("missing wire payload");
    };
    match error.into_kind() {
        js_wire::WireErrorKind::Thrown(id) => {
            let rethrow_id = i32::try_from(id).unwrap_or(-1);
            finish_thrown_wire(rethrow_id)
        }
        js_wire::WireErrorKind::Message(message) => {
            if (encoded & WIRE_HAS_THROWN) != 0 {
                clear_thrown_wire();
            }
            runtime_error_message(&message)
        }
    }
}

#[cold]
#[inline(never)]
fn argument_rule_error(violation: &ValueError, parameter: &Parameter) -> JsValue {
    JsRangeError::new(&parameter.javascript_message(&violation.to_string())).into()
}

#[inline(never)]
fn decode_wire_slice(bytes: &[u8]) -> Result<JsValue, WireError> {
    let ptr = u32::try_from(bytes.as_ptr() as usize)
        .map_err(|_| WireError::message("pointer exceeds 32-bit Wasm address space"))?;
    let len =
        u32::try_from(bytes.len()).map_err(|_| WireError::message("wire payload exceeds 4 GiB"))?;
    Ok(decode_wire(ptr, len))
}

#[cold]
#[inline(never)]
fn wire_runtime_error(error: WireError) -> JsValue {
    runtime_error(&error)
}

fn encode_to_js<T: Serialize + ?Sized>(value: &T) -> Result<JsValue, JsValue> {
    js_wire::with_serialized(value, decode_wire_slice).map_err(wire_runtime_error)
}

/// Deserialize a JavaScript argument through the shared binary wire codec, and
/// check its field rules.
///
/// # Errors
///
/// Returns a JavaScript `TypeError` when the value does not match `T`, and a
/// `RangeError` when it breaks a field rule; both name the parameter. An
/// exception thrown by JavaScript while reading a needed field passes through.
pub fn from_host<T: DeserializeOwned + ContractType>(
    value: JsValue,
    parameter: &Parameter,
) -> Result<T, JsValue> {
    let mut out: Result<T, Option<WireError>> = Err(None);
    let encoded = decode_wire_bytes(&value, &mut |reader| {
        out = js_wire::from_reader(reader).map_err(Some);
    });
    let decoded = match out {
        Ok(decoded) => {
            if (encoded & WIRE_HAS_THROWN) != 0 {
                clear_thrown_wire();
            }
            decoded
        }
        Err(error) => return Err(finish_argument_decode_err(encoded, error, parameter)),
    };
    if T::HAS_RULES {
        rules::checked(decoded).map_err(|violation| argument_rule_error(&violation, parameter))
    } else {
        Ok(decoded)
    }
}

/// Convert an argument of the wrong shape into a JavaScript `TypeError`.
#[must_use]
pub(super) fn argument_error(message: &str) -> JsValue {
    JsTypeError::new(message).into()
}

#[cold]
#[inline(never)]
fn invalid_signed_argument(integer: i64, expected: &'static str, parameter: &Parameter) -> JsValue {
    let error: WireError =
        serde::de::Error::invalid_value(serde::de::Unexpected::Signed(integer), &expected);
    argument_error(&parameter.javascript_message(&error.to_string()))
}

#[cold]
#[inline(never)]
fn invalid_unsigned_argument(
    integer: u64,
    expected: &'static str,
    parameter: &Parameter,
) -> JsValue {
    let error: WireError =
        serde::de::Error::invalid_value(serde::de::Unexpected::Unsigned(integer), &expected);
    argument_error(&parameter.javascript_message(&error.to_string()))
}

#[cold]
#[inline(never)]
fn invalid_float_argument(value: f64, expected: &'static str, parameter: &Parameter) -> JsValue {
    let error: WireError =
        serde::de::Error::invalid_type(serde::de::Unexpected::Float(value), &expected);
    argument_error(&parameter.javascript_message(&error.to_string()))
}

/// A narrow Rust integer that crosses WebAssembly as an `f64` and checks its
/// safe-integer range in Rust.
#[doc(hidden)]
pub trait WasmInt: Sized {
    /// Convert a JavaScript `number` (`f64`) to `Self`, matching Serde's exact
    /// type and range errors.
    ///
    /// # Errors
    ///
    /// Returns a JavaScript `TypeError` naming `parameter` when `value` is not
    /// a safe integer in `Self`'s range.
    fn from_js_f64(value: f64, parameter: &Parameter) -> Result<Self, JsValue>;
}

macro_rules! impl_signed_wasm_int {
    ($($ty:ty => $name:literal),+ $(,)?) => {
        $(
            impl WasmInt for $ty {
                #[inline]
                fn from_js_f64(value: f64, parameter: &Parameter) -> Result<Self, JsValue> {
                    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
                    if value.is_finite() && value.trunc() == value && value.abs() <= MAX_SAFE_INTEGER {
                        let integer = value as i64;
                        if let Ok(converted) = Self::try_from(integer) {
                            return Ok(converted);
                        }
                        return Err(invalid_signed_argument(integer, $name, parameter));
                    }
                    Err(invalid_float_argument(value, $name, parameter))
                }
            }
        )+
    };
}

macro_rules! impl_unsigned_wasm_int {
    ($($ty:ty => $name:literal),+ $(,)?) => {
        $(
            impl WasmInt for $ty {
                #[inline]
                fn from_js_f64(value: f64, parameter: &Parameter) -> Result<Self, JsValue> {
                    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
                    if value.is_finite()
                        && value.trunc() == value
                        && (0.0..=MAX_SAFE_INTEGER).contains(&value)
                    {
                        let integer = value as u64;
                        if let Ok(converted) = Self::try_from(integer) {
                            return Ok(converted);
                        }
                        return Err(invalid_unsigned_argument(integer, $name, parameter));
                    }
                    Err(invalid_float_argument(value, $name, parameter))
                }
            }
        )+
    };
}

impl_signed_wasm_int!(i8 => "i8", i16 => "i16", i32 => "i32");
impl_unsigned_wasm_int!(u8 => "u8", u16 => "u16", u32 => "u32");

/// Decode a narrow integer argument that crossed WebAssembly as an `f64`.
///
/// # Errors
///
/// Returns a JavaScript `TypeError` naming `parameter` when `value` is not a
/// safe integer in `T`'s range.
#[inline]
pub fn int_from_f64<T: WasmInt>(value: f64, parameter: &Parameter) -> Result<T, JsValue> {
    T::from_js_f64(value, parameter)
}

/// Convert a 64-bit signed integer parameter to `isize` on `wasm32`.
///
/// # Errors
///
/// Returns a JavaScript `TypeError` naming `parameter` when `value` falls
/// outside `isize`'s 32-bit range on `wasm32`.
#[inline]
pub fn isize_from_i64(value: i64, parameter: &Parameter) -> Result<isize, JsValue> {
    isize::try_from(value).map_err(|_| invalid_signed_argument(value, "isize", parameter))
}

/// Convert a 64-bit unsigned integer parameter to `usize` on `wasm32`.
///
/// # Errors
///
/// Returns a JavaScript `TypeError` naming `parameter` when `value` falls
/// outside `usize`'s 32-bit range on `wasm32`.
#[inline]
pub fn usize_from_u64(value: u64, parameter: &Parameter) -> Result<usize, JsValue> {
    usize::try_from(value).map_err(|_| invalid_unsigned_argument(value, "usize", parameter))
}

#[cold]
#[inline(never)]
fn fixed_bytes_argument_error(cause: &str, parameter: &Parameter) -> JsValue {
    argument_error(&parameter.javascript_message(cause))
}

/// Take a byte argument of exactly `N` bytes as a Rust array.
///
/// # Errors
///
/// Returns a JavaScript `TypeError` that names the parameter when the
/// argument has another length.
pub fn fixed_bytes_from_host<const N: usize>(
    bytes: Vec<u8>,
    parameter: &Parameter,
) -> Result<[u8; N], JsValue> {
    parameter::fixed_bytes(bytes).map_err(|cause| fixed_bytes_argument_error(&cause, parameter))
}

/// Check the field rules of what `callable` returned, and serialize it into
/// JavaScript through the shared binary wire codec.
///
/// Objects, arrays, and maps arrive frozen, with `__proto__` defined as an
/// own property so `restoreHost` can return values whose schema only freezes
/// unchanged.
///
/// # Errors
///
/// Returns a JavaScript `Error` when the value breaks a field rule, which is
/// a bug of the Rust code, or when Serde cannot represent the value.
pub fn to_host<T: Serialize + ContractType>(value: &T, callable: &str) -> Result<JsValue, JsValue> {
    if T::HAS_RULES {
        rules::checked_return(value, callable)
            .map_err(|message| runtime_error_message(&message))?;
    }
    encode_to_js(value)
}

#[cold]
#[inline(never)]
fn contract_error_payload(code: &str, message: &str, details: Option<&str>) -> JsValue {
    let payload = Object::new();
    let properties = [
        (typescript_names::ERROR_CODE_PROPERTY, Some(code)),
        ("message", Some(message)),
        (typescript_names::ERROR_DETAILS_PROPERTY, details),
    ];
    for (key, value) in properties {
        if let Some(value) = value {
            // Setting a property of a new plain object cannot fail.
            let _ = Reflect::set(&payload, &JsValue::from(key), &JsValue::from(value));
        }
    }
    payload.into()
}

/// Convert a typed contract error into the payload that the generated wrapper
/// turns into the error's class: `{bimetalErrorCode, message}`.
#[must_use]
pub fn contract_error(error: &impl ContractError) -> JsValue {
    contract_error_payload(error.code(), &error.to_string(), error.details().as_deref())
}

#[cold]
#[inline(never)]
fn runtime_error_message(message: &str) -> JsValue {
    JsError::new(message).into()
}

/// Convert an untyped wrapper failure, such as a closed resource, into a
/// JavaScript `Error` that carries its message and a stack.
#[must_use]
pub fn runtime_error(error: &impl Display) -> JsValue {
    runtime_error_message(&error.to_string())
}

/// Install the panic hook that hands each panic's message to the listener of
/// [`on_panic`], then runs the hook that was installed before. The generated
/// start function calls this once, at instantiation.
pub fn record_panics() {
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        report_panic(&panic_message(info));
        previous(info);
    }));
}

/// Call `listener` with the message of every later panic, before the panic
/// traps the module. Only the first listener is kept.
pub fn on_panic(listener: JsValue) {
    let _ = PANIC_LISTENER.with(|registered| registered.set(Function::from(listener)));
}

thread_local! {
    /// The listener that [`on_panic`] registered.
    static PANIC_LISTENER: OnceCell<Function> = const { OnceCell::new() };
}

/// Run an async export's future and return its promise.
#[must_use]
pub fn promise<F>(future: F) -> JsValue
where
    F: Future<Output = Result<JsValue, JsValue>> + 'static,
{
    wasm_bindgen_futures::future_to_promise(future).into()
}

/// Call the listener that [`on_panic`] registered with a panic's message.
fn report_panic(message: &str) {
    // A hook must not panic itself, so an error that the listener throws is
    // dropped.
    let _ = PANIC_LISTENER.try_with(|listener| {
        listener
            .get()
            .map(|listener| listener.call1(&JsValue::UNDEFINED, &JsValue::from(message)))
    });
}

/// Describe a panic by its message and, when known, where it happened.
#[must_use]
fn panic_message(info: &PanicHookInfo<'_>) -> String {
    let payload = info
        .payload_as_str()
        .unwrap_or(runtime::PANIC_WITHOUT_MESSAGE);
    match info.location() {
        Some(location) => format!("{payload} (at {location})"),
        None => payload.to_owned(),
    }
}

/// A Rust type whose values JavaScript holds as objects of a wasm-bindgen
/// class, which `#[bimetal::export]` implements in the module.
pub trait HostResource: Sized + 'static {
    /// Make the JavaScript object that holds a new resource.
    fn into_host(value: Self) -> JsValue;
}

/// What a call that returns resources returns: one, an option of one, or a
/// list of them.
pub trait ResourceOutput {
    /// Make the JavaScript value.
    fn into_javascript(self) -> JsValue;
}

impl<T: HostResource> ResourceOutput for T {
    fn into_javascript(self) -> JsValue {
        T::into_host(self)
    }
}

impl<T: ResourceOutput> ResourceOutput for Option<T> {
    fn into_javascript(self) -> JsValue {
        self.map_or(JsValue::NULL, ResourceOutput::into_javascript)
    }
}

impl<T: ResourceOutput> ResourceOutput for Vec<T> {
    fn into_javascript(self) -> JsValue {
        self.into_iter()
            .map(ResourceOutput::into_javascript)
            .collect::<Array>()
            .into()
    }
}

/// How a parameter that the call borrows, `&T`, crosses from JavaScript: as
/// its type's crossing, [`crossing::Serde`] or [`crossing::Resource`], says.
#[doc(hidden)]
pub trait Lend<T: ?Sized> {
    /// What a synchronous call decodes the argument into.
    type Decoded;
    /// What an async call holds the argument through once it has waited.
    type Waited;

    /// Decode the argument of a synchronous call: through Serde, or as a
    /// resource, which `reached` notes.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`from_host`] and [`resource_from_host`].
    fn decode(
        value: JsValue,
        parameter: &Parameter,
        reached: &mut ReachedResources,
    ) -> Result<Self::Decoded, JsValue>;

    /// Lend the decoded argument to the call named `callable`, locking a
    /// resource's value as [`read`] does.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`read`].
    fn lock<'decoded>(
        decoded: &'decoded Self::Decoded,
        callable: &'static str,
    ) -> Result<impl Deref<Target = T> + use<'decoded, Self, T>, JsValue>
    where
        T: 'decoded;

    /// Decode the argument of an async call, as [`Lend::decode`] does. The
    /// future waits for a resource's value while another call holds it.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Lend::decode`].
    fn decode_async(
        value: JsValue,
        parameter: &Parameter,
        reached: &mut ReachedResources,
    ) -> Result<impl Future<Output = Self::Waited> + use<Self, T>, JsValue>;
}

impl<T: ?Sized + Owned> Lend<T> for crossing::Serde
where
    T::Owned: DeserializeOwned + ContractType + Borrow<T>,
{
    type Decoded = T::Owned;
    type Waited = T::Owned;

    fn decode(
        value: JsValue,
        parameter: &Parameter,
        _: &mut ReachedResources,
    ) -> Result<T::Owned, JsValue> {
        from_host(value, parameter)
    }

    fn lock<'decoded>(
        decoded: &'decoded T::Owned,
        _: &'static str,
    ) -> Result<impl Deref<Target = T> + use<'decoded, T>, JsValue>
    where
        T: 'decoded,
    {
        Ok(decoded.borrow())
    }

    fn decode_async(
        value: JsValue,
        parameter: &Parameter,
        _: &mut ReachedResources,
    ) -> Result<impl Future<Output = T::Owned> + use<T>, JsValue> {
        from_host(value, parameter).map(future::ready)
    }
}

impl<T: HostResource> Lend<T> for crossing::Resource {
    type Decoded = Arc<RwLock<T>>;
    type Waited = OwnedRwLockReadGuard<T>;

    fn decode(
        value: JsValue,
        parameter: &Parameter,
        reached: &mut ReachedResources,
    ) -> Result<Arc<RwLock<T>>, JsValue> {
        resource_from_host(value, parameter, reached, Resource::<T>::get)
    }

    fn lock<'decoded>(
        decoded: &'decoded Arc<RwLock<T>>,
        callable: &'static str,
    ) -> Result<impl Deref<Target = T> + use<'decoded, T>, JsValue>
    where
        T: 'decoded,
    {
        read(decoded, callable)
    }

    fn decode_async(
        value: JsValue,
        parameter: &Parameter,
        reached: &mut ReachedResources,
    ) -> Result<impl Future<Output = OwnedRwLockReadGuard<T>> + use<T>, JsValue> {
        resource_from_host(value, parameter, reached, Resource::<T>::read_owned)
    }
}

/// How a parameter that the call takes, `T`, crosses from JavaScript: as its
/// type's crossing says.
#[doc(hidden)]
pub trait Take<T> {
    /// Decode the argument: through Serde, or as a resource, which `reached`
    /// notes and the call closes, moving its value out.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`from_host`] and [`resource_from_host`].
    fn decode(
        value: JsValue,
        parameter: &Parameter,
        reached: &mut ReachedResources,
    ) -> Result<T, JsValue>;
}

impl<T: DeserializeOwned + ContractType> Take<T> for crossing::Serde {
    fn decode(
        value: JsValue,
        parameter: &Parameter,
        _: &mut ReachedResources,
    ) -> Result<T, JsValue> {
        from_host(value, parameter)
    }
}

impl<T: HostResource> Take<T> for crossing::Resource {
    fn decode(
        value: JsValue,
        parameter: &Parameter,
        reached: &mut ReachedResources,
    ) -> Result<T, JsValue> {
        resource_from_host(value, parameter, reached, Resource::<T>::take)
    }
}

/// How what a call returns, `V`, crosses into JavaScript: a value of the
/// crossing, or an `Option` or a `Vec` of them.
#[doc(hidden)]
pub trait Return<V> {
    /// Make the JavaScript value of what `callable` returned: through Serde,
    /// as [`to_host`] does, or as the objects of new resources.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`to_host`].
    fn to_host(value: V, callable: &str) -> Result<JsValue, JsValue>;
}

impl<V: Serialize + ContractType> Return<V> for crossing::Serde {
    fn to_host(value: V, callable: &str) -> Result<JsValue, JsValue> {
        to_host(&value, callable)
    }
}

impl<V: ResourceOutput> Return<V> for crossing::Resource {
    fn to_host(value: V, _: &str) -> Result<JsValue, JsValue> {
        Ok(value.into_javascript())
    }
}

#[cold]
#[inline(never)]
fn busy_resource_error(callable: &'static str) -> JsValue {
    runtime_error(&ResourceError::Busy(callable))
}

#[cold]
#[inline(never)]
fn resource_runtime_error(error: &ResourceError) -> JsValue {
    runtime_error(error)
}

/// Lock a resource's value for a synchronous call named `callable`, which
/// shares it with other readers.
///
/// # Errors
///
/// Returns a JavaScript `Error` when another call holds the value alone. The
/// call cannot wait: JavaScript has one thread, and inside a host function
/// the other call may be the one that called it.
pub fn read<'value, T>(
    shared: &'value RwLock<T>,
    callable: &'static str,
) -> Result<RwLockReadGuard<'value, T>, JsValue> {
    shared.try_read().map_err(|_| busy_resource_error(callable))
}

/// Lock a resource's value for a synchronous call named `callable`, which
/// holds it alone.
///
/// # Errors
///
/// Returns a JavaScript `Error` when another call holds the value, as
/// [`read`] says.
pub fn write<'value, T>(
    shared: &'value RwLock<T>,
    callable: &'static str,
) -> Result<RwLockWriteGuard<'value, T>, JsValue> {
    shared
        .try_write()
        .map_err(|_| busy_resource_error(callable))
}

thread_local! {
    /// The resource that a class's `__bimetal_share` left for
    /// [`resource_from_host`]. wasm-bindgen gives Rust no typed access to the
    /// Rust value behind a `JsValue`.
    static SHARED: Cell<Option<Box<dyn Any>>> = const { Cell::new(None) };
}

/// Leave a resource for the call into Rust that is reading its host object.
pub fn share<T: 'static>(resource: &Resource<T>) {
    SHARED.set(Some(Box::new(resource.clone())));
}

#[inline(never)]
fn extract_shared_resource(value: &JsValue) -> Option<Box<dyn Any>> {
    let share = Reflect::get(value, &JsValue::from("__bimetal_share"))
        .ok()?
        .dyn_into::<Function>()
        .ok()?;
    share.call0(value).ok()?;
    SHARED.take()
}

#[cold]
#[inline(never)]
fn wrong_resource_error(parameter: &Parameter, name: &'static str) -> JsValue {
    argument_error(&parameter.javascript_message(&format!("must be a {name}")))
}

/// Reach the resource behind a JavaScript argument through `reach`, such as
/// [`Resource::get`], for the call that `parameter` names, and note it in
/// `reached`.
///
/// # Errors
///
/// Returns a JavaScript `TypeError` that names the parameter when the
/// argument is not an object of the resource's class, and an `Error` when the
/// call reached it already or `reach` fails, such as on a closed resource.
pub fn resource_from_host<T: HostResource, R>(
    value: JsValue,
    parameter: &Parameter,
    reached: &mut ReachedResources,
    reach: impl FnOnce(&Resource<T>, &'static str) -> Result<R, ResourceError>,
) -> Result<R, JsValue> {
    let shared = extract_shared_resource(&value)
        .ok_or_else(|| wrong_resource_error(parameter, parameter::resource_name::<T>()))?;
    let resource = shared
        .downcast::<Resource<T>>()
        .map_err(|_| wrong_resource_error(parameter, parameter::resource_name::<T>()))?;
    let callable = parameter.callable;
    reached
        .add(&resource, callable)
        .and_then(|()| reach(&resource, callable))
        .map_err(|error| resource_runtime_error(&error))
}

/// Reach the resource behind a JavaScript argument that may be `null` or
/// `undefined`, as [`resource_from_host`] does.
///
/// # Errors
///
/// Returns the errors of [`resource_from_host`].
pub fn optional_resource_from_host<T: HostResource, R>(
    value: JsValue,
    parameter: &Parameter,
    reached: &mut ReachedResources,
    reach: impl FnOnce(&Resource<T>, &'static str) -> Result<R, ResourceError>,
) -> Result<Option<R>, JsValue> {
    if value.is_null() || value.is_undefined() {
        return Ok(None);
    }
    resource_from_host(value, parameter, reached, reach).map(Some)
}

/// A JavaScript function, which a callback may keep because `wasm32` has one
/// thread.
struct SingleThreaded(Function);

// SAFETY: a Wasm module without threads never moves a value to another thread,
// and the addon, which has threads, does not use this type.
unsafe impl Send for SingleThreaded {}
// SAFETY: as above.
unsafe impl Sync for SingleThreaded {}

#[cold]
#[inline(never)]
fn not_a_function_error(parameter: &Parameter) -> JsValue {
    argument_error(&parameter.javascript_message("must be a function"))
}

/// Keep a JavaScript function as a [`Callback`].
///
/// # Errors
///
/// Returns a JavaScript `TypeError` that names the parameter when the
/// argument is not a function.
pub fn callback_from_host<A, R>(
    value: JsValue,
    parameter: &Parameter,
) -> Result<Callback<A, R>, JsValue>
where
    A: Serialize + 'static,
    R: DeserializeOwned + ContractType + 'static,
{
    let function = value
        .dyn_into::<Function>()
        .map_err(|_| not_a_function_error(parameter))?;
    let function = SingleThreaded(function);
    Ok(Callback::new(move |arguments: A| {
        call_javascript(&function.0, &arguments)
            .map_err(|error| CallbackError::new(exception_text(&error)))
    }))
}

#[inline(never)]
fn apply_js_function(function: &Function, arguments: JsValue) -> Result<JsValue, JsValue> {
    // A tuple of no items serializes as `null`.
    let arguments: Array = if arguments.is_null() || arguments.is_undefined() {
        Array::new()
    } else {
        arguments.unchecked_into()
    };
    Reflect::apply(function, &JsValue::UNDEFINED, &arguments)
}

#[cold]
#[inline(never)]
fn callback_rule_error(violation: &ValueError) -> JsValue {
    runtime_error(violation)
}

/// Call a JavaScript function with the items of the tuple `arguments`.
fn call_javascript<A: Serialize, R: DeserializeOwned + ContractType>(
    function: &Function,
    arguments: &A,
) -> Result<R, JsValue> {
    let arguments = encode_to_js(arguments)?;
    let result = apply_js_function(function, arguments)?;
    let mut out: Result<R, Option<WireError>> = Err(None);
    let encoded = decode_wire_bytes(&result, &mut |reader| {
        out = js_wire::from_reader(reader).map_err(Some);
    });
    let decoded = match out {
        Ok(decoded) => {
            if (encoded & WIRE_HAS_THROWN) != 0 {
                clear_thrown_wire();
            }
            decoded
        }
        Err(error) => return Err(finish_callback_decode_err(encoded, error)),
    };
    if R::HAS_RULES {
        rules::checked(decoded).map_err(|violation| callback_rule_error(&violation))
    } else {
        Ok(decoded)
    }
}

/// Return what `String(error)` says of a JavaScript exception, or its message
/// when it is not an object that can say.
#[cold]
#[inline(never)]
fn exception_text(error: &JsValue) -> String {
    let message = Reflect::get(error, &JsValue::from("message")).ok();
    message
        .and_then(|message| message.as_string())
        .or_else(|| error.as_string())
        .unwrap_or_else(|| "the JavaScript function threw".to_owned())
}
