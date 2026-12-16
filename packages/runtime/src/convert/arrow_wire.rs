//! Arrow values as binary metadata plus raw column buffers for JavaScript hosts.
//!
//! Each value crosses as one metadata byte slice paired with its aligned column
//! buffers, avoiding FlatBuffers IPC framing on every call. Streams send their
//! schema once when opened and pass only batch metadata and buffers per batch.

use std::collections::HashMap;
use std::future::{self, Future};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll, ready};
#[cfg(not(target_arch = "wasm32"))]
use std::thread::{self, ThreadId};

use arrow_array::{Array, ArrayRef, RecordBatch, RecordBatchOptions};
use arrow_buffer::{Buffer, MutableBuffer};
use arrow_data::{ArrayData, ArrayDataBuilder};
use arrow_schema::{
    ArrowError, DataType, Field, FieldRef, IntervalUnit, Schema, SchemaRef, TimeUnit, UnionFields,
    UnionMode,
};
use futures_core::Stream;
use tokio::sync::{Mutex, mpsc};

#[cfg(any(test, feature = "node"))]
use crate::arrow::ArrowValue;
use crate::arrow::{self, Parts, RecordBatchStream};
#[cfg(not(target_arch = "wasm32"))]
use crate::runtime::executor;

/// Maximum nesting depth for Arrow schemas and arrays on the wire.
const MAX_DEPTH: usize = 64;

/// Type tags shared with `apps/cli/src/typescript/arrow.js`.
mod tag {
    pub(super) const NULL: u8 = 0;
    pub(super) const BOOLEAN: u8 = 1;
    pub(super) const INT8: u8 = 2;
    pub(super) const INT16: u8 = 3;
    pub(super) const INT32: u8 = 4;
    pub(super) const INT64: u8 = 5;
    pub(super) const UINT8: u8 = 6;
    pub(super) const UINT16: u8 = 7;
    pub(super) const UINT32: u8 = 8;
    pub(super) const UINT64: u8 = 9;
    pub(super) const FLOAT16: u8 = 10;
    pub(super) const FLOAT32: u8 = 11;
    pub(super) const FLOAT64: u8 = 12;
    pub(super) const UTF8: u8 = 13;
    pub(super) const LARGE_UTF8: u8 = 14;
    pub(super) const BINARY: u8 = 15;
    pub(super) const LARGE_BINARY: u8 = 16;
    pub(super) const FIXED_SIZE_BINARY: u8 = 17;
    pub(super) const UTF8_VIEW: u8 = 18;
    pub(super) const BINARY_VIEW: u8 = 19;
    pub(super) const DATE32: u8 = 20;
    pub(super) const DATE64: u8 = 21;
    pub(super) const TIME32: u8 = 22;
    pub(super) const TIME64: u8 = 23;
    pub(super) const TIMESTAMP: u8 = 24;
    pub(super) const DURATION: u8 = 25;
    pub(super) const INTERVAL: u8 = 26;
    pub(super) const DECIMAL: u8 = 27;
    pub(super) const LIST: u8 = 28;
    pub(super) const LARGE_LIST: u8 = 29;
    pub(super) const FIXED_SIZE_LIST: u8 = 30;
    pub(super) const STRUCT: u8 = 31;
    pub(super) const MAP: u8 = 32;
    pub(super) const DICTIONARY: u8 = 33;
    pub(super) const UNION: u8 = 34;
}

/// Dictionary payload encoding modes shared with `apps/cli/src/typescript/arrow.js`.
mod dict_mode {
    pub(super) const EMPTY: u8 = 0;
    pub(super) const SINGLE: u8 = 1;
    pub(super) const CHUNKED: u8 = 2;
    pub(super) const CACHED: u8 = 3;
}

/// Binary metadata paired with the raw buffers that an Arrow payload carries.
pub(super) struct WireParts {
    pub(super) meta: Vec<u8>,
    pub(super) buffers: Vec<Buffer>,
}

/// An Arrow value encoded for a JavaScript host.
pub(super) enum Encoded {
    /// Schema and every batch as metadata plus raw column buffers.
    Batches(WireParts),
    /// A stream whose schema crosses once and whose batches cross one by one.
    Stream {
        outgoing: Outgoing,
        schema: WireParts,
    },
}

/// Decode an Arrow value from its metadata and aligned column buffers.
///
/// # Errors
///
/// Returns an [`ArrowError`] when the wire metadata or any array fails validation.
#[cfg(any(test, feature = "node"))]
pub(super) fn decode<T: ArrowValue>(parts: WireParts) -> Result<T, ArrowError> {
    T::from_parts(decode_parts(parts)?)
}

#[cfg_attr(target_arch = "wasm32", inline(never))]
pub(super) fn decode_parts(parts: WireParts) -> Result<Parts, ArrowError> {
    let mut reader = Reader::new(&parts.meta, parts.buffers);
    let schema = Arc::new(reader.read_schema(0)?);
    let batch_count = reader.read_u32()? as usize;
    let mut batches = Vec::with_capacity(batch_count.min(reader.remaining_meta()));
    for _ in 0..batch_count {
        batches.push(reader.read_batch(&schema)?);
    }
    reader.finish()?;
    Ok(Parts::Batches { schema, batches })
}

/// Decode a standalone schema payload for a stream parameter.
///
/// # Errors
///
/// Returns an [`ArrowError`] when the wire schema is malformed.
pub(super) fn decode_schema(parts: WireParts) -> Result<SchemaRef, ArrowError> {
    let mut reader = Reader::new(&parts.meta, parts.buffers);
    let schema = Arc::new(reader.read_schema(0)?);
    reader.finish()?;
    Ok(schema)
}

/// Decode a single batch against a stream's previously decoded schema.
///
/// # Errors
///
/// Returns an [`ArrowError`] when the batch metadata or buffers are invalid.
pub(super) fn decode_batch(
    schema: &SchemaRef,
    parts: WireParts,
) -> Result<RecordBatch, ArrowError> {
    let mut reader = Reader::new(&parts.meta, parts.buffers);
    let batch = reader.read_batch(schema)?;
    reader.finish()?;
    Ok(batch)
}

/// Encode an Arrow value as binary metadata and column buffers, or as a stream.
///
/// # Errors
///
/// Returns an [`ArrowError`] when a data type cannot be represented on the wire.
#[cfg(any(test, feature = "node"))]
pub(super) fn encode<T: ArrowValue>(value: T) -> Result<Encoded, ArrowError> {
    encode_parts(value.into_parts())
}

#[cfg_attr(target_arch = "wasm32", inline(never))]
pub(super) fn encode_parts(parts: Parts) -> Result<Encoded, ArrowError> {
    Ok(match parts {
        Parts::Batches { schema, batches } => Encoded::Batches(encode_batches(&schema, &batches)?),
        Parts::Stream(stream) => Encoded::Stream {
            schema: encode_schema(stream.schema())?,
            outgoing: Outgoing::new(stream),
        },
    })
}

/// Encode a schema alone without batches.
fn encode_schema(schema: &Schema) -> Result<WireParts, ArrowError> {
    let mut writer = Writer::new();
    writer.write_schema(schema, 0)?;
    Ok(writer.finish())
}

/// Encode a schema and every batch of an in-memory value.
fn encode_batches(schema: &Schema, batches: &[RecordBatch]) -> Result<WireParts, ArrowError> {
    let mut writer = Writer::new();
    writer.write_schema(schema, 0)?;
    writer.write_u32(as_u32(batches.len(), "batch count")?);
    for batch in batches {
        writer.write_batch(batch)?;
    }
    Ok(writer.finish())
}

/// Encode one batch against a stream's known schema.
fn encode_batch(batch: &RecordBatch) -> Result<WireParts, ArrowError> {
    let mut writer = Writer::new();
    writer.write_batch(batch)?;
    Ok(writer.finish())
}

/// The callable that a read of a closed stream names.
pub(super) const NEXT: &str = "RecordBatchStream.next";

