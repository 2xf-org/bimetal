//! Arrow values in the Wasm module, as the binary metadata and aligned buffers
//! of `arrow_wire` in arrays of `Uint8Array`s.
//!
//! A stream crosses as an object of closures, which JavaScript's garbage
//! collector frees: a returned stream's `next` and `close`, and the feed of a
//! stream parameter, which the generated JavaScript's `start` receives.

use std::rc::Rc;

use arrow_buffer::{Buffer, MutableBuffer};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::js_sys::{Array, Function, Object, Reflect, Uint8Array};

use super::arrow_wire::{self, Encoded, Feed, NEXT, Outgoing, WireParts};
use super::wasm::{Parameter, argument_error, promise, runtime_error};
use crate::arrow::{ArrowValue, Parts, RecordBatchStream};
use crate::ir::ArrowKind;
use crate::runtime::Resource;

#[inline(never)]
fn arrow_parts_from_host(
    kind: ArrowKind,
    value: JsValue,
    parameter: &Parameter,
) -> Result<Parts, JsValue> {
    if kind == ArrowKind::Stream {
        return Ok(Parts::Stream(stream_from_host(&value, parameter)?));
    }
    let parts = wire_parts_from_host(value, parameter)?;
    arrow_wire::decode_parts(parts).map_err(|error| runtime_error(&error))
}

/// Decode an Arrow argument: a `[meta, ...buffers]` array of `Uint8Array`s, or,
/// for a stream, the source that the generated JavaScript made.
///
/// # Errors
///
/// Returns a JavaScript `TypeError` that names the parameter when the
/// argument has the wrong shape, and an `Error` when its data is invalid.
pub fn arrow_from_host<T: ArrowValue>(value: JsValue, parameter: &Parameter) -> Result<T, JsValue> {
    let parts = arrow_parts_from_host(T::KIND, value, parameter)?;
    T::from_parts(parts).map_err(|error| runtime_error(&error))
}

#[inline(never)]
fn arrow_parts_to_host(parts: Parts) -> Result<JsValue, JsValue> {
    match arrow_wire::encode_parts(parts).map_err(|error| runtime_error(&error))? {
        Encoded::Batches(parts) => Ok(wire_parts_to_host(&parts)),
        Encoded::Stream { outgoing, schema } => Ok(stream_to_host(outgoing, &schema)),
    }
}

/// Encode an Arrow value as a `[meta, ...buffers]` array of `Uint8Array`s, or
/// a stream as the object that the generated JavaScript reads.
///
/// # Errors
///
/// Returns a JavaScript `Error` when the value cannot be encoded.
pub fn arrow_to_host<T: ArrowValue>(value: T) -> Result<JsValue, JsValue> {
    arrow_parts_to_host(value.into_parts())
}

/// Read `[meta, ...buffers]` from JavaScript, copying each column buffer once
/// into 64-byte-aligned Arrow memory.
fn wire_parts_from_host(value: JsValue, parameter: &Parameter) -> Result<WireParts, JsValue> {
    let invalid = || argument_error(&parameter.javascript_message("must be an Arrow wire payload"));
    let array = value.dyn_into::<Array>().map_err(|_| invalid())?;
    let count = array.length();
    if count == 0 {
        return Err(invalid());
    }
    let meta = array
        .get(0)
        .dyn_into::<Uint8Array>()
        .map_err(|_| invalid())?
        .to_vec();
    let mut buffers = Vec::with_capacity((count - 1) as usize);
    for index in 1..count {
        let bytes = array
            .get(index)
            .dyn_into::<Uint8Array>()
            .map_err(|_| invalid())?;
        buffers.push(copy_arrow_buffer(&bytes));
    }
    Ok(WireParts { meta, buffers })
}

/// Copy a JavaScript `Uint8Array` directly into a 64-byte-aligned Arrow buffer.
fn copy_arrow_buffer(bytes: &Uint8Array) -> Buffer {
    let length = bytes.byte_length() as usize;
    if length == 0 {
        return Buffer::from(MutableBuffer::new(0));
    }
    let mut buffer = MutableBuffer::from_len_zeroed(length);
    bytes.copy_to(buffer.as_slice_mut());
    Buffer::from(buffer)
}

