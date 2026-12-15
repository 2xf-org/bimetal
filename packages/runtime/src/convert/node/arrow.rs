//! Arrow values on the Node.js addon, as the binary metadata and aligned
//! buffers of `arrow_wire` in arrays of `Uint8Array`s, matching the Wasm host.
//!
//! A stream crosses as an object of a class that the addon defines: a
//! returned stream's reader, with `next` and `close`, and the feed of a
//! stream parameter, which the generated JavaScript's `start` receives. Each
//! drops its Rust half when the garbage collector collects it. A pending
//! `asked()` leaves Node.js free to exit, as Rust's own pending calls keep it
//! running while Rust reads.

use super::boundary::{Parameter, runtime_error};
use crate::arrow::{ArrowValue, Parts, RecordBatchStream};
use crate::convert::arrow_wire::{self, Encoded, Feed, NEXT, Outgoing, WireParts};
use crate::ir::ArrowKind;
use crate::runtime::Resource;
use crate::runtime::executor::{self, Pace, Start};
use crate::runtime::node::{
    self, CallInfo, Class, ClassDescriptor, Env, Error, Method, Registration, Value,
};

/// Decode an Arrow argument: a `[meta, ...buffers]` array of `Uint8Array`s, or,
/// for a stream, the source that the generated JavaScript made.
///
/// # Errors
///
/// Returns a `TypeError` that names the parameter when the argument has the
/// wrong shape, and a JavaScript `Error` when its data is invalid.
pub fn arrow_from_host<T: ArrowValue>(value: Value<'_>, parameter: &Parameter) -> Result<T, Error> {
    if T::KIND == ArrowKind::Stream {
        let parts = Parts::Stream(stream_from_host(value, parameter)?);
        return T::from_parts(parts).map_err(|error| runtime_error(&error));
    }
    let parts = wire_parts_from_host(value, parameter)?;
    arrow_wire::decode(parts).map_err(|error| runtime_error(&error))
}

/// Encode an Arrow value as a `[meta, ...buffers]` array of `Uint8Array`s, or
/// a stream as the object that the generated JavaScript reads.
///
/// # Errors
///
/// Returns a JavaScript `Error` when the value cannot be encoded.
pub fn arrow_to_host<T: ArrowValue>(env: Env<'_>, value: T) -> Result<Value<'_>, Error> {
    match arrow_wire::encode(value).map_err(|error| runtime_error(&error))? {
        Encoded::Batches(parts) => wire_parts_to_host(env, &parts),
        Encoded::Stream { outgoing, schema } => {
            let reader = node::instance(env, ReaderObject(Resource::new(outgoing)))?;
            reader.set_named(c"schema", wire_parts_to_host(env, &schema)?)?;
            Ok(reader)
        }
    }
}

/// Read `[meta, ...buffers]` from JavaScript, copying each column buffer once
/// into 64-byte-aligned Arrow memory.
fn wire_parts_from_host(value: Value<'_>, parameter: &Parameter) -> Result<WireParts, Error> {
    let invalid = || Error::Type(parameter.javascript_message("must be an Arrow wire payload"));
    if !value.is_array()? {
        return Err(invalid());
    }
    let count = value.array_length()?;
    if count == 0 {
        return Err(invalid());
    }
    let meta = value
        .element(0)?
        .typed_array_values::<u8>()?
        .ok_or_else(invalid)?;
    let mut buffers = Vec::with_capacity((count - 1) as usize);
    for index in 1..count {
        let buffer = value.element(index)?.arrow_buffer()?.ok_or_else(invalid)?;
        buffers.push(buffer);
    }
    Ok(WireParts { meta, buffers })
}

/// Copy `[meta, ...buffers]` directly into fresh Node.js `Uint8Array`s.
fn wire_parts_to_host<'env>(env: Env<'env>, parts: &WireParts) -> Result<Value<'env>, Error> {
    let array = env.array_with_length(1 + parts.buffers.len())?;
    array.set_element(0, env.typed_array(&parts.meta)?)?;
    for (index, buffer) in parts.buffers.iter().enumerate() {
        let slot = u32::try_from(index + 1)
            .map_err(|_| Error::Message("too many Arrow buffers".to_owned()))?;
        array.set_element(slot, env.typed_array(buffer.as_slice())?)?;
    }
    Ok(array)
}