/// A returned stream, which JavaScript reads one batch at a time.
///
/// The source drops as soon as it ends or fails, and every later read ends,
/// or fails with the same message.
pub(super) struct Outgoing {
    /// The mutex only makes the stream `Sync`; callers hold `&mut self`.
    stream: StdMutex<Option<RecordBatchStream>>,
    failure: Option<String>,
}

impl Outgoing {
    fn new(stream: RecordBatchStream) -> Self {
        Self {
            stream: StdMutex::new(Some(stream)),
            failure: None,
        }
    }

    /// Read the next batch as wire parts, or `None` at the end.
    ///
    /// # Errors
    ///
    /// Returns the message of the failure that ended the stream.
    pub(super) async fn next(&mut self) -> Result<Option<WireParts>, String> {
        if let Some(message) = &self.failure {
            return Err(message.clone());
        }
        let Some(stream) = self.source() else {
            return Ok(None);
        };
        let batch = future::poll_fn(|context| Pin::new(&mut *stream).poll_next(context)).await;
        let Some(batch) = batch else {
            self.source().take();
            return Ok(None);
        };
        let encoded = batch.and_then(|batch| encode_batch(&batch));
        encoded.map(Some).map_err(|error| {
            let message = arrow::failure_message(error);
            self.fail(message.clone());
            message
        })
    }

    /// End the stream with `message`, unless it already failed, and drop its
    /// source.
    pub(super) fn fail(&mut self, message: String) {
        if self.failure.is_none() {
            let source = self.source().take();
            self.failure = Some(message);
            drop(source);
        }
    }

    fn source(&mut self) -> &mut Option<RecordBatchStream> {
        self.stream
            .get_mut()
            .expect("nothing locks the stream, so nothing poisons it")
    }
}

/// What JavaScript writes into a stream parameter.
enum Written {
    Batch(WireParts),
    End,
    Failed(String),
}

/// JavaScript's end of a stream parameter.
pub(super) struct Feed {
    asks: Arc<Mutex<mpsc::Receiver<()>>>,
    written: mpsc::UnboundedSender<Written>,
}

impl Feed {
    /// Make a feed and the stream of what JavaScript writes into it.
    ///
    /// # Errors
    ///
    /// Returns an [`ArrowError`] when `schema` is not a valid wire schema.
    pub(super) fn new(schema: WireParts) -> Result<(Self, RecordBatchStream), ArrowError> {
        let schema = decode_schema(schema)?;
        let (ask, asks) = mpsc::channel(1);
        let (write, written) = mpsc::unbounded_channel();
        let fed = Fed {
            schema: schema.clone(),
            ask: Some(ask),
            written,
            asked: false,
            #[cfg(not(target_arch = "wasm32"))]
            javascript: thread::current().id(),
        };
        let feed = Self {
            asks: Arc::new(Mutex::new(asks)),
            written: write,
        };
        Ok((feed, RecordBatchStream::new(schema, fed)))
    }

    /// Wait until Rust asks for the next batch, or `false` once dropped.
    pub(super) fn asked(&self) -> impl Future<Output = bool> + Send + 'static {
        let asks = Arc::clone(&self.asks);
        async move { asks.lock().await.recv().await.is_some() }
    }

    /// Write a batch as wire parts.
    pub(super) fn write(&self, batch: WireParts) {
        let _ = self.written.send(Written::Batch(batch));
    }

    /// Write the end of the stream.
    pub(super) fn finish(&self) {
        let _ = self.written.send(Written::End);
    }

    /// End the stream with a failure.
    pub(super) fn fail(&self, message: String) {
        let _ = self.written.send(Written::Failed(message));
    }
}

/// Rust's end of a [`Feed`].
struct Fed {
    schema: SchemaRef,
    ask: Option<mpsc::Sender<()>>,
    written: mpsc::UnboundedReceiver<Written>,
    asked: bool,
    #[cfg(not(target_arch = "wasm32"))]
    javascript: ThreadId,
}

impl Stream for Fed {
    type Item = Result<RecordBatch, ArrowError>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Some(ask) = &self.ask else {
            return Poll::Ready(None);
        };
        if !self.asked {
            let _ = ask.try_send(());
            self.asked = true;
        }
        let written = self.written.poll_recv(context);
        #[cfg(not(target_arch = "wasm32"))]
        if written.is_pending()
            && thread::current().id() == self.javascript
            && !executor::in_first_poll()
        {
            self.ask = None;
            return Poll::Ready(Some(Err(arrow::failure(arrow::READ_WITH_AWAIT.to_owned()))));
        }
        let batch = match ready!(written) {
            Some(Written::Batch(batch)) => {
                self.asked = false;
                return Poll::Ready(Some(decode_batch(&self.schema, batch)));
            }
            Some(Written::End) => None,
            Some(Written::Failed(message)) => Some(Err(arrow::failure(message))),
            None => Some(Err(arrow::failure(
                "the JavaScript source stopped without finishing".to_owned(),
            ))),
        };
        self.ask = None;
        Poll::Ready(batch)
    }
}

struct Writer {
    meta: Vec<u8>,
    buffers: Vec<Buffer>,
    dicts: Vec<ArrayData>,
}

impl Writer {
    fn new() -> Self {
        Self {
            meta: Vec::with_capacity(64),
            buffers: Vec::new(),
            dicts: Vec::new(),
        }
    }

    fn finish(self) -> WireParts {
        WireParts {
            meta: self.meta,
            buffers: self.buffers,
        }
    }

    fn write_u8(&mut self, value: u8) {
        self.meta.push(value);
    }

    fn write_i8(&mut self, value: i8) {
        self.meta.push(value.to_ne_bytes()[0]);
    }

    fn write_i32(&mut self, value: i32) {
        self.meta.extend_from_slice(&value.to_le_bytes());
    }

    fn write_u32(&mut self, mut value: u32) {
        while value >= 0x80 {
            self.meta.push((value as u8 & 0x7f) | 0x80);
            value >>= 7;
        }
        self.meta.push(value as u8);
    }

    fn write_str(&mut self, text: &str) -> Result<(), ArrowError> {
        self.write_u32(as_u32(text.len(), "string length")?);
        self.meta.extend_from_slice(text.as_bytes());
        Ok(())
    }

    fn write_metadata<K, V>(
        &mut self,
        len: usize,
        entries: impl Iterator<Item = (K, V)>,
    ) -> Result<(), ArrowError>
    where
        K: AsRef<str>,
        V: AsRef<str>,
    {
        self.write_u32(as_u32(len, "metadata length")?);
        for (key, value) in entries {
            self.write_str(key.as_ref())?;
            self.write_str(value.as_ref())?;
        }
        Ok(())
    }

    fn write_schema(&mut self, schema: &Schema, depth: usize) -> Result<(), ArrowError> {
        check_depth(depth)?;
        self.write_u32(as_u32(schema.fields().len(), "field count")?);
        for field in schema.fields() {
            self.write_field(field, depth + 1)?;
        }
        let metadata = schema.metadata();
        self.write_metadata(metadata.len(), metadata.iter())
    }

    fn write_field(&mut self, field: &Field, depth: usize) -> Result<(), ArrowError> {
        check_depth(depth)?;
        self.write_str(field.name())?;
        self.write_u8(u8::from(field.is_nullable()));
        self.write_data_type(
            field.data_type(),
            field.dict_is_ordered().unwrap_or(false),
            depth + 1,
        )?;
        let metadata = field.metadata();
        self.write_metadata(metadata.len(), metadata.iter())
    }

