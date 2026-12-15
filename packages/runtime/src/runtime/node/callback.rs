//! JavaScript functions that Rust calls.
//!
//! A call on the JavaScript thread, inside a synchronous export, calls the
//! function directly. A call from another thread, such as a Tokio worker that
//! runs an async export, hands its arguments to the JavaScript thread through
//! the environment's courier, and waits for the result.

use std::marker::PhantomData;
use std::sync::{Arc, mpsc};
use std::thread::{self, ThreadId};

use napi_sys as sys;

use super::courier::{Courier, Job};
use super::env::{self, Env, napi};
use super::error::Error;
use super::value::Value;
use crate::runtime::executor;
use crate::runtime::{Callback, CallbackError};

/// The handles of one JavaScript function.
#[derive(Clone, Copy)]
struct Function {
    /// The reference that keeps the JavaScript function alive.
    reference: sys::napi_ref,
    /// The environment that the JavaScript function belongs to.
    env: sys::napi_env,
}

// SAFETY: only the JavaScript thread that `Owner::thread` names, directly or
// through the courier, uses the reference and the environment; others copy handles.
unsafe impl Send for Function {}
// SAFETY: as for `Send`.
unsafe impl Sync for Function {}

/// The state behind a callback, whose last clone lets the function go.
struct Owner {
    courier: Courier,
    function: Function,
    thread: ThreadId,
}

impl Drop for Owner {
    fn drop(&mut self) {
        let function = self.function;
        // The JavaScript thread deletes the reference, at once and with no wake-up when
        // this is that thread; an environment that tears down first frees it anyway.
        if thread::current().id() == self.thread {
            if self.courier.is_live() {
                // SAFETY: this is the live environment's thread, and the reference is
                // this function's, which nothing else uses.
                unsafe { sys::napi_delete_reference(function.env, function.reference) };
            }
            return;
        }
        let release: Job = Box::new(move |env| {
            let function = function;
            // SAFETY: the job runs on the environment's thread, and the
            // reference is this function's, which nothing uses any more.
            unsafe { sys::napi_delete_reference(env.raw, function.reference) };
        });
        if let Err(job) = self.courier.post(release) {
            env::discard(job);
        }
    }
}

/// How one callback converts its values, on the JavaScript thread.
struct Conversions<A, R, P, D> {
    prepare: P,
    decode: D,
    signature: PhantomData<fn(&A) -> R>,
}

/// Positional arguments prepared to invoke a JavaScript callback directly
/// through `napi_call_function`.
pub(crate) struct PreparedArguments<'env> {
    inline: [sys::napi_value; 8],
    overflow: Vec<sys::napi_value>,
    count: usize,
    lifetime: PhantomData<Env<'env>>,
}

impl<'env> PreparedArguments<'env> {
    /// Zero positional arguments.
    pub(crate) const fn empty() -> Self {
        Self {
            inline: [std::ptr::null_mut(); 8],
            overflow: Vec::new(),
            count: 0,
            lifetime: PhantomData,
        }
    }