/// Copy `[meta, ...buffers]` directly out of Wasm memory into fresh `Uint8Array`s.
fn wire_parts_to_host(parts: &WireParts) -> JsValue {
    let count = u32::try_from(1 + parts.buffers.len()).expect("buffer count fits u32");
    let array = Array::new_with_length(count);
    array.set(0, Uint8Array::from(parts.meta.as_slice()).into());
    for (index, buffer) in parts.buffers.iter().enumerate() {
        let slot = u32::try_from(index + 1).expect("buffer index fits u32");
        array.set(slot, Uint8Array::from(buffer.as_slice()).into());
    }
    array.into()
}

/// Make the object through which JavaScript reads a returned stream: its
/// `schema`, `next()`, which resolves with each batch or `null` at the end,
/// and `close()`, which drops the stream once no read holds it.
fn stream_to_host(outgoing: Outgoing, schema: &WireParts) -> JsValue {
    let outgoing = Resource::new(outgoing);
    let reading = outgoing.clone();
    let next = Closure::<dyn FnMut() -> JsValue>::new(move || {
        let held = reading.write_owned(NEXT);
        promise(async move {
            let mut outgoing = held.map_err(|error| runtime_error(&error))?.await;
            match outgoing.next().await {
                Ok(Some(batch)) => Ok(wire_parts_to_host(&batch)),
                Ok(None) => Ok(JsValue::NULL),
                Err(message) => Err(runtime_error(&message)),
            }
        })
    });
    let close = Closure::<dyn FnMut()>::new(move || outgoing.close());
    object(&[
        ("schema", wire_parts_to_host(schema)),
        ("next", next.into_js_value()),
        ("close", close.into_js_value()),
    ])
}

/// The argument of the feed's `write`, which only the generated JavaScript
/// calls.
const BATCH: Parameter = Parameter {
    callable: "RecordBatchStream.write",
    name: "batch",
};

/// Read a stream argument: give its `start` a feed, into which it writes each
/// batch when Rust asks.
fn stream_from_host(value: &JsValue, parameter: &Parameter) -> Result<RecordBatchStream, JsValue> {
    let wrong_type = || argument_error(&parameter.javascript_message("must be a stream source"));
    let schema = Reflect::get(value, &JsValue::from("schema")).map_err(|_| wrong_type())?;
    let start = Reflect::get(value, &JsValue::from("start"))
        .ok()
        .and_then(|start| start.dyn_into::<Function>().ok())
        .ok_or_else(wrong_type)?;
    let (feed, stream) = Feed::new(wire_parts_from_host(schema, parameter)?)
        .map_err(|error| runtime_error(&error))?;
    let feed = Rc::new(feed);
    let asking = Rc::clone(&feed);
    let asked = Closure::<dyn FnMut() -> JsValue>::new(move || {
        let asked = asking.asked();
        promise(async move { Ok(JsValue::from(asked.await)) })
    });
    let writing = Rc::clone(&feed);
    let write =
        Closure::<dyn FnMut(JsValue)>::new(move |batch: JsValue| {
            match wire_parts_from_host(batch, &BATCH) {
                Ok(parts) => writing.write(parts),
                Err(error) => writing.fail(
                    error
                        .as_string()
                        .unwrap_or_else(|| "invalid Arrow batch payload".to_owned()),
                ),
            }
        });
    let finishing = Rc::clone(&feed);
    let finish = Closure::<dyn FnMut()>::new(move || finishing.finish());
    let fail = Closure::<dyn FnMut(String)>::new(move |message| feed.fail(message));
    let feed = object(&[
        ("asked", asked.into_js_value()),
        ("write", write.into_js_value()),
        ("finish", finish.into_js_value()),
        ("fail", fail.into_js_value()),
    ]);
    start.call1(value, &feed)?;
    Ok(stream)
}

/// Make a plain object with these properties.
fn object(properties: &[(&str, JsValue)]) -> JsValue {
    let object = Object::new();
    for (key, value) in properties {
        // Setting a property of a new plain object cannot fail.
        let _ = Reflect::set(&object, &JsValue::from(*key), value);
    }
    object.into()
}