    fn write_data_type(
        &mut self,
        data_type: &DataType,
        dict_is_ordered: bool,
        depth: usize,
    ) -> Result<(), ArrowError> {
        check_depth(depth)?;
        match data_type {
            DataType::Null => self.write_u8(tag::NULL),
            DataType::Boolean => self.write_u8(tag::BOOLEAN),
            DataType::Int8 => self.write_u8(tag::INT8),
            DataType::Int16 => self.write_u8(tag::INT16),
            DataType::Int32 => self.write_u8(tag::INT32),
            DataType::Int64 => self.write_u8(tag::INT64),
            DataType::UInt8 => self.write_u8(tag::UINT8),
            DataType::UInt16 => self.write_u8(tag::UINT16),
            DataType::UInt32 => self.write_u8(tag::UINT32),
            DataType::UInt64 => self.write_u8(tag::UINT64),
            DataType::Float16 => self.write_u8(tag::FLOAT16),
            DataType::Float32 => self.write_u8(tag::FLOAT32),
            DataType::Float64 => self.write_u8(tag::FLOAT64),
            DataType::Utf8 => self.write_u8(tag::UTF8),
            DataType::LargeUtf8 => self.write_u8(tag::LARGE_UTF8),
            DataType::Binary => self.write_u8(tag::BINARY),
            DataType::LargeBinary => self.write_u8(tag::LARGE_BINARY),
            DataType::FixedSizeBinary(width) => {
                self.write_u8(tag::FIXED_SIZE_BINARY);
                self.write_i32(*width);
            }
            DataType::Utf8View => self.write_u8(tag::UTF8_VIEW),
            DataType::BinaryView => self.write_u8(tag::BINARY_VIEW),
            DataType::Date32 => self.write_u8(tag::DATE32),
            DataType::Date64 => self.write_u8(tag::DATE64),
            DataType::Time32(unit) => {
                self.write_u8(tag::TIME32);
                self.write_u8(time_unit_code(*unit));
            }
            DataType::Time64(unit) => {
                self.write_u8(tag::TIME64);
                self.write_u8(time_unit_code(*unit));
            }
            DataType::Timestamp(unit, timezone) => {
                self.write_u8(tag::TIMESTAMP);
                self.write_u8(time_unit_code(*unit));
                match timezone {
                    Some(tz) => {
                        self.write_u8(1);
                        self.write_str(tz)?;
                    }
                    None => self.write_u8(0),
                }
            }
            DataType::Duration(unit) => {
                self.write_u8(tag::DURATION);
                self.write_u8(time_unit_code(*unit));
            }
            DataType::Interval(unit) => {
                self.write_u8(tag::INTERVAL);
                self.write_u8(interval_unit_code(*unit));
            }
            DataType::Decimal32(precision, scale) => {
                self.write_u8(tag::DECIMAL);
                self.write_u8(4);
                self.write_u8(*precision);
                self.write_i8(*scale);
            }
            DataType::Decimal64(precision, scale) => {
                self.write_u8(tag::DECIMAL);
                self.write_u8(8);
                self.write_u8(*precision);
                self.write_i8(*scale);
            }
            DataType::Decimal128(precision, scale) => {
                self.write_u8(tag::DECIMAL);
                self.write_u8(16);
                self.write_u8(*precision);
                self.write_i8(*scale);
            }
            DataType::Decimal256(precision, scale) => {
                self.write_u8(tag::DECIMAL);
                self.write_u8(32);
                self.write_u8(*precision);
                self.write_i8(*scale);
            }
            DataType::List(field) => {
                self.write_u8(tag::LIST);
                self.write_field(field, depth + 1)?;
            }
            DataType::LargeList(field) => {
                self.write_u8(tag::LARGE_LIST);
                self.write_field(field, depth + 1)?;
            }
            DataType::FixedSizeList(field, size) => {
                self.write_u8(tag::FIXED_SIZE_LIST);
                self.write_i32(*size);
                self.write_field(field, depth + 1)?;
            }
            DataType::Struct(fields) => {
                self.write_u8(tag::STRUCT);
                self.write_u32(as_u32(fields.len(), "struct field count")?);
                for field in fields {
                    self.write_field(field, depth + 1)?;
                }
            }
            DataType::Map(field, keys_sorted) => {
                self.write_u8(tag::MAP);
                self.write_u8(u8::from(*keys_sorted));
                self.write_field(field, depth + 1)?;
            }
            DataType::Dictionary(key, value) => {
                self.write_u8(tag::DICTIONARY);
                self.write_u8(u8::from(dict_is_ordered));
                self.write_data_type(key, false, depth + 1)?;
                self.write_data_type(value, false, depth + 1)?;
            }
            DataType::Union(fields, mode) => {
                self.write_u8(tag::UNION);
                self.write_u8(match mode {
                    UnionMode::Sparse => 0,
                    UnionMode::Dense => 1,
                });
                self.write_u32(as_u32(fields.len(), "union field count")?);
                for (type_id, field) in fields.iter() {
                    self.write_i8(type_id);
                    self.write_field(field, depth + 1)?;
                }
            }
            other => {
                return Err(ArrowError::NotYetImplemented(format!(
                    "Arrow data type {other} is not supported on JavaScript hosts"
                )));
            }
        }
        Ok(())
    }

    fn write_batch(&mut self, batch: &RecordBatch) -> Result<(), ArrowError> {
        self.write_u32(as_u32(batch.num_rows(), "row count")?);
        for column in batch.columns() {
            self.write_array_data(&column.to_data(), 0)?;
        }
        Ok(())
    }

    fn write_array_data(&mut self, data: &ArrayData, depth: usize) -> Result<(), ArrowError> {
        check_depth(depth)?;
        let len = data.len();
        let offset = data.offset();
        let data_type = data.data_type();

        self.write_u32(as_u32(len, "array length")?);
        let null_count = match data_type {
            DataType::Union(_, _) => 0,
            DataType::Null => len,
            _ => data.null_count(),
        };
        self.write_u32(as_u32(null_count, "null count")?);

        if matches!(data_type, DataType::Null | DataType::Union(_, _)) || null_count == 0 {
            self.write_u8(0);
        } else if let Some(nulls) = data.nulls() {
            self.write_u8(1);
            self.buffers
                .push(slice_bitmap(nulls.buffer(), nulls.offset(), len));
        } else {
            self.write_u8(0);
        }

        match data_type {
            DataType::Null => {}
            DataType::Boolean => {
                self.buffers
                    .push(slice_bitmap(&data.buffers()[0], offset, len));
            }
            other if fixed_byte_width(other).is_some() => {
                let width = fixed_byte_width(other).expect("checked is_some above");
                self.buffers
                    .push(data.buffers()[0].slice_with_length(offset * width, len * width));
            }
            DataType::Utf8 | DataType::Binary => {
                let (offsets, start, end) = slice_i32_offsets(&data.buffers()[0], offset, len)?;
                self.buffers.push(offsets);
                self.buffers
                    .push(data.buffers()[1].slice_with_length(start, end - start));
            }
            DataType::LargeUtf8 | DataType::LargeBinary => {
                let (offsets, start, end) = slice_i64_offsets(&data.buffers()[0], offset, len)?;
                self.buffers.push(offsets);
                self.buffers
                    .push(data.buffers()[1].slice_with_length(start, end - start));
            }
            DataType::Utf8View | DataType::BinaryView => {
                let buffers = data.buffers();
                self.buffers
                    .push(buffers[0].slice_with_length(offset * 16, len * 16));
                let variadic = &buffers[1..];
                self.write_u32(as_u32(variadic.len(), "variadic buffer count")?);
                for buffer in variadic {
                    self.buffers.push(buffer.clone());
                }
            }
            DataType::List(_) | DataType::Map(_, _) => {
                let (offsets, start, end) = slice_i32_offsets(&data.buffers()[0], offset, len)?;
                self.buffers.push(offsets);
                let child = &data.child_data()[0];
                if start == 0 && end == child.len() {
                    self.write_array_data(child, depth + 1)?;
                } else {
                    self.write_array_data(&child.slice(start, end - start), depth + 1)?;
                }
            }
            DataType::LargeList(_) => {
                let (offsets, start, end) = slice_i64_offsets(&data.buffers()[0], offset, len)?;
                self.buffers.push(offsets);
                let child = &data.child_data()[0];
                if start == 0 && end == child.len() {
                    self.write_array_data(child, depth + 1)?;
                } else {
                    self.write_array_data(&child.slice(start, end - start), depth + 1)?;
                }
            }
            DataType::FixedSizeList(_, size) => {
                let size = usize::try_from(*size).map_err(|_| {
                    ArrowError::InvalidArgumentError("negative FixedSizeList size".to_owned())
                })?;
                let child = &data.child_data()[0];
                let child_len = len * size;
                if offset == 0 && child.len() == child_len {
                    self.write_array_data(child, depth + 1)?;
                } else {
                    self.write_array_data(&child.slice(offset * size, child_len), depth + 1)?;
                }
            }
            DataType::Struct(_) => {
                for child in data.child_data() {
                    if child.len() == len {
                        self.write_array_data(child, depth + 1)?;
                    } else {
                        self.write_array_data(&child.slice(offset, len), depth + 1)?;
                    }
                }
            }
            DataType::Dictionary(key_type, _) => {
                let width = fixed_byte_width(key_type).ok_or_else(|| {
                    ArrowError::InvalidArgumentError(format!(
                        "unsupported dictionary key type {key_type}"
                    ))
                })?;
                self.buffers
                    .push(data.buffers()[0].slice_with_length(offset * width, len * width));
                let dict = &data.child_data()[0];
                if let Some(id) = self
                    .dicts
                    .iter()
                    .position(|existing| same_array_data(existing, dict))
                {
                    self.write_u8(dict_mode::CACHED);
                    self.write_u32(as_u32(id, "dictionary id")?);
                } else {
                    self.dicts.push(dict.clone());
                    self.write_u8(dict_mode::SINGLE);
                    self.write_array_data(dict, depth + 1)?;
                }
            }
            DataType::Union(_, mode) => {
                self.buffers
                    .push(data.buffers()[0].slice_with_length(offset, len));
                match mode {
                    UnionMode::Dense => {
                        self.buffers
                            .push(data.buffers()[1].slice_with_length(offset * 4, len * 4));
                        for child in data.child_data() {
                            self.write_array_data(child, depth + 1)?;
                        }
                    }
                    UnionMode::Sparse => {
                        for child in data.child_data() {
                            if offset == 0 && child.len() == len {
                                self.write_array_data(child, depth + 1)?;
                            } else {
                                self.write_array_data(&child.slice(offset, len), depth + 1)?;
                            }
                        }
                    }
                }
            }
            other => {
                return Err(ArrowError::NotYetImplemented(format!(
                    "Arrow data type {other} is not supported on JavaScript hosts"
                )));
            }
        }
        Ok(())
    }
}

