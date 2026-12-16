//! The handles of one Node.js environment: [`Env`], and the calls into Rust
//! that it makes.
//!
//! Node.js calls Rust on the environment's JavaScript thread, inside a handle
//! scope that it opens for the call, including the calls of thread-safe
//! functions. An [`Env`] and each [`Value`] carry that scope's lifetime and
//! never leave the thread, so safe code cannot keep a handle that Node.js
//! has released.

use std::array;
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::marker::PhantomData;
use std::sync::OnceLock;
use std::{mem, ptr, slice};

use bimetal_ir::typescript_names;
use napi_sys as sys;

use super::courier::Station;
use super::error::Error;
use super::value::{Element, Value};
use crate::convert::js_wire::WireError;
use crate::runtime::executor;

/// Call the Node-API function `$function` with the environment `$env`, an
/// [`Env`], and the remaining arguments, and check its status.
///
/// With `-> out`, the function also takes a pointer to a zeroed local last,
/// and the call returns what Node-API wrote there; with `-> value`, it
/// returns that handle as a [`Value`].
macro_rules! napi {
    ($env:expr, $function:ident($($argument:expr),* $(,)?)) => {{
        let env: $crate::runtime::node::Env<'_> = $env;
        $crate::runtime::node::error::check(
            env.raw,
            // SAFETY: an `Env` exists only on its JavaScript thread while
            // Node.js keeps it live, and every other argument is a handle of
            // its current scope, a flag, a callback, or a pointer that stays
            // valid for as long as the function uses it.
            unsafe { ::napi_sys::$function(env.raw, $($argument),*) },
        )
    }};
    ($env:expr, $function:ident($($argument:expr),* $(,)?) -> out) => {{
        let mut out = <_ as $crate::runtime::node::env::Out>::NONE;
        napi!($env, $function($($argument,)* &mut out)).map(|()| out)
    }};
    ($env:expr, $function:ident($($argument:expr),* $(,)?) -> value) => {{
        let env: $crate::runtime::node::Env<'_> = $env;
        napi!(env, $function($($argument),*) -> out).map(|raw| env.value(raw))
    }};
}
pub(super) use napi;

/// What a Node-API function writes through its last pointer, for the
/// `-> out` of [`napi!`].
pub(super) trait Out: Copy {
    /// The zero or NULL that the local holds before the call.
    const NONE: Self;
}

impl Out for bool {
    const NONE: Self = false;
}

impl Out for f64 {
    const NONE: Self = 0.0;
}

impl Out for i32 {
    const NONE: Self = 0;
}

impl Out for u32 {
    const NONE: Self = 0;
}

impl Out for usize {
    const NONE: Self = 0;
}

impl<T> Out for *mut T {
    const NONE: Self = ptr::null_mut();
}

/// Load the Node-API functions from the running process, once per process,
/// and return whether they loaded. napi-sys panics when it cannot find them,
/// which leaves no Node-API function to throw an exception with.
pub(super) fn load_functions() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| {
        executor::catch(|| {
            // SAFETY: Node.js and Electron export the Node-API functions from
            // the process that loads the addon; no other thread calls them
            // before this, the first thing that the addon's module
            // initializer does.
            let library = unsafe { sys::setup() };
            // The functions stay loaded while the process runs.
            mem::forget(library);
        })
        .is_ok()
    })
}

/// Drop `value` without letting a panic in its destructor unwind into
/// Node.js.
pub(super) fn discard<T>(value: T) {
    let _ = executor::catch(|| drop(value));
}

/// One Node.js environment, during one call that Node.js makes into Rust.
#[derive(Clone, Copy)]
pub struct Env<'env> {
    pub(super) raw: sys::napi_env,
    scope: PhantomData<&'env ()>,
}

/// Size in bytes of the fixed shared wire `ArrayBuffer`.
const INITIAL_WIRE_CAPACITY: usize = 65_536;

/// Persistent `ArrayBuffer` backing store kept alive by a `napi_ref` in [`State`].
#[derive(Clone, Copy)]
struct WireBuffer {
    reference: sys::napi_ref,
    data: *mut u8,
    capacity: usize,
}