/// Read a stream argument: give its `start` a feed, into which it writes each
/// batch when Rust asks.
fn stream_from_host(value: Value<'_>, parameter: &Parameter) -> Result<RecordBatchStream, Error> {
    let env = value.env();
    let start = value.named(c"start")?;
    if !start.is_function()? {
        return Err(Error::Type(
            parameter.javascript_message("must be a stream source"),
        ));
    }
    let schema = wire_parts_from_host(value.named(c"schema")?, parameter)?;
    let (feed, stream) = Feed::new(schema).map_err(|error| runtime_error(&error))?;
    let feed = node::instance(env, FeedObject(feed))?;
    start.call(value, [feed])?;
    Ok(stream)
}

/// A returned stream, which JavaScript reads. Closing it drops the stream
/// once no read holds it.
struct ReaderObject(Resource<Outgoing>);

/// The class of [`ReaderObject`].
static READER: ClassDescriptor = ClassDescriptor::new::<ReaderObject>(
    "__bimetal_arrow_reader",
    None,
    &[],
    &[
        Method {
            name: "next",
            call: read_next,
            arity: 0,
        },
        Method {
            name: "close",
            call: close_reader,
            arity: 0,
        },
    ],
);

impl Class for ReaderObject {
    fn descriptor() -> &'static ClassDescriptor {
        &READER
    }
}

inventory::submit! { Registration::Class(&READER) }

/// Resolve with the next batch, or `null` at the end.
fn read_next<'env>(call: &CallInfo<'_, 'env>) -> Result<Value<'env>, Error> {
    static PACE: Pace = Pace::new();
    let held = call
        .this::<ReaderObject>()?
        .0
        .write_owned(NEXT)
        .map_err(|error| runtime_error(&error))?;
    node::awaitable(call.env(), Start::Caller(&PACE), async move {
        let mut outgoing = held.await;
        let batch = executor::catch_panic(outgoing.next(), |panic| format!("panic: {panic}")).await;
        if let Err(message) = &batch {
            outgoing.fail(message.clone());
        }
        let batch = batch.map_err(Error::Message)?;
        Ok(node::deferred(move |env| match batch {
            Some(parts) => wire_parts_to_host(env, &parts),
            None => env.null(),
        }))
    })
}

/// Drop the stream, once no read holds it.
fn close_reader<'env>(call: &CallInfo<'_, 'env>) -> Result<Value<'env>, Error> {
    call.this::<ReaderObject>()?.0.close();
    Ok(call.env().undefined())
}

/// The feed of a stream argument, which JavaScript writes.
struct FeedObject(Feed);

/// The class of [`FeedObject`].
static FEED: ClassDescriptor = ClassDescriptor::new::<FeedObject>(
    "__bimetal_arrow_feed",
    None,
    &[],
    &[
        Method {
            name: "asked",
            call: feed_asked,
            arity: 0,
        },
        Method {
            name: "write",
            call: feed_write,
            arity: 1,
        },
        Method {
            name: "finish",
            call: feed_finish,
            arity: 0,
        },
        Method {
            name: "fail",
            call: feed_fail,
            arity: 1,
        },
    ],
);

impl Class for FeedObject {
    fn descriptor() -> &'static ClassDescriptor {
        &FEED
    }
}

inventory::submit! { Registration::Class(&FEED) }

/// The argument of the feed's `write`, which only the generated JavaScript
/// calls.
const BATCH: Parameter = Parameter {
    callable: "RecordBatchStream.write",
    name: "batch",
};

/// Resolve with `true` when Rust asks for the next batch, or `false` once the
/// stream has dropped.
fn feed_asked<'env>(call: &CallInfo<'_, 'env>) -> Result<Value<'env>, Error> {
    static PACE: Pace = Pace::new();
    let asked = call.this::<FeedObject>()?.0.asked();
    node::unref_awaitable(call.env(), Start::Caller(&PACE), async move {
        let asked = asked.await;
        Ok(node::deferred(move |env| env.boolean(asked)))
    })
}

/// Write a batch as `[meta, ...buffers]`.
fn feed_write<'env>(call: &CallInfo<'_, 'env>) -> Result<Value<'env>, Error> {
    let [batch] = call.arguments()?;
    call.this::<FeedObject>()?
        .0
        .write(wire_parts_from_host(batch, &BATCH)?);
    Ok(call.env().undefined())
}

/// Write the end of the stream.
fn feed_finish<'env>(call: &CallInfo<'_, 'env>) -> Result<Value<'env>, Error> {
    call.this::<FeedObject>()?.0.finish();
    Ok(call.env().undefined())
}

/// End the stream with a failure, whose message is the argument.
fn feed_fail<'env>(call: &CallInfo<'_, 'env>) -> Result<Value<'env>, Error> {
    let [message] = call.arguments()?;
    call.this::<FeedObject>()?.0.fail(message.to_js_string()?);
    Ok(call.env().undefined())
}