struct Reader<'a> {
    meta: &'a [u8],
    position: usize,
    buffers: std::vec::IntoIter<Buffer>,
    dicts: Vec<ArrayData>,
}

impl<'a> Reader<'a> {
    fn new(meta: &'a [u8], buffers: Vec<Buffer>) -> Self {
        Self {
            meta,
            position: 0,
            buffers: buffers.into_iter(),
            dicts: Vec::new(),
        }
    }

    fn remaining_meta(&self) -> usize {
        self.meta.len().saturating_sub(self.position)
    }

    fn finish(&mut self) -> Result<(), ArrowError> {
        if self.position != self.meta.len() {
            return Err(wire_error("trailing bytes in Arrow metadata"));
        }
        if self.buffers.next().is_some() {
            return Err(wire_error("trailing Arrow buffers"));
        }
        Ok(())
    }

    fn take_buffer(&mut self) -> Result<Buffer, ArrowError> {
        self.buffers
            .next()
            .ok_or_else(|| wire_error("missing Arrow buffer"))
    }

    fn read_u8(&mut self) -> Result<u8, ArrowError> {
        let byte = *self
            .meta
            .get(self.position)
            .ok_or_else(|| wire_error("truncated Arrow metadata"))?;
        self.position += 1;
        Ok(byte)
    }

    fn read_i8(&mut self) -> Result<i8, ArrowError> {
        Ok(i8::from_ne_bytes([self.read_u8()?]))
    }

    fn read_i32(&mut self) -> Result<i32, ArrowError> {
        let end = self.position.checked_add(4).ok_or_else(truncated)?;
        let bytes = self.meta.get(self.position..end).ok_or_else(truncated)?;
        self.position = end;
        Ok(i32::from_le_bytes(
            bytes.try_into().expect("slice is four bytes"),
        ))
    }