/// Restores [`State::wire_busy`] when a wire crossing returns or unwinds.
struct WireBusyGuard<'state> {
    busy: &'state Cell<bool>,
    previous: bool,
}

impl<'state> WireBusyGuard<'state> {
    fn enter(busy: &'state Cell<bool>) -> Self {
        let previous = busy.replace(true);
        Self { busy, previous }
    }
}

impl Drop for WireBusyGuard<'_> {
    fn drop(&mut self) {
        self.busy.set(self.previous);
    }
}

/// The values that conversions use in every call, which one environment
/// keeps from its module initializer on, and each class's constructor.
pub(crate) struct State {
    /// Compiled `js_wire.js` codec entrypoints (`encode`, `decode`, `finishThrown`).
    wire_encode: sys::napi_ref,
    wire_decode: sys::napi_ref,
    wire_finish_thrown: sys::napi_ref,
    /// Fixed 64 KiB shared `ArrayBuffer` used for non-reentrant binary wire crossings.
    wire_buffer: WireBuffer,
    /// Whether the shared `wire_buffer` is currently in use on the JS stack.
    wire_busy: Cell<bool>,
    /// The constructor of each class, keyed by its static descriptor address.
    pub(super) classes: HashMap<usize, sys::napi_ref>,
    /// The thread-safe function that carries jobs from other threads here.
    pub(super) station: Station,
}