    /// Up to eight positional arguments stored inline without heap allocation.
    pub(crate) fn from_inline(items: [Option<Value<'env>>; 8], count: usize) -> Self {
        let mut inline = [std::ptr::null_mut(); 8];
        for (slot, item) in inline.iter_mut().zip(items.into_iter().take(count)) {
            *slot = item.expect("inline count matches populated entries").raw;
        }
        Self {
            inline,
            overflow: Vec::new(),
            count,
            lifetime: PhantomData,
        }
    }

    /// Unpack a wire-decoded JavaScript argument array (or `null` for `()`)
    /// into positional handles so callbacks always invoke through
    /// `napi_call_function` instead of reading `.apply`.
    pub(crate) fn from_js_array(arguments: Value<'env>) -> Result<Self, Error> {
        if arguments.is_nullish()? {
            return Ok(Self::empty());
        }
        let len = arguments.array_length()? as usize;
        if len <= 8 {
            let mut inline = [std::ptr::null_mut(); 8];
            for (index, slot) in inline.iter_mut().enumerate().take(len) {
                let index = u32::try_from(index).expect("inline index fits u32");
                *slot = arguments.element(index)?.raw;
            }
            return Ok(Self {
                inline,
                overflow: Vec::new(),
                count: len,
                lifetime: PhantomData,
            });
        }
        let mut overflow = Vec::with_capacity(len);
        for index in 0..len {
            let index = u32::try_from(index).expect("array length fits u32");
            overflow.push(arguments.element(index)?.raw);
        }
        Ok(Self {
            inline: [std::ptr::null_mut(); 8],
            overflow,
            count: len,
            lifetime: PhantomData,
        })
    }

    fn as_slice(&self) -> &[sys::napi_value] {
        if self.overflow.is_empty() {
            &self.inline[..self.count]
        } else {
            &self.overflow
        }
    }
}

/// Keep the JavaScript function `value` as a [`Callback`], which converts its
/// arguments with `prepare` and its result with `decode`.
pub(crate) fn callback<A, R, P, D>(
    value: Value<'_>,
    prepare: P,
    decode: D,
) -> Result<Callback<A, R>, Error>
where
    A: Send + 'static,
    R: Send + 'static,
    P: for<'call> Fn(Env<'call>, &A) -> Result<PreparedArguments<'call>, Error>
        + Send
        + Sync
        + 'static,
    D: Fn(Value<'_>) -> Result<R, Error> + Send + Sync + 'static,
{
    let env = value.env();
    let courier = env.state()?.station.courier();
    let owner = Owner {
        courier,
        function: Function {
            reference: env.keep(value)?,
            env: env.raw,
        },
        thread: thread::current().id(),
    };
    let conversions = Arc::new(Conversions {
        prepare,
        decode,
        signature: PhantomData,
    });
    Ok(Callback::new(move |arguments: A| {
        if !owner.courier.is_live() {
            return Err(closed());
        }
        let function = owner.function;
        if thread::current().id() == owner.thread {
            // SAFETY: this is the environment's thread, which is live, so it
            // runs Rust only inside a call that Node.js makes.
            let env = unsafe { Env::new(function.env) };
            return call(env, function, &conversions, &arguments);
        }
        let (reply, answer) = mpsc::channel();
        let conversions = Arc::clone(&conversions);
        let job: Job = Box::new(move |env| {
            let function = function;
            let result = executor::catch(|| call(env, function, &conversions, &arguments));
            // A caller that stopped waiting has nothing to hear.
            let _ = reply.send(result.unwrap_or_else(|panic| {
                Err(CallbackError::new(format!("Rust panicked: {panic}")))
            }));
            env::discard((arguments, conversions));
        });
        if let Err(job) = owner.courier.post(job) {
            env::discard(job);
            return Err(closed());
        }
        answer.recv().map_err(|_| closed())?
    }))
}

/// The error of a call after the JavaScript environment closed.
fn closed() -> CallbackError {
    CallbackError::new("the JavaScript environment closed")
}

/// Call the function on the JavaScript thread, inside its own handle scope.
fn call<A, R, P, D>(
    env: Env<'_>,
    function: Function,
    conversions: &Conversions<A, R, P, D>,
    arguments: &A,
) -> Result<R, CallbackError>
where
    P: for<'call> Fn(Env<'call>, &A) -> Result<PreparedArguments<'call>, Error>,
    D: Fn(Value<'_>) -> Result<R, Error>,
{
    let scope = napi!(env, napi_open_handle_scope() -> out).map_err(|error| failure(env, error))?;
    let result = (|| {
        let function = env.reference(function.reference)?;
        let arguments = (conversions.prepare)(env, arguments)?;
        let raw = arguments.as_slice();
        let result = napi!(
            env,
            napi_call_function(
                env.undefined().raw,
                function.raw,
                raw.len(),
                raw.as_ptr()
            ) -> value
        )?;
        (conversions.decode)(result)
    })()
    .map_err(|error| failure(env, error));
    let closed = napi!(env, napi_close_handle_scope(scope));
    env::discard(closed);
    result
}

/// Turn a failure of a call into text, taking the exception that it left
/// pending.
fn failure(env: Env<'_>, error: Error) -> CallbackError {
    match error {
        Error::Pending => {
            let text = env
                .take_exception()
                .and_then(|exception| exception_text(exception).ok());
            // Reading an exception can throw another, such as for one without
            // a prototype, which must not stay pending.
            discard_exception(env);
            CallbackError::new(text.unwrap_or_else(|| "the JavaScript function threw".to_owned()))
        }
        other => CallbackError::new(other.to_string()),
    }
}

/// Clear a pending exception, if there is one.
fn discard_exception(env: Env<'_>) {
    let _ = env.take_exception();
}

/// Return the `message` of an exception, or else its text.
fn exception_text(exception: Value<'_>) -> Result<String, Error> {
    match exception.named(c"message") {
        Ok(message) if !message.is_nullish()? => message.to_js_string(),
        _ => exception.to_js_string(),
    }
}