    fn read_u32(&mut self) -> Result<u32, ArrowError> {
        let mut value = 0_u32;
        let mut shift = 0_u32;
        for _ in 0..5 {
            let byte = self.read_u8()?;
            if shift == 28 && (byte & 0xf0) != 0 {
                return Err(wire_error("varint overflow in Arrow metadata"));
            }
            value |= u32::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return Ok(value);
            }
            shift += 7;
        }
        Err(wire_error("varint overflow in Arrow metadata"))
    }

    fn read_string(&mut self) -> Result<String, ArrowError> {
        let len = self.read_u32()? as usize;
        let end = self.position.checked_add(len).ok_or_else(truncated)?;
        let bytes = self.meta.get(self.position..end).ok_or_else(truncated)?;
        self.position = end;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|error| wire_error(&format!("invalid UTF-8 in Arrow metadata: {error}")))
    }

    fn read_metadata(&mut self) -> Result<HashMap<String, String>, ArrowError> {
        let count = self.read_u32()? as usize;
        let mut metadata = HashMap::with_capacity(count.min(self.remaining_meta() / 2));
        for _ in 0..count {
            let key = self.read_string()?;
            let value = self.read_string()?;
            metadata.insert(key, value);
        }
        Ok(metadata)
    }

    fn read_schema(&mut self, depth: usize) -> Result<Schema, ArrowError> {
        check_depth(depth)?;
        let count = self.read_u32()? as usize;
        let mut fields = Vec::with_capacity(count.min(self.remaining_meta()));
        for _ in 0..count {
            fields.push(self.read_field(depth + 1)?);
        }
        let metadata = self.read_metadata()?;
        Ok(Schema::new_with_metadata(fields, metadata))
    }

    fn read_field(&mut self, depth: usize) -> Result<FieldRef, ArrowError> {
        check_depth(depth)?;
        let name = self.read_string()?;
        let nullable = self.read_u8()? != 0;
        let (data_type, dict_is_ordered) = self.read_data_type(depth + 1)?;
        let metadata = self.read_metadata()?;
        let mut field = Field::new(name, data_type, nullable).with_metadata(metadata);
        if let Some(ordered) = dict_is_ordered {
            field = field.with_dict_is_ordered(ordered);
        }
        Ok(Arc::new(field))
    }

    fn read_data_type(&mut self, depth: usize) -> Result<(DataType, Option<bool>), ArrowError> {
        check_depth(depth)?;
        match self.read_u8()? {
            tag::NULL => Ok((DataType::Null, None)),
            tag::BOOLEAN => Ok((DataType::Boolean, None)),
            tag::INT8 => Ok((DataType::Int8, None)),
            tag::INT16 => Ok((DataType::Int16, None)),
            tag::INT32 => Ok((DataType::Int32, None)),
            tag::INT64 => Ok((DataType::Int64, None)),
            tag::UINT8 => Ok((DataType::UInt8, None)),
            tag::UINT16 => Ok((DataType::UInt16, None)),
            tag::UINT32 => Ok((DataType::UInt32, None)),
            tag::UINT64 => Ok((DataType::UInt64, None)),
            tag::FLOAT16 => Ok((DataType::Float16, None)),
            tag::FLOAT32 => Ok((DataType::Float32, None)),
            tag::FLOAT64 => Ok((DataType::Float64, None)),
            tag::UTF8 => Ok((DataType::Utf8, None)),
            tag::LARGE_UTF8 => Ok((DataType::LargeUtf8, None)),
            tag::BINARY => Ok((DataType::Binary, None)),
            tag::LARGE_BINARY => Ok((DataType::LargeBinary, None)),
            tag::FIXED_SIZE_BINARY => Ok((DataType::FixedSizeBinary(self.read_i32()?), None)),
            tag::UTF8_VIEW => Ok((DataType::Utf8View, None)),
            tag::BINARY_VIEW => Ok((DataType::BinaryView, None)),
            tag::DATE32 => Ok((DataType::Date32, None)),
            tag::DATE64 => Ok((DataType::Date64, None)),
            tag::TIME32 => Ok((DataType::Time32(decode_time_unit(self.read_u8()?)?), None)),
            tag::TIME64 => Ok((DataType::Time64(decode_time_unit(self.read_u8()?)?), None)),
            tag::TIMESTAMP => {
                let unit = decode_time_unit(self.read_u8()?)?;
                let timezone = if self.read_u8()? != 0 {
                    Some(Arc::from(self.read_string()?))
                } else {
                    None
                };
                Ok((DataType::Timestamp(unit, timezone), None))
            }
            tag::DURATION => Ok((DataType::Duration(decode_time_unit(self.read_u8()?)?), None)),
            tag::INTERVAL => Ok((
                DataType::Interval(decode_interval_unit(self.read_u8()?)?),
                None,
            )),
            tag::DECIMAL => {
                let bytes = self.read_u8()?;
                let precision = self.read_u8()?;
                let scale = self.read_i8()?;
                let data_type = match bytes {
                    4 => DataType::Decimal32(precision, scale),
                    8 => DataType::Decimal64(precision, scale),
                    16 => DataType::Decimal128(precision, scale),
                    32 => DataType::Decimal256(precision, scale),
                    _ => {
                        return Err(wire_error(&format!(
                            "unsupported decimal byte width {bytes}"
                        )));
                    }
                };
                Ok((data_type, None))
            }
            tag::LIST => Ok((DataType::List(self.read_field(depth + 1)?), None)),
            tag::LARGE_LIST => Ok((DataType::LargeList(self.read_field(depth + 1)?), None)),
            tag::FIXED_SIZE_LIST => {
                let size = self.read_i32()?;
                let field = self.read_field(depth + 1)?;
                Ok((DataType::FixedSizeList(field, size), None))
            }
            tag::STRUCT => {
                let count = self.read_u32()? as usize;
                let mut fields = Vec::with_capacity(count.min(self.remaining_meta()));
                for _ in 0..count {
                    fields.push(self.read_field(depth + 1)?);
                }
                Ok((DataType::Struct(fields.into()), None))
            }
            tag::MAP => {
                let keys_sorted = self.read_u8()? != 0;
                let field = self.read_field(depth + 1)?;
                Ok((DataType::Map(field, keys_sorted), None))
            }
            tag::DICTIONARY => {
                let is_ordered = self.read_u8()? != 0;
                let (key, _) = self.read_data_type(depth + 1)?;
                let (value, _) = self.read_data_type(depth + 1)?;
                Ok((
                    DataType::Dictionary(Box::new(key), Box::new(value)),
                    Some(is_ordered),
                ))
            }
            tag::UNION => {
                let mode = match self.read_u8()? {
                    0 => UnionMode::Sparse,
                    1 => UnionMode::Dense,
                    other => return Err(wire_error(&format!("unknown union mode {other}"))),
                };
                let count = self.read_u32()? as usize;
                let capacity = count.min(self.remaining_meta());
                let mut type_ids = Vec::with_capacity(capacity);
                let mut fields = Vec::with_capacity(capacity);
                for _ in 0..count {
                    type_ids.push(self.read_i8()?);
                    fields.push(self.read_field(depth + 1)?);
                }
                let union_fields = UnionFields::try_new(type_ids, fields)?;
                Ok((DataType::Union(union_fields, mode), None))
            }
            other => Err(wire_error(&format!("unknown Arrow type tag {other}"))),
        }
    }

    fn read_batch(&mut self, schema: &SchemaRef) -> Result<RecordBatch, ArrowError> {
        let num_rows = self.read_u32()? as usize;
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len());
        for field in schema.fields() {
            let data = self.read_array_data(field.data_type(), 0)?;
            data.validate_full()?;
            columns.push(arrow_array::make_array(data));
        }
        let options = RecordBatchOptions::new().with_row_count(Some(num_rows));
        RecordBatch::try_new_with_options(schema.clone(), columns, &options)
    }

    fn read_array_data(
        &mut self,
        data_type: &DataType,
        depth: usize,
    ) -> Result<ArrayData, ArrowError> {
        check_depth(depth)?;
        let len = self.read_u32()? as usize;
        let _null_count = self.read_u32()? as usize;
        let has_nulls = self.read_u8()? != 0;
        let null_bitmap = if has_nulls {
            let bitmap = self.take_buffer()?;
            let needed = len.div_ceil(8);
            if bitmap.len() < needed {
                return Err(ArrowError::InvalidArgumentError(format!(
                    "null_bit_buffer size too small. got {} needed {needed}",
                    bitmap.len()
                )));
            }
            Some(bitmap)
        } else {
            None
        };

        let mut builder = ArrayDataBuilder::new(data_type.clone()).len(len);
        if let Some(bitmap) = null_bitmap {
            builder = builder.null_bit_buffer(Some(bitmap));
        }

        match data_type {
            DataType::Null => {}
            DataType::Boolean => {
                builder = builder.add_buffer(self.take_buffer()?);
            }
            other if fixed_byte_width(other).is_some() => {
                builder = builder.add_buffer(self.take_buffer()?);
            }
            DataType::Utf8 | DataType::Binary => {
                let offsets = self.read_i32_offset_buffer(len)?;
                let values = self.take_buffer()?;
                builder = builder.add_buffer(offsets).add_buffer(values);
            }
            DataType::LargeUtf8 | DataType::LargeBinary => {
                let offsets = self.read_i64_offset_buffer(len)?;
                let values = self.take_buffer()?;
                builder = builder.add_buffer(offsets).add_buffer(values);
            }
            DataType::Utf8View | DataType::BinaryView => {
                let views = self.take_buffer()?;
                let variadic_count = self.read_u32()? as usize;
                builder = builder.add_buffer(views);
                for _ in 0..variadic_count {
                    builder = builder.add_buffer(self.take_buffer()?);
                }
            }
            DataType::List(field) | DataType::Map(field, _) => {
                let offsets = self.read_i32_offset_buffer(len)?;
                let child = self.read_array_data(field.data_type(), depth + 1)?;
                builder = builder.add_buffer(offsets).add_child_data(child);
            }
            DataType::LargeList(field) => {
                let offsets = self.read_i64_offset_buffer(len)?;
                let child = self.read_array_data(field.data_type(), depth + 1)?;
                builder = builder.add_buffer(offsets).add_child_data(child);
            }
            DataType::FixedSizeList(field, _) => {
                let child = self.read_array_data(field.data_type(), depth + 1)?;
                builder = builder.add_child_data(child);
            }
            DataType::Struct(fields) => {
                let mut children = Vec::with_capacity(fields.len());
                for field in fields {
                    children.push(self.read_array_data(field.data_type(), depth + 1)?);
                }
                builder = builder.child_data(children);
            }
            DataType::Dictionary(_, value_type) => {
                let keys = self.take_buffer()?;
                let values = match self.read_u8()? {
                    dict_mode::EMPTY => arrow_array::new_empty_array(value_type).into_data(),
                    dict_mode::SINGLE => {
                        let dict = self.read_array_data(value_type, depth + 1)?;
                        self.dicts.push(dict.clone());
                        dict
                    }
                    dict_mode::CHUNKED => {
                        let count = self.read_u32()? as usize;
                        if count == 0 {
                            return Err(wire_error("empty chunked Arrow dictionary"));
                        }
                        let mut chunks: Vec<ArrayRef> =
                            Vec::with_capacity(count.min(self.remaining_meta()));
                        for _ in 0..count {
                            let chunk = self.read_array_data(value_type, depth + 1)?;
                            chunk.validate_full()?;
                            chunks.push(arrow_array::make_array(chunk));
                        }
                        let refs: Vec<&dyn Array> = chunks.iter().map(AsRef::as_ref).collect();
                        let combined = arrow_select::concat::concat(&refs)?.into_data();
                        self.dicts.push(combined.clone());
                        combined
                    }
                    dict_mode::CACHED => {
                        let id = self.read_u32()? as usize;
                        self.dicts.get(id).cloned().ok_or_else(|| {
                            wire_error(&format!("unknown Arrow dictionary id {id}"))
                        })?
                    }
                    other => {
                        return Err(wire_error(&format!(
                            "unknown Arrow dictionary mode {other}"
                        )));
                    }
                };
                builder = builder.add_buffer(keys).add_child_data(values);
            }
            DataType::Union(fields, mode) => {
                let type_ids = self.take_buffer()?;
                builder = builder.add_buffer(type_ids);
                if matches!(mode, UnionMode::Dense) {
                    let offsets = self.take_buffer()?;
                    builder = builder.add_buffer(offsets);
                }
                let mut children = Vec::with_capacity(fields.len());
                for (_, field) in fields.iter() {
                    children.push(self.read_array_data(field.data_type(), depth + 1)?);
                }
                builder = builder.child_data(children);
            }
            other => {
                return Err(ArrowError::NotYetImplemented(format!(
                    "Arrow data type {other} is not supported on JavaScript hosts"
                )));
            }
        }
        // SAFETY: `null_bitmap`'s byte length was checked above, and the caller
        // (`read_batch` or `dict_mode::CHUNKED` before `concat`) runs
        // `validate_full()` on the completed tree before exposing any `Array`.
        Ok(unsafe { builder.build_unchecked() })
    }

    fn read_i32_offset_buffer(&mut self, len: usize) -> Result<Buffer, ArrowError> {
        let buffer = self.take_buffer()?;
        if len == 0 && buffer.is_empty() {
            Ok(Buffer::from_slice_ref([0_i32]))
        } else {
            Ok(buffer)
        }
    }

    fn read_i64_offset_buffer(&mut self, len: usize) -> Result<Buffer, ArrowError> {
        let buffer = self.take_buffer()?;
        if len == 0 && buffer.is_empty() {
            Ok(Buffer::from_slice_ref([0_i64]))
        } else {
            Ok(buffer)
        }
    }
}