/// A function that Node.js calls through Bimetal: an exported function, or a
/// resource's constructor, factory, or method.
pub type Callback = for<'call, 'env> fn(&'call CallInfo<'call, 'env>) -> Result<Value<'env>, Error>;

/// The arguments, the receiver, and the data of one call into Rust.
pub struct CallInfo<'call, 'env> {
    env: Env<'env>,
    info: sys::napi_callback_info,
    this: sys::napi_value,
    arguments: &'call [sys::napi_value],
}

/// Return the Node-API callback for a free function or factory of `arity`
/// arguments, unpacking exact arguments and data in one Node-API call.
pub(super) const fn function_trampoline(
    arity: usize,
) -> unsafe extern "C" fn(sys::napi_env, sys::napi_callback_info) -> sys::napi_value {
    trampoline_for::<false>(arity)
}

/// Return the Node-API callback for a resource method of `arity` arguments,
/// unpacking `this`, exact arguments, and data in one Node-API call.
pub(super) const fn method_trampoline(
    arity: usize,
) -> unsafe extern "C" fn(sys::napi_env, sys::napi_callback_info) -> sys::napi_value {
    trampoline_for::<true>(arity)
}

const fn trampoline_for<const WITH_THIS: bool>(
    arity: usize,
) -> unsafe extern "C" fn(sys::napi_env, sys::napi_callback_info) -> sys::napi_value {
    match arity {
        0 => trampoline::<0, WITH_THIS>,
        1 => trampoline::<1, WITH_THIS>,
        2 => trampoline::<2, WITH_THIS>,
        3 => trampoline::<3, WITH_THIS>,
        4 => trampoline::<4, WITH_THIS>,
        5 => trampoline::<5, WITH_THIS>,
        6 => trampoline::<6, WITH_THIS>,
        7 => trampoline::<7, WITH_THIS>,
        8 => trampoline::<8, WITH_THIS>,
        _ => trampoline_many::<WITH_THIS>,
    }
}

/// The Node-API callback for [`Callback`]s with `ARGS` fixed arguments,
/// unpacking `data`, optional `this`, and exact `ARGS` in one call.
unsafe extern "C" fn trampoline<const ARGS: usize, const WITH_THIS: bool>(
    env: sys::napi_env,
    info: sys::napi_callback_info,
) -> sys::napi_value {
    // SAFETY: Node.js calls a callback on the environment's thread, with a
    // scope open until it returns.
    let env = unsafe { Env::new(env) };
    env.run(|| {
        let mut count = ARGS;
        let mut arguments = [ptr::null_mut(); ARGS];
        let mut this = ptr::null_mut();
        let mut data = ptr::null_mut();
        let (argc_ptr, argv_ptr) = if ARGS == 0 {
            (ptr::null_mut(), ptr::null_mut())
        } else {
            (&raw mut count, arguments.as_mut_ptr())
        };
        let this_ptr = if WITH_THIS {
            &raw mut this
        } else {
            ptr::null_mut()
        };
        napi!(
            env,
            napi_get_cb_info(info, argc_ptr, argv_ptr, this_ptr, &mut data)
        )?;
        let call = CallInfo {
            env,
            info,
            this,
            arguments: &arguments,
        };
        // SAFETY: Bimetal defines every function and method with a pointer to
        // a `Callback` in a static as its data.
        let callback = unsafe { *data.cast::<Callback>() };
        callback(&call)
    })
}

/// Fallback trampoline for exports with more than 8 arguments; `CallInfo::arguments`
/// reads the argument list directly.
unsafe extern "C" fn trampoline_many<const WITH_THIS: bool>(
    env: sys::napi_env,
    info: sys::napi_callback_info,
) -> sys::napi_value {
    // SAFETY: Node.js calls a callback on the environment's thread, with a
    // scope open until it returns.
    let env = unsafe { Env::new(env) };
    env.run(|| {
        let mut this = ptr::null_mut();
        let mut data = ptr::null_mut();
        let this_ptr = if WITH_THIS {
            &raw mut this
        } else {
            ptr::null_mut()
        };
        napi!(
            env,
            napi_get_cb_info(info, ptr::null_mut(), ptr::null_mut(), this_ptr, &mut data)
        )?;
        let call = CallInfo {
            env,
            info,
            this,
            arguments: &[],
        };
        // SAFETY: Bimetal defines every function and method with a pointer to
        // a `Callback` in a static as its data.
        let callback = unsafe { *data.cast::<Callback>() };
        callback(&call)
    })
}

impl<'call, 'env> CallInfo<'call, 'env> {
    /// Unpack only the receiver `this` of `info` (used by class constructors,
    /// whose argument count varies).
    pub(super) fn unpack_receiver(
        env: Env<'env>,
        info: sys::napi_callback_info,
    ) -> Result<CallInfo<'static, 'env>, Error> {
        let mut this = ptr::null_mut();
        napi!(
            env,
            napi_get_cb_info(
                info,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut this,
                ptr::null_mut()
            )
        )?;
        Ok(CallInfo {
            env,
            info,
            this,
            arguments: &[],
        })
    }

    /// The environment that makes the call.
    #[must_use]
    pub fn env(&self) -> Env<'env> {
        self.env
    }

    /// The first `N` arguments, with `undefined` for each that the caller
    /// left out.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Pending`] when Node-API cannot read them.
    pub fn arguments<const N: usize>(&self) -> Result<[Value<'env>; N], Error> {
        if N == 0 {
            return Ok(array::from_fn(|_| self.env.undefined()));
        }
        if self.arguments.len() == N {
            return Ok(array::from_fn(|index| {
                let raw = self.arguments[index];
                if raw.is_null() {
                    self.env.undefined()
                } else {
                    self.env.value(raw)
                }
            }));
        }
        let mut count = N;
        let mut raw = [ptr::null_mut(); N];
        napi!(
            self.env,
            napi_get_cb_info(
                self.info,
                &mut count,
                raw.as_mut_ptr(),
                ptr::null_mut(),
                ptr::null_mut()
            )
        )?;
        Ok(raw.map(|raw| {
            if raw.is_null() {
                self.env.undefined()
            } else {
                self.env.value(raw)
            }
        }))
    }

    /// The call's receiver, `this`.
    pub(super) fn receiver(&self) -> Result<Value<'env>, Error> {
        if !self.this.is_null() {
            return Ok(self.env.value(self.this));
        }
        let mut this = ptr::null_mut();
        napi!(
            self.env,
            napi_get_cb_info(
                self.info,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut this,
                ptr::null_mut()
            )
        )?;
        Ok(self.env.value(this))
    }
}

impl<'env> Env<'env> {
    /// Wrap a live environment.
    ///
    /// # Safety
    ///
    /// `raw` must be an environment that Node.js keeps live, on this thread,
    /// for all of `'env`, inside a handle scope that lasts as long.
    pub(super) unsafe fn new(raw: sys::napi_env) -> Self {
        Self {
            raw,
            scope: PhantomData,
        }
    }