/// Return whether two [`ArrayData`] trees reference the exact same immutable
/// backing buffers and slice bounds, allowing shared table dictionaries to
/// cross once.
fn same_array_data(left: &ArrayData, right: &ArrayData) -> bool {
    if left.len() != right.len()
        || left.offset() != right.offset()
        || left.data_type() != right.data_type()
        || left.buffers().len() != right.buffers().len()
        || left.child_data().len() != right.child_data().len()
    {
        return false;
    }
    match (left.nulls(), right.nulls()) {
        (None, None) => {}
        (Some(a), Some(b))
            if a.buffer().as_ptr() == b.buffer().as_ptr()
                && a.offset() == b.offset()
                && a.len() == b.len() => {}
        _ => return false,
    }
    if !left
        .buffers()
        .iter()
        .zip(right.buffers())
        .all(|(a, b)| a.as_ptr() == b.as_ptr() && a.len() == b.len())
    {
        return false;
    }
    left.child_data()
        .iter()
        .zip(right.child_data())
        .all(|(a, b)| same_array_data(a, b))
}

/// Byte width per element for fixed-size primitive and binary types.
fn fixed_byte_width(data_type: &DataType) -> Option<usize> {
    match data_type {
        DataType::Int8 | DataType::UInt8 => Some(1),
        DataType::Int16 | DataType::UInt16 | DataType::Float16 => Some(2),
        DataType::Int32
        | DataType::UInt32
        | DataType::Float32
        | DataType::Date32
        | DataType::Time32(_)
        | DataType::Interval(IntervalUnit::YearMonth)
        | DataType::Decimal32(_, _) => Some(4),
        DataType::Int64
        | DataType::UInt64
        | DataType::Float64
        | DataType::Date64
        | DataType::Time64(_)
        | DataType::Timestamp(_, _)
        | DataType::Duration(_)
        | DataType::Interval(IntervalUnit::DayTime)
        | DataType::Decimal64(_, _) => Some(8),
        DataType::Interval(IntervalUnit::MonthDayNano) | DataType::Decimal128(_, _) => Some(16),
        DataType::Decimal256(_, _) => Some(32),
        DataType::FixedSizeBinary(width) => usize::try_from(*width).ok(),
        _ => None,
    }
}

/// Slice a bit-packed buffer to start at bit 0, copying only when `bit_offset` is non-zero.
fn slice_bitmap(buffer: &Buffer, bit_offset: usize, bit_len: usize) -> Buffer {
    let byte_len = bit_len.div_ceil(8);
    if byte_len == 0 {
        return Buffer::from(MutableBuffer::new(0));
    }
    if bit_offset == 0 {
        return buffer.slice_with_length(0, byte_len);
    }
    let byte_offset = bit_offset / 8;
    let bit_shift = bit_offset % 8;
    if bit_shift == 0 {
        return buffer.slice_with_length(byte_offset, byte_len);
    }
    let src = buffer.as_slice();
    let mut out = MutableBuffer::from_len_zeroed(byte_len);
    let dst = out.as_slice_mut();
    for (index, slot) in dst.iter_mut().enumerate() {
        let low = src[byte_offset + index] >> bit_shift;
        let high = src
            .get(byte_offset + index + 1)
            .map_or(0, |next| next << (8 - bit_shift));
        *slot = low | high;
    }
    Buffer::from(out)
}

/// Extract a zero-based 32-bit offset buffer along with the `[start, end)` range it covers.
fn slice_i32_offsets(
    buffer: &Buffer,
    offset: usize,
    len: usize,
) -> Result<(Buffer, usize, usize), ArrowError> {
    if len == 0 {
        return Ok((Buffer::from_slice_ref([0_i32]), 0, 0));
    }
    let slice = buffer.slice_with_length(offset * 4, (len + 1) * 4);
    let offsets = slice.typed_data::<i32>();
    let base = offsets[0];
    let last = offsets[len];
    let start = usize::try_from(base)
        .map_err(|_| ArrowError::InvalidArgumentError("negative Arrow offset".to_owned()))?;
    let end = usize::try_from(last)
        .map_err(|_| ArrowError::InvalidArgumentError("negative Arrow offset".to_owned()))?;
    if base == 0 {
        return Ok((slice, start, end));
    }
    let mut rebased = MutableBuffer::with_capacity((len + 1) * 4);
    for &value in offsets {
        rebased.push(value - base);
    }
    Ok((Buffer::from(rebased), start, end))
}

/// Extract a zero-based 64-bit offset buffer along with the `[start, end)` range it covers.
fn slice_i64_offsets(
    buffer: &Buffer,
    offset: usize,
    len: usize,
) -> Result<(Buffer, usize, usize), ArrowError> {
    if len == 0 {
        return Ok((Buffer::from_slice_ref([0_i64]), 0, 0));
    }
    let slice = buffer.slice_with_length(offset * 8, (len + 1) * 8);
    let offsets = slice.typed_data::<i64>();
    let base = offsets[0];
    let last = offsets[len];
    let start = usize::try_from(base)
        .map_err(|_| ArrowError::InvalidArgumentError("negative Arrow offset".to_owned()))?;
    let end = usize::try_from(last)
        .map_err(|_| ArrowError::InvalidArgumentError("negative Arrow offset".to_owned()))?;
    if base == 0 {
        return Ok((slice, start, end));
    }
    let mut rebased = MutableBuffer::with_capacity((len + 1) * 8);
    for &value in offsets {
        rebased.push(value - base);
    }
    Ok((Buffer::from(rebased), start, end))
}

fn time_unit_code(unit: TimeUnit) -> u8 {
    match unit {
        TimeUnit::Second => 0,
        TimeUnit::Millisecond => 1,
        TimeUnit::Microsecond => 2,
        TimeUnit::Nanosecond => 3,
    }
}

fn decode_time_unit(code: u8) -> Result<TimeUnit, ArrowError> {
    match code {
        0 => Ok(TimeUnit::Second),
        1 => Ok(TimeUnit::Millisecond),
        2 => Ok(TimeUnit::Microsecond),
        3 => Ok(TimeUnit::Nanosecond),
        _ => Err(wire_error(&format!("unknown Arrow time unit {code}"))),
    }
}

fn interval_unit_code(unit: IntervalUnit) -> u8 {
    match unit {
        IntervalUnit::YearMonth => 0,
        IntervalUnit::DayTime => 1,
        IntervalUnit::MonthDayNano => 2,
    }
}

fn decode_interval_unit(code: u8) -> Result<IntervalUnit, ArrowError> {
    match code {
        0 => Ok(IntervalUnit::YearMonth),
        1 => Ok(IntervalUnit::DayTime),
        2 => Ok(IntervalUnit::MonthDayNano),
        _ => Err(wire_error(&format!("unknown Arrow interval unit {code}"))),
    }
}

fn check_depth(depth: usize) -> Result<(), ArrowError> {
    if depth > MAX_DEPTH {
        return Err(wire_error("Arrow nesting depth exceeded"));
    }
    Ok(())
}

fn as_u32(value: usize, label: &str) -> Result<u32, ArrowError> {
    u32::try_from(value)
        .map_err(|_| ArrowError::InvalidArgumentError(format!("Arrow {label} exceeds u32::MAX")))
}

fn wire_error(message: &str) -> ArrowError {
    ArrowError::InvalidArgumentError(message.to_owned())
}