    /// Return a handle of this environment's scope.
    pub(super) fn value(self, raw: sys::napi_value) -> Value<'env> {
        Value { env: self, raw }
    }

    /// Run `call` as the body of a call from Node.js, and return its value,
    /// or `NULL` after throwing its error or its panic. An exception that is
    /// pending already stays, and nothing is thrown over it.
    pub(super) fn run(self, call: impl FnOnce() -> Result<Value<'env>, Error>) -> sys::napi_value {
        match executor::catch_error(call, Error::panic) {
            Ok(value) if !self.pending() => value.raw,
            Ok(_) => ptr::null_mut(),
            Err(error) => {
                self.throw(error);
                ptr::null_mut()
            }
        }
    }

    /// Throw `error`, unless an exception is pending already.
    pub(super) fn throw(self, error: Error) {
        if self.pending() {
            return;
        }
        if let Ok(exception) = self.exception(error) {
            // A failure leaves its own exception pending.
            let _ = napi!(self, napi_throw(exception.raw));
        }
    }

    /// Return the JavaScript value of `error`, taking the pending exception
    /// for [`Error::Pending`].
    pub(super) fn exception(self, error: Error) -> Result<Value<'env>, Error> {
        match error {
            Error::Pending => napi!(self, napi_get_and_clear_last_exception() -> value),
            Error::Type(message) => {
                let message = self.string(&message)?;
                napi!(self, napi_create_type_error(ptr::null_mut(), message.raw) -> value)
            }
            Error::Range(message) => {
                let message = self.string(&message)?;
                napi!(self, napi_create_range_error(ptr::null_mut(), message.raw) -> value)
            }
            Error::Message(message) => {
                let message = self.string(&message)?;
                napi!(self, napi_create_error(ptr::null_mut(), message.raw) -> value)
            }
            Error::Contract {
                code,
                message,
                details,
            } => {
                let payload = self.object()?;
                payload.set_property(
                    self.string(typescript_names::ERROR_CODE_PROPERTY)?,
                    self.string(code)?,
                )?;
                payload.set_named(c"message", self.string(&message)?)?;
                if let Some(details) = details {
                    payload.set_property(
                        self.string(typescript_names::ERROR_DETAILS_PROPERTY)?,
                        self.string(&details)?,
                    )?;
                }
                Ok(payload)
            }
        }
    }

    /// Take the pending exception, if one is pending.
    pub(crate) fn take_exception(self) -> Option<Value<'env>> {
        if !self.pending() {
            return None;
        }
        self.exception(Error::Pending).ok()
    }

    /// Return whether an exception is pending.
    pub(crate) fn pending(self) -> bool {
        napi!(self, napi_is_exception_pending() -> out).is_ok_and(|pending| pending)
    }

    /// Return `undefined`.
    ///
    /// # Panics
    ///
    /// Never: Node-API returns `undefined` for any live environment.
    #[must_use]
    pub fn undefined(self) -> Value<'env> {
        napi!(self, napi_get_undefined() -> value)
            .expect("Node-API returns undefined for a live environment")
    }

    pub(crate) fn null(self) -> Result<Value<'env>, Error> {
        napi!(self, napi_get_null() -> value)
    }

    /// Return a JavaScript boolean.
    ///
    /// # Errors
    ///
    /// Returns the error of Node-API, which is pending.
    pub fn boolean(self, value: bool) -> Result<Value<'env>, Error> {
        napi!(self, napi_get_boolean(value) -> value)
    }

    pub(crate) fn number(self, value: f64) -> Result<Value<'env>, Error> {
        napi!(self, napi_create_double(value) -> value)
    }

    pub(crate) fn int32(self, value: i32) -> Result<Value<'env>, Error> {
        napi!(self, napi_create_int32(value) -> value)
    }

    pub(crate) fn uint32(self, value: u32) -> Result<Value<'env>, Error> {
        napi!(self, napi_create_uint32(value) -> value)
    }

    pub(crate) fn string(self, value: &str) -> Result<Value<'env>, Error> {
        napi!(
            self,
            napi_create_string_utf8(value.as_ptr().cast::<c_char>(), length(value)) -> value
        )
    }

    pub(crate) fn bigint_i64(self, value: i64) -> Result<Value<'env>, Error> {
        napi!(self, napi_create_bigint_int64(value) -> value)
    }

    pub(crate) fn bigint_u64(self, value: u64) -> Result<Value<'env>, Error> {
        napi!(self, napi_create_bigint_uint64(value) -> value)
    }

    /// Return a new plain object.
    pub(crate) fn object(self) -> Result<Value<'env>, Error> {
        napi!(self, napi_create_object() -> value)
    }

    pub(crate) fn array_with_length(self, length: usize) -> Result<Value<'env>, Error> {
        napi!(self, napi_create_array_with_length(length) -> value)
    }

    /// Decode an outbound binary wire payload in JavaScript, reusing the
    /// environment's fixed 64 KiB shared `ArrayBuffer` when idle and large
    /// enough, or passing a one-shot `Uint8Array` when nested or oversized.
    pub(crate) fn wire_decode(self, bytes: &[u8]) -> Result<Value<'env>, Error> {
        let state = self.state()?;
        if state.wire_busy.get() || bytes.len() > state.wire_buffer.capacity {
            let array = self.typed_array(bytes)?;
            return self
                .reference(state.wire_decode)?
                .call(self.undefined(), [array]);
        }
        let _busy = WireBusyGuard::enter(&state.wire_busy);
        if !bytes.is_empty() {
            // SAFETY: `wire_buffer.data` is backed by the fixed `ArrayBuffer`
            // kept by `wire_buffer.reference`, `bytes.len() <= capacity`, and
            // `wire_busy` prevents nested calls from writing into it.
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), state.wire_buffer.data, bytes.len());
            }
        }
        let length = u32::try_from(bytes.len())
            .map_err(|_| Error::Message("wire payload exceeds 4 GiB".to_owned()))?;
        self.reference(state.wire_decode)?
            .call(self.undefined(), [self.uint32(length)?])
    }

    /// Encode a JavaScript value into the shared binary wire buffer (or a
    /// temporary `Uint8Array` on overflow or re-entrancy) and run `read` on
    /// the resulting byte slice without copying.
    pub(crate) fn wire_encode_and_read<R>(
        self,
        value: Value<'env>,
        read: impl FnOnce(&[u8]) -> Result<R, WireError>,
    ) -> Result<R, Error> {
        let state = self.state()?;
        let _busy = WireBusyGuard::enter(&state.wire_busy);
        let result = self
            .reference(state.wire_encode)?
            .call(self.undefined(), [value])?;
        if let Some(length) = result.try_u32()? {
            let buffer = state.wire_buffer;
            let length = length as usize;
            if length > buffer.capacity {
                return Err(Error::Message(
                    "wire encoder returned length beyond buffer capacity".to_owned(),
                ));
            }
            // SAFETY: `buffer.data` is backed by the fixed `ArrayBuffer` kept
            // by `buffer.reference`, `wire_busy` prevented nested writes into
            // it, and `read` is pure Rust deserialization.
            let bytes = unsafe { slice::from_raw_parts(buffer.data, length) };
            return read(bytes).map_err(Error::from);
        }
        let (payload, has_thrown) = if result.is_array()? {
            (result.element(0)?, true)
        } else {
            (result, false)
        };
        let decoded = if let Some(length) = payload.try_u32()? {
            let buffer = state.wire_buffer;
            let length = length as usize;
            if length > buffer.capacity {
                if has_thrown {
                    let _ = self.finish_thrown_wire(state, -1);
                }
                return Err(Error::Message(
                    "wire encoder returned length beyond buffer capacity".to_owned(),
                ));
            }
            // SAFETY: `buffer.data` is backed by the fixed `ArrayBuffer` kept
            // by `buffer.reference`, `wire_busy` prevented nested writes into
            // it, and `read` is pure Rust deserialization.
            let bytes = unsafe { slice::from_raw_parts(buffer.data, length) };
            read(bytes)
        } else {
            let Some((kind, length, data)) = payload.typed_array()? else {
                if has_thrown {
                    let _ = self.finish_thrown_wire(state, -1);
                }
                return Err(Error::Message(
                    "wire encoder returned an unexpected result".to_owned(),
                ));
            };
            if kind != u8::TYPE {
                if has_thrown {
                    let _ = self.finish_thrown_wire(state, -1);
                }
                return Err(Error::Message(
                    "wire encoder returned a non-byte typed array".to_owned(),
                ));
            }
            // SAFETY: `payload` is a live `Uint8Array` handle in this scope,
            // and `read` runs no JavaScript that could detach its buffer.
            let bytes = unsafe { slice::from_raw_parts(data.cast::<u8>(), length) };
            read(bytes)
        };
        match decoded {
            Ok(value) => {
                if has_thrown {
                    self.finish_thrown_wire(state, -1)?;
                }
                Ok(value)
            }
            Err(error) => match error.into_kind() {
                crate::convert::js_wire::WireErrorKind::Thrown(id) => {
                    let rethrow_id = i32::try_from(id).unwrap_or(-1);
                    let thrown = self.finish_thrown_wire(state, rethrow_id)?;
                    let _ = napi!(self, napi_throw(thrown.raw));
                    Err(Error::Pending)
                }
                crate::convert::js_wire::WireErrorKind::Message(message) => {
                    if has_thrown {
                        let _ = self.finish_thrown_wire(state, -1);
                    }
                    Err(Error::Message(message))
                }
            },
        }
    }

    fn finish_thrown_wire(self, state: &State, rethrow_id: i32) -> Result<Value<'env>, Error> {
        self.reference(state.wire_finish_thrown)?
            .call(self.undefined(), [self.int32(rethrow_id)?])
    }

    fn create_wire_buffer(self, capacity: usize) -> Result<(Value<'env>, WireBuffer), Error> {
        let mut data = ptr::null_mut();
        let mut raw = ptr::null_mut();
        napi!(self, napi_create_arraybuffer(capacity, &mut data, &mut raw))?;
        let value = self.value(raw);
        let reference = self.keep(value)?;
        Ok((
            value,
            WireBuffer {
                reference,
                data: data.cast::<u8>(),
                capacity,
            },
        ))
    }

    /// Compile the script `source`, which this module writes, and return its
    /// value.
    fn compile(self, source: &str) -> Result<Value<'env>, Error> {
        let source = self.string(source)?;
        napi!(self, napi_run_script(source.raw) -> value)
    }

    /// Return a new plain typed array of `T`, never a Node.js `Buffer`, with
    /// a copy of `values`.
    pub(crate) fn typed_array<T: Element>(self, values: &[T]) -> Result<Value<'env>, Error> {
        let bytes = mem::size_of_val(values);
        let mut data = ptr::null_mut();
        let mut buffer = ptr::null_mut();
        napi!(self, napi_create_arraybuffer(bytes, &mut data, &mut buffer))?;
        if bytes > 0 {
            // SAFETY: Node-API allocated `bytes` writable bytes at `data` for
            // the new buffer, which nothing else references yet, and every
            // `Element` is a numeric primitive whose bytes are all
            // initialized.
            unsafe {
                ptr::copy_nonoverlapping(values.as_ptr().cast::<u8>(), data.cast::<u8>(), bytes);
            }
        }
        napi!(
            self,
            napi_create_typedarray(T::TYPE.0, values.len(), buffer, 0) -> value
        )
    }

    /// Return the value that `reference` holds.
    pub(super) fn reference(self, reference: sys::napi_ref) -> Result<Value<'env>, Error> {
        napi!(self, napi_get_reference_value(reference) -> value)
    }

    /// Keep `value` for as long as the environment lives.
    pub(super) fn keep(self, value: Value<'env>) -> Result<sys::napi_ref, Error> {
        napi!(self, napi_create_reference(value.raw, 1) -> out)
    }

    /// Start the state of this environment, which holds `classes`, with the
    /// compiled binary wire codec and its fixed 64 KiB shared `ArrayBuffer`.
    pub(super) fn start(self, classes: HashMap<usize, sys::napi_ref>) -> Result<(), Error> {
        let mut kept: Vec<sys::napi_ref> = Vec::with_capacity(4);
        let init = (|| {
            let (array_buffer, wire_buffer) = self.create_wire_buffer(INITIAL_WIRE_CAPACITY)?;
            kept.push(wire_buffer.reference);
            let script = format!(
                "(function (sharedBuffer) {{\n{}\n\
                 const codec = createWireCodec(() => sharedBuffer, null);\n\
                 return {{\n\
                   decode(arg) {{\n\
                     return typeof arg === \"number\" ? codec.decode(0, arg) : codec.decode(arg);\n\
                   }},\n\
                   encode: codec.encode,\n\
                   finishThrown: codec.finishThrown,\n\
                 }};\n\
                 }})",
                bimetal_ir::JS_WIRE_CODEC
            );
            let factory = self.compile(&script)?;
            let wire = factory.call(self.undefined(), [array_buffer])?;
            let wire_encode = wire.named(c"encode")?;
            let wire_decode = wire.named(c"decode")?;
            let wire_finish_thrown = wire.named(c"finishThrown")?;
            let mut keep = |value: Value<'env>| -> Result<sys::napi_ref, Error> {
                let reference = self.keep(value)?;
                kept.push(reference);
                Ok(reference)
            };
            let wire_encode = keep(wire_encode)?;
            let wire_decode = keep(wire_decode)?;
            let wire_finish_thrown = keep(wire_finish_thrown)?;
            let station = Station::start(self)?;
            Ok(State {
                wire_encode,
                wire_decode,
                wire_finish_thrown,
                wire_buffer,
                wire_busy: Cell::new(false),
                classes: HashMap::new(),
                station,
            })
        })();
        let mut state = match init {
            Ok(state) => state,
            Err(error) => {
                // SAFETY: every reference in `kept` and `classes` belongs to
                // this live environment on this thread and is deleted once.
                unsafe {
                    for reference in kept {
                        sys::napi_delete_reference(self.raw, reference);
                    }
                    for constructor in classes.into_values() {
                        sys::napi_delete_reference(self.raw, constructor);
                    }
                }
                return Err(error);
            }
        };
        state.classes = classes;
        let state = Box::into_raw(Box::new(state));
        let status = napi!(
            self,
            napi_set_instance_data(state.cast::<c_void>(), Some(drop_state), ptr::null_mut())
        );
        if status.is_err() {
            // SAFETY: Node-API did not take the box, which `into_raw` made.
            let state = unsafe { Box::from_raw(state) };
            // SAFETY: `self.raw` is a live environment on this thread.
            unsafe { release_state(self.raw, *state) };
        }
        status
    }

    /// Return the state of this environment.
    pub(crate) fn state(self) -> Result<&'env State, Error> {
        let data = napi!(self, napi_get_instance_data() -> out)?;
        if data.is_null() {
            return Err(Error::Message(
                "the Node.js addon was not initialized in this environment".to_owned(),
            ));
        }
        // SAFETY: `start` set the data to a `State`, which Node.js drops only
        // when the environment, and so `'env`, ends.
        Ok(unsafe { &*data.cast::<State>() })
    }
}