fn truncated() -> ArrowError {
    wire_error("truncated Arrow metadata")
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::types::Int32Type;
    use arrow_array::{
        BooleanArray, Decimal128Array, DictionaryArray, FixedSizeBinaryArray, FixedSizeListArray,
        Float64Array, Int32Array, Int64Array, LargeStringArray, ListArray, MapArray, NullArray,
        StringArray, StringViewArray, StructArray, TimestampMicrosecondArray, UnionArray,
    };
    use arrow_buffer::{OffsetBuffer, ScalarBuffer};

    fn round_trip_batch(batch: &RecordBatch) -> RecordBatch {
        let Encoded::Batches(parts) = encode(batch.clone()).expect("encode batch") else {
            panic!("expected Batches");
        };
        decode::<RecordBatch>(parts).expect("decode batch")
    }

    #[test]
    fn round_trips_primitives_nulls_and_slices() {
        let schema = Arc::new(Schema::new_with_metadata(
            vec![
                Field::new("flag", DataType::Boolean, true),
                Field::new("price", DataType::Float64, true),
                Field::new("qty", DataType::Int64, false),
                Field::new("name", DataType::Utf8, true),
                Field::new("large", DataType::LargeUtf8, true),
                Field::new("view", DataType::Utf8View, true),
                Field::new("fixed", DataType::FixedSizeBinary(2), true),
                Field::new("dec", DataType::Decimal128(10, 2), true),
                Field::new(
                    "ts",
                    DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                    true,
                ),
                Field::new("empty", DataType::Null, true),
            ],
            HashMap::from([("note".to_owned(), "test".to_owned())]),
        ));
        let columns: Vec<ArrayRef> = vec![
            Arc::new(BooleanArray::from(vec![
                Some(true),
                None,
                Some(false),
                Some(true),
                Some(false),
            ])),
            Arc::new(Float64Array::from(vec![
                Some(1.5),
                None,
                Some(2.5),
                Some(3.5),
                Some(4.5),
            ])),
            Arc::new(Int64Array::from(vec![10, 20, 30, 40, 50])),
            Arc::new(StringArray::from(vec![
                Some("alpha"),
                None,
                Some("beta"),
                Some("gamma"),
                Some("delta"),
            ])),
            Arc::new(LargeStringArray::from(vec![
                Some("one"),
                Some("two"),
                None,
                Some("four"),
                Some("five"),
            ])),
            Arc::new(StringViewArray::from(vec![
                Some("short"),
                Some("a string longer than twelve bytes"),
                None,
                Some("ok"),
                Some("another long string value"),
            ])),
            Arc::new(
                FixedSizeBinaryArray::try_from_sparse_iter_with_size(
                    [Some(*b"ab"), None, Some(*b"cd"), Some(*b"ef"), Some(*b"gh")].into_iter(),
                    2,
                )
                .expect("fixed binary"),
            ),
            Arc::new(
                Decimal128Array::from(vec![Some(100), None, Some(-250), Some(0), Some(999)])
                    .with_precision_and_scale(10, 2)
                    .expect("decimal"),
            ),
            Arc::new(
                TimestampMicrosecondArray::from(vec![Some(1), Some(2), None, Some(4), Some(5)])
                    .with_timezone("UTC"),
            ),
            Arc::new(NullArray::new(5)),
        ];
        let batch = RecordBatch::try_new(schema, columns).expect("valid batch");
        assert_eq!(round_trip_batch(&batch), batch);

        // Slice at a non-byte-aligned offset so bitmaps and offsets are rebased.
        let sliced = batch.slice(1, 3);
        assert_eq!(round_trip_batch(&sliced), sliced);
        let empty = batch.slice(0, 0);
        assert_eq!(round_trip_batch(&empty), empty);
    }

    #[test]
    fn round_trips_nested_types() {
        let list_field = Arc::new(Field::new("item", DataType::Int32, true));
        let list = ListArray::new(
            list_field.clone(),
            OffsetBuffer::new(ScalarBuffer::from(vec![0, 2, 2, 3])),
            Arc::new(Int32Array::from(vec![Some(1), None, Some(3)])),
            None,
        );
        let fixed_list = FixedSizeListArray::new(
            list_field,
            2,
            Arc::new(Int32Array::from(vec![1, 2, 3, 4, 5, 6])),
            None,
        );
        let struct_fields = vec![
            Field::new("a", DataType::Int32, false),
            Field::new("b", DataType::Utf8, true),
        ];
        let structs = StructArray::try_new(
            struct_fields.clone().into(),
            vec![
                Arc::new(Int32Array::from(vec![1, 2, 3])) as ArrayRef,
                Arc::new(StringArray::from(vec![Some("x"), None, Some("z")])) as ArrayRef,
            ],
            None,
        )
        .expect("struct");
        let entries_field = Arc::new(Field::new(
            "entries",
            DataType::Struct(
                vec![
                    Field::new("key", DataType::Utf8, false),
                    Field::new("value", DataType::Int32, true),
                ]
                .into(),
            ),
            false,
        ));
        let entries_struct = StructArray::try_new(
            vec![
                Field::new("key", DataType::Utf8, false),
                Field::new("value", DataType::Int32, true),
            ]
            .into(),
            vec![
                Arc::new(StringArray::from(vec!["k1", "k2"])) as ArrayRef,
                Arc::new(Int32Array::from(vec![Some(10), None])) as ArrayRef,
            ],
            None,
        )
        .expect("entries");
        let maps = MapArray::try_new(
            entries_field,
            OffsetBuffer::new(ScalarBuffer::from(vec![0, 1, 1, 2])),
            entries_struct,
            None,
            false,
        )
        .expect("map");
        let dict: DictionaryArray<Int32Type> = ["a", "b", "a"].into_iter().collect();
        let union_fields = UnionFields::try_new(
            vec![0_i8, 1_i8],
            vec![
                Field::new("i", DataType::Int32, false),
                Field::new("f", DataType::Float64, false),
            ],
        )
        .expect("union fields");
        let dense_union = UnionArray::try_new(
            union_fields,
            ScalarBuffer::from(vec![0_i8, 1, 0]),
            Some(ScalarBuffer::from(vec![0_i32, 0, 1])),
            vec![
                Arc::new(Int32Array::from(vec![7, 8])) as ArrayRef,
                Arc::new(Float64Array::from(vec![2.5])) as ArrayRef,
            ],
        )
        .expect("dense union");

        let columns: Vec<ArrayRef> = vec![
            Arc::new(list),
            Arc::new(fixed_list),
            Arc::new(structs),
            Arc::new(maps),
            Arc::new(dict),
            Arc::new(dense_union),
        ];
        let schema = Arc::new(Schema::new(
            columns
                .iter()
                .enumerate()
                .map(|(index, col)| Field::new(format!("c{index}"), col.data_type().clone(), true))
                .collect::<Vec<_>>(),
        ));
        let batch = RecordBatch::try_new(schema, columns).expect("nested batch");
        assert_eq!(round_trip_batch(&batch), batch);
        let sliced = batch.slice(1, 2);
        assert_eq!(round_trip_batch(&sliced), sliced);
    }

    #[test]
    fn rejects_corrupt_wire_payload() {
        let empty = WireParts {
            meta: Vec::new(),
            buffers: Vec::new(),
        };
        assert!(decode::<RecordBatch>(empty).is_err());
    }

    #[test]
    fn round_trips_empty_aligned_columns_and_empty_batches() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("i", DataType::Int32, false),
            Field::new("f", DataType::Float64, true),
            Field::new("d", DataType::Decimal128(10, 2), true),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int32Array::from(Vec::<i32>::new())),
                Arc::new(Float64Array::from(Vec::<Option<f64>>::new())),
                Arc::new(
                    Decimal128Array::from(Vec::<Option<i128>>::new())
                        .with_precision_and_scale(10, 2)
                        .expect("decimal"),
                ),
            ],
        )
        .expect("empty batch");

        let Encoded::Batches(mut parts) = encode(batch.clone()).expect("encode empty batch") else {
            panic!("expected Batches");
        };
        // Simulate empty JS typed-array buffers arriving via aligned MutableBuffer::new(0).
        for buffer in &mut parts.buffers {
            if buffer.is_empty() {
                *buffer = Buffer::from(MutableBuffer::new(0));
            }
        }
        assert_eq!(
            decode::<RecordBatch>(parts).expect("decode empty batch"),
            batch
        );

        let single = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int32Array::from(vec![10, 20])),
                Arc::new(Float64Array::from(vec![Some(1.0), None])),
                Arc::new(
                    Decimal128Array::from(vec![Some(100), Some(200)])
                        .with_precision_and_scale(10, 2)
                        .expect("decimal"),
                ),
            ],
        )
        .expect("non-empty batch");
        let empty_slice = single.slice(1, 0);
        assert_eq!(round_trip_batch(&empty_slice), empty_slice);
    }

    #[test]
    fn round_trips_ordered_cached_and_chunked_dictionaries() {
        use crate::arrow::Table;

        let ordered_field = Field::new(
            "ordered",
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            true,
        )
        .with_dict_is_ordered(true);
        let unordered_field = Field::new(
            "unordered",
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            true,
        );
        let schema = Arc::new(Schema::new(vec![ordered_field, unordered_field]));

        // Schema-only round-trip preserves dict_is_ordered.
        let Encoded::Batches(schema_parts) = encode((*schema).clone()).expect("encode schema")
        else {
            panic!("expected Batches");
        };
        let decoded_schema = decode::<Schema>(schema_parts).expect("decode schema");
        assert_eq!(decoded_schema.field(0).dict_is_ordered(), Some(true));
        assert_eq!(decoded_schema.field(1).dict_is_ordered(), Some(false));

        // Multi-batch Table sharing a dictionary sends the dictionary buffers once.
        let shared_values: ArrayRef = Arc::new(StringArray::from(vec!["alpha", "beta", "gamma"]));
        let make_batch = |keys: Vec<i32>| {
            let ordered =
                DictionaryArray::new(Int32Array::from(keys.clone()), shared_values.clone());
            let unordered = DictionaryArray::new(Int32Array::from(keys), shared_values.clone());
            RecordBatch::try_new(schema.clone(), vec![Arc::new(ordered), Arc::new(unordered)])
                .expect("dict batch")
        };
        let table = Table::try_new(
            schema.clone(),
            vec![make_batch(vec![0, 2]), make_batch(vec![1, 0])],
        )
        .expect("dict table");
        let Encoded::Batches(parts) = encode(table.clone()).expect("encode dict table") else {
            panic!("expected Batches");
        };
        // 4 key buffers + 2 value buffers (offsets, bytes) for the shared dictionary,
        // instead of 4 key buffers + 8 duplicated value buffers.
        assert_eq!(parts.buffers.len(), 6);
        let decoded_table = decode::<Table>(parts).expect("decode dict table");
        assert_eq!(decoded_table, table);
        assert_eq!(
            decoded_table.schema().field(0).dict_is_ordered(),
            Some(true)
        );
        assert_eq!(
            decoded_table.schema().field(1).dict_is_ordered(),
            Some(false)
        );

        // Manually construct a dict_mode::CHUNKED payload (two dictionary chunks).
        let mut writer = Writer::new();
        let single_schema = Schema::new(vec![
            Field::new(
                "d",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                false,
            )
            .with_dict_is_ordered(true),
        ]);
        writer
            .write_schema(&single_schema, 0)
            .expect("write schema");
        writer.write_u32(1); // 1 batch
        writer.write_u32(3); // 3 rows
        writer.write_u32(3); // len
        writer.write_u32(0); // null_count
        writer.write_u8(0); // no nulls
        writer.buffers.push(Buffer::from_slice_ref([0_i32, 2, 1]));
        writer.write_u8(dict_mode::CHUNKED);
        writer.write_u32(2); // 2 dictionary value chunks
        let chunk_a = StringArray::from(vec!["first", "second"]);
        let chunk_b = StringArray::from(vec!["third"]);
        writer
            .write_array_data(&chunk_a.into_data(), 1)
            .expect("chunk a");
        writer
            .write_array_data(&chunk_b.into_data(), 1)
            .expect("chunk b");

        let decoded_chunked = decode::<RecordBatch>(writer.finish()).expect("decode chunked dict");
        assert_eq!(
            decoded_chunked.schema().field(0).dict_is_ordered(),
            Some(true)
        );
        let expected = DictionaryArray::new(
            Int32Array::from(vec![0, 2, 1]),
            Arc::new(StringArray::from(vec!["first", "second", "third"])),
        );
        assert_eq!(decoded_chunked.column(0).as_ref(), &expected as &dyn Array);
    }

    #[test]
    fn rejects_untrusted_counts_and_truncated_null_bitmap() {
        // Claiming u32::MAX fields in a short metadata slice must error without OOM.
        let mut huge_fields = Writer::new();
        huge_fields.write_u32(u32::MAX);
        assert!(decode::<Schema>(huge_fields.finish()).is_err());

        // Truncated null bitmap must fail validation cleanly instead of panicking in BooleanBuffer::new.
        let mut writer = Writer::new();
        let schema = Schema::new(vec![Field::new("n", DataType::Int32, true)]);
        writer.write_schema(&schema, 0).expect("write schema");
        writer.write_u32(1); // 1 batch
        writer.write_u32(16); // 16 rows -> needs 2 bitmap bytes
        writer.write_u32(16); // array len
        writer.write_u32(0); // null_count
        writer.write_u8(1); // has_nulls
        writer.buffers.push(Buffer::from_slice_ref([0xff_u8])); // only 1 byte
        writer.buffers.push(Buffer::from_slice_ref([0_i32; 16]));
        assert!(decode::<RecordBatch>(writer.finish()).is_err());
    }
}