/// Drop the state of an environment that Node.js tears down.
unsafe extern "C" fn drop_state(env: sys::napi_env, data: *mut c_void, _hint: *mut c_void) {
    // SAFETY: `Env::start` gave Node.js this box, which Node.js returns once.
    let state = unsafe { Box::from_raw(data.cast::<State>()) };
    // SAFETY: Node.js runs the finalizer on the environment's thread while
    // `env` can still release its references.
    unsafe { release_state(env, *state) };
}

/// Release every Node-API reference held by `state`.
///
/// # Safety
///
/// Must run on `env`'s JavaScript thread while `env` is still valid for
/// `napi_delete_reference`.
unsafe fn release_state(env: sys::napi_env, state: State) {
    // SAFETY: every reference below belongs to `env` and is deleted once.
    unsafe {
        sys::napi_delete_reference(env, state.wire_encode);
        sys::napi_delete_reference(env, state.wire_decode);
        sys::napi_delete_reference(env, state.wire_finish_thrown);
        sys::napi_delete_reference(env, state.wire_buffer.reference);
        for constructor in state.classes.into_values() {
            sys::napi_delete_reference(env, constructor);
        }
    }
}

/// The length of a string as Node-API takes it.
pub(super) fn length(value: &str) -> isize {
    isize::try_from(value.len()).expect("a str holds at most isize::MAX bytes")
}
