//! Binary wire codec shared by the WebAssembly and Node.js JavaScript hosts.
//!
//! Rust values serialize into a flat buffer with interned struct shapes and a
//! contiguous UTF-8 string pool (`to_bytes`), so JavaScript decodes every
//! string in one `TextDecoder.decode` call and builds frozen objects with
//! cached shape factories. JavaScript values encode into a flat buffer with
//! inline shape interning and depth/cycle markers (`from_bytes`), so Rust
//! deserializes directly from `&[u8]` without per-field host calls.

use std::cell::RefCell;
use std::fmt::{self, Display, Write as _};
use std::ptr;

use serde::de::{self, DeserializeOwned, DeserializeSeed, Unexpected, Visitor};
use serde::ser::{self, Serialize};

/// Maximum container nesting depth before stopping, matching `js_wire.js`.
const MAX_DEPTH: usize = 128;

/// Maximum buffer capacity retained across calls in thread-local scratch storage.
const MAX_RETAINED_CAPACITY: usize = 65_536;

// Outbound (Rust -> JS) wire tags.
const OUT_NULL: u8 = 0;
const OUT_FALSE: u8 = 1;
const OUT_TRUE: u8 = 2;
const OUT_I32: u8 = 3;
const OUT_U32: u8 = 4;
const OUT_F32: u8 = 5;
const OUT_F64: u8 = 6;
const OUT_I64: u8 = 7;
const OUT_U64: u8 = 8;
const OUT_I128: u8 = 9;
const OUT_U128: u8 = 10;
const OUT_STR: u8 = 11;
const OUT_BYTES: u8 = 12;
const OUT_ARRAY: u8 = 13;
const OUT_MAP: u8 = 14;
const OUT_STRUCT: u8 = 15;
const OUT_ARRAY_STREAM: u8 = 16;
const OUT_MAP_STREAM: u8 = 17;

// Inbound (JS -> Rust) wire tags.
const IN_NULL: u8 = 0;
const IN_UNDEFINED: u8 = 1;
const IN_FALSE: u8 = 2;
const IN_TRUE: u8 = 3;
const IN_I32: u8 = 4;
const IN_F64: u8 = 5;
const IN_BIGINT_I64: u8 = 6;
const IN_BIGINT_U64: u8 = 7;
const IN_BIGINT_WIDE: u8 = 8;
const IN_STR: u8 = 9;
const IN_BYTES: u8 = 10;
const IN_ARRAY: u8 = 11;
const IN_OBJ_DEF: u8 = 12;
const IN_OBJ_REF: u8 = 13;
const IN_OBJ_RAW: u8 = 14;
const IN_MAP_ENTRIES: u8 = 15;
const IN_ITERABLE: u8 = 16;
const IN_CYCLE_ARRAY: u8 = 17;
const IN_CYCLE_OBJ: u8 = 18;
const IN_TOO_DEEP: u8 = 19;
const IN_OTHER: u8 = 20;
const IN_LONE_SURROGATE: u8 = 21;
const IN_THROWN: u8 = 22;
const IN_OBJ_MIXED: u8 = 23;
const IN_ARRAY_BUFFER: u8 = 24;
// Internal tag used only by `BYTE_U8_TOKENS` to feed `Uint8Array` bytes into `WireDeserializer`.
const IN_RAW_U8: u8 = 0xff;

/// Underlying failure stored inside [`WireError`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WireErrorKind {
    /// Serialization or deserialization error message.
    Message(String),
    /// A JavaScript property getter threw while encoding; the id indexes into
    /// the JS codec's deferred exception table.
    Thrown(u32),
}

/// Error returned when serializing to or deserializing from the JS wire format.
///
/// Boxed so `Result<(), WireError>` fits in one pointer register on Wasm and
/// native hosts instead of spilling a `String` at every `?` in Serde impls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WireError(Box<WireErrorKind>);

impl WireError {
    #[cold]
    #[inline(never)]
    pub(crate) fn message(text: impl Into<String>) -> Self {
        Self::from_string(text.into())
    }

    #[cold]
    #[inline(never)]
    fn from_string(text: String) -> Self {
        Self(Box::new(WireErrorKind::Message(text)))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn thrown(id: u32) -> Self {
        Self(Box::new(WireErrorKind::Thrown(id)))
    }

    pub(crate) fn into_kind(self) -> WireErrorKind {
        *self.0
    }
}

impl Display for WireError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &*self.0 {
            WireErrorKind::Message(text) => formatter.write_str(text),
            WireErrorKind::Thrown(_) => formatter.write_str("a JavaScript getter threw"),
        }
    }
}

impl std::error::Error for WireError {}

#[cold]
#[inline(never)]
fn custom_wire_error(message: &dyn Display) -> WireError {
    WireError::from_string(message.to_string())
}

impl ser::Error for WireError {
    #[cold]
    fn custom<T: Display>(message: T) -> Self {
        custom_wire_error(&message)
    }
}

impl de::Error for WireError {
    #[cold]
    fn custom<T: Display>(message: T) -> Self {
        custom_wire_error(&message)
    }

    #[cold]
    #[inline(never)]
    fn invalid_type(unexpected: Unexpected<'_>, expected: &dyn de::Expected) -> Self {
        Self::from_string(format!("invalid type: {unexpected}, expected {expected}"))
    }

    #[cold]
    #[inline(never)]
    fn invalid_value(unexpected: Unexpected<'_>, expected: &dyn de::Expected) -> Self {
        Self::from_string(format!("invalid value: {unexpected}, expected {expected}"))
    }

    #[cold]
    #[inline(never)]
    fn invalid_length(len: usize, expected: &dyn de::Expected) -> Self {
        Self::from_string(format!("invalid length {len}, expected {expected}"))
    }

    #[cold]
    #[inline(never)]
    fn unknown_variant(variant: &str, expected: &'static [&'static str]) -> Self {
        let error: de::value::Error = de::Error::unknown_variant(variant, expected);
        Self::from_string(error.to_string())
    }

    #[cold]
    #[inline(never)]
    fn unknown_field(field: &str, expected: &'static [&'static str]) -> Self {
        let error: de::value::Error = de::Error::unknown_field(field, expected);
        Self::from_string(error.to_string())
    }

    #[cold]
    #[inline(never)]
    fn missing_field(field: &'static str) -> Self {
        Self::from_string(format!("missing field `{field}`"))
    }

    #[cold]
    #[inline(never)]
    fn duplicate_field(field: &'static str) -> Self {
        Self::from_string(format!("duplicate field `{field}`"))
    }
}

/// Reusable scratch buffers for outbound serialization.
struct OutBuffers {
    /// Header (8 bytes) + main value stream; shapes and strings are appended at
    /// finalization so the completed payload lives in one contiguous slice.
    main: Vec<u8>,
    /// Contiguous UTF-8 bytes of all serialized string values in pre-order.
    strings: Vec<u8>,
    /// Active stack of `&'static str` field names for nested structs.
    key_stack: Vec<&'static str>,
    /// Distinct struct shapes encountered in this payload.
    shapes: Vec<Vec<&'static str>>,
}

impl OutBuffers {
    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn new() -> Self {
        Self {
            main: Vec::with_capacity(256),
            strings: Vec::with_capacity(128),
            key_stack: Vec::with_capacity(32),
            shapes: Vec::with_capacity(8),
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn reset(&mut self) {
        self.main.clear();
        // Reserve 8-byte header: [u32 shapes_offset][u32 strings_offset].
        self.main.extend_from_slice(&[0_u8; 8]);
        self.strings.clear();
        self.key_stack.clear();
        self.shapes.clear();
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn maybe_shrink(&mut self) {
        if self.main.capacity() > MAX_RETAINED_CAPACITY {
            self.main.clear();
            self.main.shrink_to(MAX_RETAINED_CAPACITY);
        }
        if self.strings.capacity() > MAX_RETAINED_CAPACITY {
            self.strings.clear();
            self.strings.shrink_to(MAX_RETAINED_CAPACITY);
        }
        if self.shapes.capacity() > 64 {
            self.shapes.clear();
            self.shapes.shrink_to(64);
        }
    }

    fn write_u32_varint(buf: &mut Vec<u8>, mut value: u32) {
        while value >= 0x80 {
            buf.push((value as u8 & 0x7f) | 0x80);
            value >>= 7;
        }
        buf.push(value as u8);
    }

    fn write_varint(&mut self, value: usize) -> Result<(), WireError> {
        let value = u32::try_from(value)
            .map_err(|_| WireError::message("value exceeds wire length limit"))?;
        Self::write_u32_varint(&mut self.main, value);
        Ok(())
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn write_tag(&mut self, tag: u8) {
        self.main.push(tag);
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn write_tag_bytes4(&mut self, tag: u8, bytes: [u8; 4]) {
        self.main.reserve(5);
        self.main.push(tag);
        self.main.extend_from_slice(&bytes);
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn write_tag_bytes8(&mut self, tag: u8, bytes: [u8; 8]) {
        self.main.reserve(9);
        self.main.push(tag);
        self.main.extend_from_slice(&bytes);
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn write_tag_bytes16(&mut self, tag: u8, bytes: [u8; 16]) {
        self.main.reserve(17);
        self.main.push(tag);
        self.main.extend_from_slice(&bytes);
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn write_str_value(&mut self, text: &str) -> Result<(), WireError> {
        let utf16_len = if text.is_ascii() {
            text.len()
        } else {
            text.encode_utf16().count()
        };
        self.strings.extend_from_slice(text.as_bytes());
        self.main.push(OUT_STR);
        self.write_varint(utf16_len)
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn write_char_value(&mut self, value: char) -> Result<(), WireError> {
        let mut encoded = [0_u8; 4];
        self.write_str_value(value.encode_utf8(&mut encoded))
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn write_display_value(&mut self, value: &dyn Display) -> Result<(), WireError> {
        let start = self.strings.len();
        write!(StringPoolWriter(&mut self.strings), "{value}")
            .map_err(|error| WireError::message(error.to_string()))?;
        let slice = &self.strings[start..];
        let utf16_len = if slice.is_ascii() {
            slice.len()
        } else {
            let text = std::str::from_utf8(slice).expect("fmt::Write always writes valid UTF-8");
            text.encode_utf16().count()
        };
        self.main.push(OUT_STR);
        self.write_varint(utf16_len)
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn write_bytes_value(&mut self, value: &[u8]) -> Result<(), WireError> {
        self.main.push(OUT_BYTES);
        self.write_varint(value.len())?;
        self.main.extend_from_slice(value);
        Ok(())
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn push_key(&mut self, key: &'static str) {
        self.key_stack.push(key);
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn begin_struct(&mut self) -> (usize, usize) {
        self.main.push(OUT_STRUCT);
        let patch_pos = self.main.len();
        self.main.extend_from_slice(&[0_u8, 0_u8]);
        let keys_start = self.key_stack.len();
        (patch_pos, keys_start)
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn end_struct(&mut self, patch_pos: usize, keys_start: usize) -> Result<(), WireError> {
        let shape_id = self.intern_shape(keys_start)?;
        self.main[patch_pos..patch_pos + 2].copy_from_slice(&shape_id.to_le_bytes());
        Ok(())
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn begin_variant_wrapper(&mut self, variant: &'static str) -> Result<(), WireError> {
        let keys_start = self.key_stack.len();
        self.key_stack.push(variant);
        let shape_id = self.intern_shape(keys_start)?;
        self.main.push(OUT_STRUCT);
        self.main.extend_from_slice(&shape_id.to_le_bytes());
        Ok(())
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn begin_container(
        &mut self,
        len: Option<usize>,
        sized_tag: u8,
        stream_tag: u8,
    ) -> Result<bool, WireError> {
        if let Some(len) = len {
            self.main.push(sized_tag);
            self.write_varint(len)?;
            Ok(true)
        } else {
            self.main.push(stream_tag);
            Ok(false)
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn begin_fixed_array(&mut self, len: usize) -> Result<(), WireError> {
        self.main.push(OUT_ARRAY);
        self.write_varint(len)
    }

    fn intern_shape(&mut self, keys_start: usize) -> Result<u16, WireError> {
        let keys = &self.key_stack[keys_start..];
        for (index, existing) in self.shapes.iter().enumerate() {
            if existing.len() == keys.len()
                && existing
                    .iter()
                    .zip(keys)
                    .all(|(a, b)| ptr::eq(*a, *b) || *a == *b)
            {
                self.key_stack.truncate(keys_start);
                return u16::try_from(index)
                    .map_err(|_| WireError::message("too many distinct shapes in one value"));
            }
        }
        let id = u16::try_from(self.shapes.len())
            .map_err(|_| WireError::message("too many distinct shapes in one value"))?;
        self.shapes.push(keys.to_vec());
        self.key_stack.truncate(keys_start);
        Ok(id)
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn finish(&mut self) -> Result<&[u8], WireError> {
        let shapes_offset = u32::try_from(self.main.len())
            .map_err(|_| WireError::message("serialized payload exceeds 4 GiB"))?;
        if !self.shapes.is_empty() {
            let shape_count = u32::try_from(self.shapes.len())
                .map_err(|_| WireError::message("too many distinct shapes in one value"))?;
            Self::write_u32_varint(&mut self.main, shape_count);
            for shape in &self.shapes {
                let field_count = u32::try_from(shape.len())
                    .map_err(|_| WireError::message("struct exceeds wire field limit"))?;
                Self::write_u32_varint(&mut self.main, field_count);
                for key in shape {
                    let key_len = u32::try_from(key.len())
                        .map_err(|_| WireError::message("field name exceeds wire length limit"))?;
                    Self::write_u32_varint(&mut self.main, key_len);
                    self.main.extend_from_slice(key.as_bytes());
                }
            }
        }
        let strings_offset = u32::try_from(self.main.len())
            .map_err(|_| WireError::message("serialized payload exceeds 4 GiB"))?;
        self.main.extend_from_slice(&self.strings);
        self.main[0..4].copy_from_slice(&shapes_offset.to_le_bytes());
        self.main[4..8].copy_from_slice(&strings_offset.to_le_bytes());
        Ok(&self.main)
    }
}

thread_local! {
    /// Thread-local outbound serializer buffers, avoiding per-call allocations.
    static OUT_BUFFERS: RefCell<OutBuffers> = RefCell::new(OutBuffers::new());
}

/// Serialize `value` into the binary wire format and pass the completed byte
/// slice to `consume` while the thread-local buffer is borrowed.
///
/// Falls back to a fresh buffer if re-entered while already serializing, and
/// shrinks oversized scratch allocations back to [`MAX_RETAINED_CAPACITY`].
pub(crate) fn with_serialized<T, R, E>(
    value: &T,
    consume: impl FnOnce(&[u8]) -> Result<R, E>,
) -> Result<R, E>
where
    T: Serialize + ?Sized,
    E: From<WireError>,
{
    with_out_buffers(&mut |buf| value.serialize(WireSerializer { buf }), consume)
}

#[cfg_attr(target_arch = "wasm32", inline(never))]
fn with_out_buffers<R, E>(
    serialize: &mut dyn FnMut(&mut OutBuffers) -> Result<(), WireError>,
    consume: impl FnOnce(&[u8]) -> Result<R, E>,
) -> Result<R, E>
where
    E: From<WireError>,
{
    OUT_BUFFERS.with(|cell| {
        let mut fallback = None;
        let mut pooled = cell.try_borrow_mut().ok();
        let buffers = match pooled.as_deref_mut() {
            Some(buffers) => buffers,
            None => fallback.insert(OutBuffers::new()),
        };
        buffers.reset();
        let result = match serialize(buffers) {
            Ok(()) => match buffers.finish() {
                Ok(bytes) => consume(bytes),
                Err(error) => Err(E::from(error)),
            },
            Err(error) => Err(E::from(error)),
        };
        if let Some(buffers) = pooled.as_deref_mut() {
            buffers.maybe_shrink();
        }
        result
    })
}

/// Writes `Display` output directly into the UTF-8 string pool.
struct StringPoolWriter<'a>(&'a mut Vec<u8>);

impl fmt::Write for StringPoolWriter<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0.extend_from_slice(text.as_bytes());
        Ok(())
    }
}

/// Serde serializer targeting the shared JS binary wire format.
struct WireSerializer<'a> {
    buf: &'a mut OutBuffers,
}

impl<'a> ser::Serializer for WireSerializer<'a> {
    type Ok = ();
    type Error = WireError;
    type SerializeSeq = WireSeqSerializer<'a>;
    type SerializeTuple = WireFixedSeqSerializer<'a>;
    type SerializeTupleStruct = WireFixedSeqSerializer<'a>;
    type SerializeTupleVariant = WireTupleVariantSerializer<'a>;
    type SerializeMap = WireMapSerializer<'a>;
    type SerializeStruct = WireStructSerializer<'a>;
    type SerializeStructVariant = WireStructVariantSerializer<'a>;

    fn serialize_bool(self, value: bool) -> Result<(), WireError> {
        self.buf.write_tag(if value { OUT_TRUE } else { OUT_FALSE });
        Ok(())
    }

    fn serialize_i8(self, value: i8) -> Result<(), WireError> {
        self.serialize_i32(i32::from(value))
    }

    fn serialize_i16(self, value: i16) -> Result<(), WireError> {
        self.serialize_i32(i32::from(value))
    }

    fn serialize_i32(self, value: i32) -> Result<(), WireError> {
        self.buf.write_tag_bytes4(OUT_I32, value.to_le_bytes());
        Ok(())
    }

    fn serialize_i64(self, value: i64) -> Result<(), WireError> {
        self.buf.write_tag_bytes8(OUT_I64, value.to_le_bytes());
        Ok(())
    }

    fn serialize_i128(self, value: i128) -> Result<(), WireError> {
        self.buf.write_tag_bytes16(OUT_I128, value.to_le_bytes());
        Ok(())
    }

    fn serialize_u8(self, value: u8) -> Result<(), WireError> {
        self.serialize_i32(i32::from(value))
    }

    fn serialize_u16(self, value: u16) -> Result<(), WireError> {
        self.serialize_i32(i32::from(value))
    }

    fn serialize_u32(self, value: u32) -> Result<(), WireError> {
        self.buf.write_tag_bytes4(OUT_U32, value.to_le_bytes());
        Ok(())
    }

    fn serialize_u64(self, value: u64) -> Result<(), WireError> {
        self.buf.write_tag_bytes8(OUT_U64, value.to_le_bytes());
        Ok(())
    }

    fn serialize_u128(self, value: u128) -> Result<(), WireError> {
        self.buf.write_tag_bytes16(OUT_U128, value.to_le_bytes());
        Ok(())
    }

    fn serialize_f32(self, value: f32) -> Result<(), WireError> {
        self.buf.write_tag_bytes4(OUT_F32, value.to_le_bytes());
        Ok(())
    }

    fn serialize_f64(self, value: f64) -> Result<(), WireError> {
        self.buf.write_tag_bytes8(OUT_F64, value.to_le_bytes());
        Ok(())
    }

    fn serialize_char(self, value: char) -> Result<(), WireError> {
        self.buf.write_char_value(value)
    }

    fn serialize_str(self, value: &str) -> Result<(), WireError> {
        self.buf.write_str_value(value)
    }

    fn collect_str<T: ?Sized + Display>(self, value: &T) -> Result<(), WireError> {
        self.buf.write_display_value(&value)
    }

    fn serialize_bytes(self, value: &[u8]) -> Result<(), WireError> {
        self.buf.write_bytes_value(value)
    }

    fn serialize_none(self) -> Result<(), WireError> {
        self.buf.write_tag(OUT_NULL);
        Ok(())
    }

    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<(), WireError> {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<(), WireError> {
        self.buf.write_tag(OUT_NULL);
        Ok(())
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), WireError> {
        self.buf.write_tag(OUT_NULL);
        Ok(())
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<(), WireError> {
        self.serialize_str(variant)
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), WireError> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), WireError> {
        self.buf.begin_variant_wrapper(variant)?;
        value.serialize(self)
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, WireError> {
        let known = self.buf.begin_container(len, OUT_ARRAY, OUT_ARRAY_STREAM)?;
        Ok(WireSeqSerializer {
            buf: self.buf,
            known,
        })
    }

    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, WireError> {
        self.buf.begin_fixed_array(len)?;
        Ok(WireFixedSeqSerializer { buf: self.buf })
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct, WireError> {
        self.serialize_tuple(len)
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant, WireError> {
        self.buf.begin_variant_wrapper(variant)?;
        self.buf.begin_fixed_array(len)?;
        Ok(WireTupleVariantSerializer { buf: self.buf })
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, WireError> {
        let known = self.buf.begin_container(len, OUT_MAP, OUT_MAP_STREAM)?;
        Ok(WireMapSerializer {
            buf: self.buf,
            known,
        })
    }

    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, WireError> {
        let (patch_pos, keys_start) = self.buf.begin_struct();
        Ok(WireStructSerializer {
            buf: self.buf,
            patch_pos,
            keys_start,
        })
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, WireError> {
        self.buf.begin_variant_wrapper(variant)?;
        let (patch_pos, keys_start) = self.buf.begin_struct();
        Ok(WireStructVariantSerializer {
            buf: self.buf,
            patch_pos,
            keys_start,
        })
    }
}

struct WireSeqSerializer<'a> {
    buf: &'a mut OutBuffers,
    known: bool,
}

impl ser::SerializeSeq for WireSeqSerializer<'_> {
    type Ok = ();
    type Error = WireError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), WireError> {
        if !self.known {
            self.buf.write_tag(1);
        }
        value.serialize(WireSerializer { buf: self.buf })
    }

    fn end(self) -> Result<(), WireError> {
        if !self.known {
            self.buf.write_tag(0);
        }
        Ok(())
    }
}

struct WireFixedSeqSerializer<'a> {
    buf: &'a mut OutBuffers,
}

impl ser::SerializeTuple for WireFixedSeqSerializer<'_> {
    type Ok = ();
    type Error = WireError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), WireError> {
        value.serialize(WireSerializer { buf: self.buf })
    }

    fn end(self) -> Result<(), WireError> {
        Ok(())
    }
}

impl ser::SerializeTupleStruct for WireFixedSeqSerializer<'_> {
    type Ok = ();
    type Error = WireError;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), WireError> {
        value.serialize(WireSerializer { buf: self.buf })
    }

    fn end(self) -> Result<(), WireError> {
        Ok(())
    }
}

struct WireTupleVariantSerializer<'a> {
    buf: &'a mut OutBuffers,
}

impl ser::SerializeTupleVariant for WireTupleVariantSerializer<'_> {
    type Ok = ();
    type Error = WireError;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), WireError> {
        value.serialize(WireSerializer { buf: self.buf })
    }

    fn end(self) -> Result<(), WireError> {
        Ok(())
    }
}

struct WireMapSerializer<'a> {
    buf: &'a mut OutBuffers,
    known: bool,
}

impl ser::SerializeMap for WireMapSerializer<'_> {
    type Ok = ();
    type Error = WireError;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), WireError> {
        if !self.known {
            self.buf.write_tag(1);
        }
        key.serialize(WireSerializer { buf: self.buf })
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), WireError> {
        value.serialize(WireSerializer { buf: self.buf })
    }

    fn end(self) -> Result<(), WireError> {
        if !self.known {
            self.buf.write_tag(0);
        }
        Ok(())
    }
}

struct WireStructSerializer<'a> {
    buf: &'a mut OutBuffers,
    patch_pos: usize,
    keys_start: usize,
}

impl ser::SerializeStruct for WireStructSerializer<'_> {
    type Ok = ();
    type Error = WireError;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), WireError> {
        self.buf.push_key(key);
        value.serialize(WireSerializer { buf: self.buf })
    }

    fn end(self) -> Result<(), WireError> {
        self.buf.end_struct(self.patch_pos, self.keys_start)
    }
}

struct WireStructVariantSerializer<'a> {
    buf: &'a mut OutBuffers,
    patch_pos: usize,
    keys_start: usize,
}

impl ser::SerializeStructVariant for WireStructVariantSerializer<'_> {
    type Ok = ();
    type Error = WireError;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), WireError> {
        self.buf.push_key(key);
        value.serialize(WireSerializer { buf: self.buf })
    }

    fn end(self) -> Result<(), WireError> {
        self.buf.end_struct(self.patch_pos, self.keys_start)
    }
}

/// A primitive scalar decoded from an outbound wire buffer without invoking JS.
#[cfg(feature = "node")]
pub(crate) enum FastScalar<'a> {
    Null,
    Bool(bool),
    I32(i32),
    U32(u32),
    F32(f32),
    F64(f64),
    I64(i64),
    U64(u64),
    Str(&'a str),
}

/// Outbound wire payload that Node-API can construct directly without calling
/// into the JavaScript wire decoder.
#[cfg(feature = "node")]
pub(crate) enum FastOut<'a> {
    Scalar(FastScalar<'a>),
    /// Small array of up to 8 scalars (such as callback argument tuples).
    ScalarArray([Option<FastScalar<'a>>; 8], usize),
}

/// Inspect an outbound wire buffer for a single scalar or a small scalar array
/// (with no struct shapes), returning `None` for any compound payload.
#[cfg(feature = "node")]
pub(crate) fn inspect_fast_out(bytes: &[u8]) -> Option<FastOut<'_>> {
    if bytes.len() < 9 {
        return None;
    }
    let shapes_offset = u32::from_le_bytes(bytes[0..4].try_into().ok()?) as usize;
    let strings_offset = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    if shapes_offset != strings_offset || strings_offset > bytes.len() {
        return None;
    }
    let main = &bytes[8..shapes_offset];
    let strings = &bytes[strings_offset..];
    let mut pos = 0;
    let mut str_pos = 0;
    if let Some(scalar) = read_fast_scalar(main, strings, &mut pos, &mut str_pos) {
        return (pos == main.len() && str_pos == strings.len()).then_some(FastOut::Scalar(scalar));
    }
    if main.first() != Some(&OUT_ARRAY) {
        return None;
    }
    let len = usize::from(*main.get(1)?);
    if len >= 0x80 || len > 8 {
        return None;
    }
    pos = 2;
    let mut items: [Option<FastScalar<'_>>; 8] = [None, None, None, None, None, None, None, None];
    for slot in items.iter_mut().take(len) {
        *slot = Some(read_fast_scalar(main, strings, &mut pos, &mut str_pos)?);
    }
    (pos == main.len() && str_pos == strings.len()).then_some(FastOut::ScalarArray(items, len))
}

#[cfg(feature = "node")]
fn read_fast_scalar<'a>(
    main: &'a [u8],
    strings: &'a [u8],
    pos: &mut usize,
    str_pos: &mut usize,
) -> Option<FastScalar<'a>> {
    let tag = *main.get(*pos)?;
    match tag {
        OUT_NULL => {
            *pos += 1;
            Some(FastScalar::Null)
        }
        OUT_FALSE => {
            *pos += 1;
            Some(FastScalar::Bool(false))
        }
        OUT_TRUE => {
            *pos += 1;
            Some(FastScalar::Bool(true))
        }
        OUT_I32 => {
            let raw: [u8; 4] = main.get(*pos + 1..*pos + 5)?.try_into().ok()?;
            *pos += 5;
            Some(FastScalar::I32(i32::from_le_bytes(raw)))
        }
        OUT_U32 => {
            let raw: [u8; 4] = main.get(*pos + 1..*pos + 5)?.try_into().ok()?;
            *pos += 5;
            Some(FastScalar::U32(u32::from_le_bytes(raw)))
        }
        OUT_F32 => {
            let raw: [u8; 4] = main.get(*pos + 1..*pos + 5)?.try_into().ok()?;
            *pos += 5;
            Some(FastScalar::F32(f32::from_le_bytes(raw)))
        }
        OUT_F64 => {
            let raw: [u8; 8] = main.get(*pos + 1..*pos + 9)?.try_into().ok()?;
            *pos += 9;
            Some(FastScalar::F64(f64::from_le_bytes(raw)))
        }
        OUT_I64 => {
            let raw: [u8; 8] = main.get(*pos + 1..*pos + 9)?.try_into().ok()?;
            *pos += 9;
            Some(FastScalar::I64(i64::from_le_bytes(raw)))
        }
        OUT_U64 => {
            let raw: [u8; 8] = main.get(*pos + 1..*pos + 9)?.try_into().ok()?;
            *pos += 9;
            Some(FastScalar::U64(u64::from_le_bytes(raw)))
        }
        OUT_STR => {
            let len = usize::from(*main.get(*pos + 1)?);
            if len >= 0x80 {
                return None;
            }
            // Fast path handles pure ASCII strings where UTF-16 length equals UTF-8 byte length.
            let slice = strings.get(*str_pos..*str_pos + len)?;
            if !slice.is_ascii() {
                return None;
            }
            let text = std::str::from_utf8(slice).ok()?;
            *pos += 2;
            *str_pos += len;
            Some(FastScalar::Str(text))
        }
        _ => None,
    }
}

/// Encode a single inbound scalar tag and payload into `out` for `from_bytes`.
#[cfg(feature = "node")]
pub(crate) fn encode_in_null() -> [u8; 1] {
    [IN_NULL]
}

#[cfg(feature = "node")]
pub(crate) fn encode_in_undefined() -> [u8; 1] {
    [IN_UNDEFINED]
}

#[cfg(feature = "node")]
pub(crate) fn encode_in_bool(value: bool) -> [u8; 1] {
    [if value { IN_TRUE } else { IN_FALSE }]
}

#[cfg(feature = "node")]
pub(crate) fn encode_in_f64(value: f64) -> [u8; 9] {
    let mut out = [0_u8; 9];
    out[0] = IN_F64;
    out[1..9].copy_from_slice(&value.to_le_bytes());
    out
}

#[cfg(feature = "node")]
pub(crate) fn encode_in_i64(value: i64) -> [u8; 9] {
    let mut out = [0_u8; 9];
    out[0] = IN_BIGINT_I64;
    out[1..9].copy_from_slice(&value.to_le_bytes());
    out
}

#[cfg(feature = "node")]
pub(crate) fn encode_in_u64(value: u64) -> [u8; 9] {
    let mut out = [0_u8; 9];
    out[0] = IN_BIGINT_U64;
    out[1..9].copy_from_slice(&value.to_le_bytes());
    out
}

#[cfg(feature = "node")]
pub(crate) fn from_str_value<T: DeserializeOwned>(text: &str) -> Result<T, WireError> {
    if text.len() < 0x80 {
        let mut stack = [0_u8; 130];
        stack[0] = IN_STR;
        stack[1] = text.len() as u8;
        stack[2..2 + text.len()].copy_from_slice(text.as_bytes());
        return from_bytes(&stack[..2 + text.len()]);
    }
    let mut out = Vec::with_capacity(6 + text.len());
    out.push(IN_STR);
    OutBuffers::write_u32_varint(&mut out, text.len() as u32);
    out.extend_from_slice(text.as_bytes());
    from_bytes(&out)
}

/// Deserialize a Rust value from an existing [`WireReader`].
#[cfg(target_arch = "wasm32")]
pub(crate) fn from_reader<T: DeserializeOwned>(
    reader: &mut WireReader<'_>,
) -> Result<T, WireError> {
    T::deserialize(WireDeserializer { reader, depth: 0 })
}

/// Deserialize a Rust value from bytes produced by `js_wire.js`'s `encode`.
#[cfg(any(test, feature = "node"))]
pub(crate) fn from_bytes<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, WireError> {
    let mut reader = WireReader::new(bytes);
    T::deserialize(WireDeserializer {
        reader: &mut reader,
        depth: 0,
    })
}

/// Cursor and interned object shapes for inbound wire deserialization.
pub(crate) struct WireReader<'de> {
    bytes: &'de [u8],
    pos: usize,
    shapes: Vec<Vec<&'de str>>,
}

impl<'de> WireReader<'de> {
    pub(crate) fn new(bytes: &'de [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            shapes: Vec::new(),
        }
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn read_u8(&mut self) -> Result<u8, WireError> {
        let byte = *self.bytes.get(self.pos).ok_or_else(unexpected_eof)?;
        self.pos += 1;
        Ok(byte)
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn read_exact<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let end = self
            .pos
            .checked_add(N)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(unexpected_eof)?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice.try_into().expect("slice length equals N"))
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn read_u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.read_exact::<2>()?))
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn read_i32(&mut self) -> Result<i32, WireError> {
        Ok(i32::from_le_bytes(self.read_exact::<4>()?))
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn read_i64(&mut self) -> Result<i64, WireError> {
        Ok(i64::from_le_bytes(self.read_exact::<8>()?))
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn read_u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.read_exact::<8>()?))
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn read_f64(&mut self) -> Result<f64, WireError> {
        Ok(f64::from_le_bytes(self.read_exact::<8>()?))
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn read_varint(&mut self) -> Result<usize, WireError> {
        let first = self.read_u8()?;
        if first < 0x80 {
            return Ok(usize::from(first));
        }
        let mut value = u32::from(first & 0x7f);
        let mut shift = 7_u32;
        loop {
            let byte = self.read_u8()?;
            if shift >= 32 {
                return Err(WireError::message("varint overflow in wire payload"));
            }
            value |= u32::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(value as usize);
            }
            shift += 7;
        }
    }

    fn read_thrown_id(&mut self) -> Result<u32, WireError> {
        let id = self.read_varint()?;
        u32::try_from(id).map_err(|_| WireError::message("thrown exception id overflow"))
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn read_slice(&mut self, len: usize) -> Result<&'de [u8], WireError> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(unexpected_eof)?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn read_str(&mut self) -> Result<&'de str, WireError> {
        let len = self.read_varint()?;
        let slice = self.read_slice(len)?;
        std::str::from_utf8(slice).map_err(|_| WireError::message("invalid UTF-8 in wire payload"))
    }

    fn read_obj_def(&mut self) -> Result<(usize, usize), WireError> {
        let id = usize::from(self.read_u16()?);
        let count = self.read_varint()?;
        let mut keys = Vec::with_capacity(count.min(self.remaining()));
        for _ in 0..count {
            keys.push(self.read_str()?);
        }
        if id == self.shapes.len() {
            self.shapes.push(keys);
        } else if id < self.shapes.len() {
            self.shapes[id] = keys;
        } else {
            return Err(WireError::message("out-of-order shape id in wire payload"));
        }
        Ok((id, count))
    }

    fn read_obj_ref(&mut self) -> Result<(usize, usize), WireError> {
        let id = usize::from(self.read_u16()?);
        let count = self
            .shapes
            .get(id)
            .ok_or_else(|| WireError::message("unknown shape id in wire payload"))?
            .len();
        Ok((id, count))
    }

    fn read_bigint_wide_u128(&mut self) -> Result<Option<(bool, u128)>, WireError> {
        let negative = self.read_u8()? != 0;
        let len = self.read_varint()?;
        let bytes = self.read_slice(len)?;
        let mut magnitude = 0_u128;
        for (index, &byte) in bytes.iter().enumerate() {
            if byte == 0 {
                continue;
            }
            if index >= 16 {
                return Ok(None);
            }
            magnitude |= u128::from(byte) << (8 * index);
        }
        Ok(Some((negative && magnitude != 0, magnitude)))
    }

    /// Skip one complete value in the stream while still registering any
    /// `IN_OBJ_DEF` shapes inside it so later `IN_OBJ_REF` records resolve.
    fn skip_value(&mut self, depth: usize) -> Result<(), WireError> {
        let tag = self.read_u8()?;
        self.skip_tag(tag, depth)
    }

    fn skip_tag(&mut self, tag: u8, depth: usize) -> Result<(), WireError> {
        match tag {
            IN_NULL | IN_UNDEFINED | IN_FALSE | IN_TRUE | IN_LONE_SURROGATE | IN_CYCLE_ARRAY
            | IN_CYCLE_OBJ | IN_TOO_DEEP => Ok(()),
            IN_RAW_U8 => {
                let _ = self.read_u8()?;
                Ok(())
            }
            IN_I32 => {
                let _ = self.read_exact::<4>()?;
                Ok(())
            }
            IN_F64 | IN_BIGINT_I64 | IN_BIGINT_U64 => {
                let _ = self.read_exact::<8>()?;
                Ok(())
            }
            IN_THROWN => {
                let _ = self.read_varint()?;
                Ok(())
            }
            IN_BIGINT_WIDE => {
                let _ = self.read_u8()?;
                let len = self.read_varint()?;
                let _ = self.read_slice(len)?;
                Ok(())
            }
            IN_STR | IN_BYTES | IN_ARRAY_BUFFER | IN_OTHER => {
                let len = self.read_varint()?;
                let _ = self.read_slice(len)?;
                Ok(())
            }
            IN_ARRAY | IN_ITERABLE => {
                let next = next_depth(depth)?;
                let len = self.read_varint()?;
                for _ in 0..len {
                    self.skip_value(next)?;
                }
                Ok(())
            }
            IN_OBJ_DEF => {
                let next = next_depth(depth)?;
                let (_, count) = self.read_obj_def()?;
                for _ in 0..count {
                    self.skip_value(next)?;
                }
                Ok(())
            }
            IN_OBJ_REF => {
                let next = next_depth(depth)?;
                let (_, count) = self.read_obj_ref()?;
                for _ in 0..count {
                    self.skip_value(next)?;
                }
                Ok(())
            }
            IN_OBJ_RAW => {
                let next = next_depth(depth)?;
                let count = self.read_varint()?;
                for _ in 0..count {
                    let _ = self.read_str()?;
                    self.skip_value(next)?;
                }
                Ok(())
            }
            IN_OBJ_MIXED => {
                let next = next_depth(depth)?;
                let enum_count = self.read_varint()?;
                let hidden_count = self.read_varint()?;
                let total = enum_count
                    .checked_add(hidden_count)
                    .ok_or_else(|| WireError::message("object property count overflow"))?;
                for _ in 0..total {
                    let _ = self.read_str()?;
                    self.skip_value(next)?;
                }
                Ok(())
            }
            IN_MAP_ENTRIES => {
                let next = next_depth(depth)?;
                let count = self.read_varint()?;
                for _ in 0..count {
                    self.skip_value(next)?;
                    self.skip_value(next)?;
                }
                Ok(())
            }
            other => Err(WireError::message(format!(
                "unknown inbound wire tag {other}"
            ))),
        }
    }

    fn skip_raw_entries(&mut self, count: usize, depth: usize) -> Result<(), WireError> {
        for _ in 0..count {
            let _ = self.read_str()?;
            self.skip_value(depth)?;
        }
        Ok(())
    }

    /// Format a mismatched value as wasm-bindgen's `Debug` for `JsValue`.
    #[cold]
    #[inline(never)]
    fn unexpected_from_tag(
        &mut self,
        tag: u8,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<WireError, WireError> {
        let text;
        let unexpected = match tag {
            IN_NULL | IN_UNDEFINED => Unexpected::Unit,
            IN_FALSE => Unexpected::Bool(false),
            IN_TRUE => Unexpected::Bool(true),
            IN_RAW_U8 => Unexpected::Unsigned(u64::from(self.read_u8()?)),
            IN_I32 => Unexpected::Float(f64::from(self.read_i32()?)),
            IN_F64 => Unexpected::Float(self.read_f64()?),
            IN_STR => {
                let s = self.read_str()?;
                Unexpected::Str(s)
            }
            IN_LONE_SURROGATE => Unexpected::Str("\u{FFFD}"),
            IN_THROWN => return Err(WireError::thrown(self.read_thrown_id()?)),
            IN_BYTES => {
                let len = self.read_varint()?;
                let _ = self.read_slice(len)?;
                Unexpected::Bytes(&[])
            }
            IN_TOO_DEEP => return Err(depth_error()),
            other => {
                text = format!("JsValue({})", self.debug_from_tag(other, depth)?);
                Unexpected::Other(&text)
            }
        };
        Ok(de::Error::invalid_type(unexpected, expected))
    }

    #[cold]
    #[inline(never)]
    fn debug_from_tag(&mut self, tag: u8, depth: usize) -> Result<String, WireError> {
        match tag {
            IN_NULL => Ok("null".to_owned()),
            IN_UNDEFINED => Ok("undefined".to_owned()),
            IN_FALSE => Ok("false".to_owned()),
            IN_TRUE => Ok("true".to_owned()),
            IN_I32 => Ok(self.read_i32()?.to_string()),
            IN_F64 => Ok(format_js_debug_number(self.read_f64()?)),
            IN_BIGINT_I64 => {
                let _ = self.read_i64()?;
                Ok("BigInt".to_owned())
            }
            IN_BIGINT_U64 => {
                let _ = self.read_u64()?;
                Ok("BigInt".to_owned())
            }
            IN_BIGINT_WIDE => {
                let _ = self.read_bigint_wide_u128()?;
                Ok("BigInt".to_owned())
            }
            IN_STR => Ok(format!("\"{}\"", self.read_str()?)),
            IN_LONE_SURROGATE => Ok("\"\u{FFFD}\"".to_owned()),
            IN_THROWN => Err(WireError::thrown(self.read_thrown_id()?)),
            IN_BYTES => {
                let len = self.read_varint()?;
                let _ = self.read_slice(len)?;
                Ok("Uint8Array".to_owned())
            }
            IN_ARRAY_BUFFER => {
                let len = self.read_varint()?;
                let _ = self.read_slice(len)?;
                Ok("ArrayBuffer".to_owned())
            }
            IN_ARRAY | IN_ITERABLE => {
                let len = self.read_varint()?;
                if depth >= MAX_DEPTH {
                    return Ok("[…]".to_owned());
                }
                let mut debug = String::from("[");
                for index in 0..len {
                    if index > 0 {
                        debug.push_str(", ");
                    }
                    let next_tag = self.read_u8()?;
                    debug.push_str(&self.debug_from_tag(next_tag, depth + 1)?);
                }
                debug.push(']');
                Ok(debug)
            }
            IN_CYCLE_ARRAY | IN_TOO_DEEP => Ok("[…]".to_owned()),
            IN_CYCLE_OBJ => Ok("Object".to_owned()),
            IN_OBJ_DEF | IN_OBJ_REF | IN_OBJ_RAW | IN_OBJ_MIXED => {
                let mut json = String::from("Object(");
                if self.write_json_object(tag, depth, &mut json)? {
                    json.push(')');
                    Ok(json)
                } else {
                    Ok("Object".to_owned())
                }
            }
            IN_MAP_ENTRIES => {
                if depth < MAX_DEPTH {
                    let count = self.read_varint()?;
                    for _ in 0..count {
                        self.skip_value(depth + 1)?;
                        self.skip_value(depth + 1)?;
                    }
                }
                Ok("Map".to_owned())
            }
            IN_OTHER => Ok(self.read_str()?.to_owned()),
            other => Err(WireError::message(format!(
                "unknown inbound wire tag {other}"
            ))),
        }
    }

    /// Format an object tag as `JSON.stringify` does for `JsValue(Object(...))`
    /// error text, returning `Ok(false)` when a property cannot be serialized
    /// to JSON (such as a `BigInt`, cycle, or throwing getter).
    #[cold]
    #[inline(never)]
    fn write_json_object(
        &mut self,
        tag: u8,
        depth: usize,
        out: &mut String,
    ) -> Result<bool, WireError> {
        if depth >= MAX_DEPTH {
            return Ok(false);
        }
        let next_depth = depth + 1;
        out.push('{');
        let mut first = true;
        let mut ok = true;
        match tag {
            IN_OBJ_DEF | IN_OBJ_REF => {
                let (shape_id, count) = if tag == IN_OBJ_DEF {
                    self.read_obj_def()?
                } else {
                    self.read_obj_ref()?
                };
                for index in 0..count {
                    let key = self.shapes[shape_id][index];
                    let val_tag = self.read_u8()?;
                    if ok {
                        ok = self.write_json_property(key, val_tag, next_depth, &mut first, out)?;
                    } else {
                        self.skip_tag(val_tag, next_depth)?;
                    }
                }
            }
            IN_OBJ_RAW => {
                let count = self.read_varint()?;
                for _ in 0..count {
                    let key = self.read_str()?;
                    let val_tag = self.read_u8()?;
                    if ok {
                        ok = self.write_json_property(key, val_tag, next_depth, &mut first, out)?;
                    } else {
                        self.skip_tag(val_tag, next_depth)?;
                    }
                }
            }
            IN_OBJ_MIXED => {
                let enum_count = self.read_varint()?;
                let hidden_count = self.read_varint()?;
                for _ in 0..enum_count {
                    let key = self.read_str()?;
                    let val_tag = self.read_u8()?;
                    if ok {
                        ok = self.write_json_property(key, val_tag, next_depth, &mut first, out)?;
                    } else {
                        self.skip_tag(val_tag, next_depth)?;
                    }
                }
                self.skip_raw_entries(hidden_count, next_depth)?;
            }
            _ => unreachable!("write_json_object called with non-object tag"),
        }
        out.push('}');
        Ok(ok)
    }

    #[cold]
    #[inline(never)]
    fn write_json_property(
        &mut self,
        key: &str,
        val_tag: u8,
        depth: usize,
        first: &mut bool,
        out: &mut String,
    ) -> Result<bool, WireError> {
        if val_tag == IN_UNDEFINED {
            return Ok(true);
        }
        if val_tag == IN_OTHER {
            let desc = self.read_str()?;
            if desc.starts_with("Function") || desc.starts_with("Symbol") {
                return Ok(true);
            }
            return Ok(false);
        }
        let saved_len = out.len();
        if !*first {
            out.push(',');
        }
        push_json_escaped(out, key);
        out.push(':');
        if self.write_json_value(val_tag, depth, false, out)? {
            *first = false;
            Ok(true)
        } else {
            out.truncate(saved_len);
            Ok(false)
        }
    }

    #[cold]
    #[inline(never)]
    fn write_json_value(
        &mut self,
        tag: u8,
        depth: usize,
        in_array: bool,
        out: &mut String,
    ) -> Result<bool, WireError> {
        match tag {
            IN_NULL => {
                out.push_str("null");
                Ok(true)
            }
            IN_UNDEFINED => {
                if in_array {
                    out.push_str("null");
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            IN_FALSE => {
                out.push_str("false");
                Ok(true)
            }
            IN_TRUE => {
                out.push_str("true");
                Ok(true)
            }
            IN_I32 => {
                let _ = write!(out, "{}", self.read_i32()?);
                Ok(true)
            }
            IN_F64 => {
                let value = self.read_f64()?;
                if value.is_finite() {
                    if value == 0.0 {
                        out.push('0');
                    } else {
                        let _ = write!(out, "{value}");
                    }
                } else {
                    out.push_str("null");
                }
                Ok(true)
            }
            IN_STR => {
                let text = self.read_str()?;
                push_json_escaped(out, text);
                Ok(true)
            }
            IN_LONE_SURROGATE => {
                out.push_str("\"\u{FFFD}\"");
                Ok(true)
            }
            IN_ARRAY => {
                let len = self.read_varint()?;
                if depth >= MAX_DEPTH {
                    return Ok(false);
                }
                out.push('[');
                let mut ok = true;
                for index in 0..len {
                    let item_tag = self.read_u8()?;
                    if ok {
                        if index > 0 {
                            out.push(',');
                        }
                        ok = self.write_json_value(item_tag, depth + 1, true, out)?;
                    } else {
                        self.skip_tag(item_tag, depth + 1)?;
                    }
                }
                out.push(']');
                Ok(ok)
            }
            IN_OBJ_DEF | IN_OBJ_REF | IN_OBJ_RAW | IN_OBJ_MIXED => {
                self.write_json_object(tag, depth, out)
            }
            IN_OTHER if in_array => {
                let desc = self.read_str()?;
                if desc.starts_with("Function") || desc.starts_with("Symbol") {
                    out.push_str("null");
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            other => {
                self.skip_tag(other, depth)?;
                Ok(false)
            }
        }
    }

    fn invalid_type(&mut self, tag: u8, depth: usize, expected: &dyn de::Expected) -> WireError {
        match self.unexpected_from_tag(tag, depth, expected) {
            Ok(error) | Err(error) => error,
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_bool_value(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<bool, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_FALSE => Ok(false),
            IN_TRUE => Ok(true),
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_signed_value(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<i64, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_RAW_U8 => Ok(i64::from(self.read_u8()?)),
            IN_I32 => Ok(i64::from(self.read_i32()?)),
            IN_F64 => {
                let value = self.read_f64()?;
                if is_safe_integer(value) {
                    Ok(value as i64)
                } else {
                    Err(de::Error::invalid_type(Unexpected::Float(value), expected))
                }
            }
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_unsigned_value(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<u64, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_RAW_U8 => Ok(u64::from(self.read_u8()?)),
            IN_I32 => {
                let value = self.read_i32()?;
                if value >= 0 {
                    Ok(value as u64)
                } else {
                    Err(de::Error::invalid_type(
                        Unexpected::Float(f64::from(value)),
                        expected,
                    ))
                }
            }
            IN_F64 => {
                let value = self.read_f64()?;
                if is_safe_integer(value) && value >= 0.0 {
                    Ok(value as u64)
                } else {
                    Err(de::Error::invalid_type(Unexpected::Float(value), expected))
                }
            }
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_i64_value(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<i64, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_BIGINT_I64 => self.read_i64(),
            IN_BIGINT_U64 => {
                let _ = self.read_u64()?;
                Err(WireError::message(
                    "Couldn't deserialize i64 from a BigInt outside i64::MIN..i64::MAX bounds",
                ))
            }
            IN_BIGINT_WIDE => {
                let _ = self.read_bigint_wide_u128()?;
                Err(WireError::message(
                    "Couldn't deserialize i64 from a BigInt outside i64::MIN..i64::MAX bounds",
                ))
            }
            IN_RAW_U8 => Ok(i64::from(self.read_u8()?)),
            IN_I32 => Ok(i64::from(self.read_i32()?)),
            IN_F64 => {
                let value = self.read_f64()?;
                if is_safe_integer(value) {
                    Ok(value as i64)
                } else {
                    Err(de::Error::invalid_type(Unexpected::Float(value), expected))
                }
            }
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_u64_value(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<u64, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_BIGINT_U64 => self.read_u64(),
            IN_BIGINT_I64 => {
                let value = self.read_i64()?;
                if value >= 0 {
                    Ok(value as u64)
                } else {
                    Err(WireError::message(
                        "Couldn't deserialize u64 from a BigInt outside u64::MIN..u64::MAX bounds",
                    ))
                }
            }
            IN_BIGINT_WIDE => {
                let _ = self.read_bigint_wide_u128()?;
                Err(WireError::message(
                    "Couldn't deserialize u64 from a BigInt outside u64::MIN..u64::MAX bounds",
                ))
            }
            IN_RAW_U8 => Ok(u64::from(self.read_u8()?)),
            IN_I32 => {
                let value = self.read_i32()?;
                if value >= 0 {
                    Ok(value as u64)
                } else {
                    Err(de::Error::invalid_type(
                        Unexpected::Float(f64::from(value)),
                        expected,
                    ))
                }
            }
            IN_F64 => {
                let value = self.read_f64()?;
                if is_safe_integer(value) && value >= 0.0 {
                    Ok(value as u64)
                } else {
                    Err(de::Error::invalid_type(Unexpected::Float(value), expected))
                }
            }
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_i128_value(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<i128, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_RAW_U8 => Ok(i128::from(self.read_u8()?)),
            IN_BIGINT_I64 => Ok(i128::from(self.read_i64()?)),
            IN_BIGINT_U64 => Ok(i128::from(self.read_u64()?)),
            IN_BIGINT_WIDE => {
                let Some((negative, magnitude)) = self.read_bigint_wide_u128()? else {
                    return Err(WireError::message(
                        "Couldn't deserialize i128 from a BigInt outside i128::MIN..i128::MAX bounds",
                    ));
                };
                let value = if negative {
                    0_i128.checked_sub_unsigned(magnitude)
                } else {
                    i128::try_from(magnitude).ok()
                };
                value.ok_or_else(|| {
                    WireError::message(
                        "Couldn't deserialize i128 from a BigInt outside i128::MIN..i128::MAX bounds",
                    )
                })
            }
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_u128_value(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<u128, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_RAW_U8 => Ok(u128::from(self.read_u8()?)),
            IN_BIGINT_U64 => Ok(u128::from(self.read_u64()?)),
            IN_BIGINT_I64 => {
                let value = self.read_i64()?;
                if value >= 0 {
                    Ok(value as u128)
                } else {
                    Err(WireError::message(
                        "Couldn't deserialize u128 from a BigInt outside u128::MIN..u128::MAX bounds",
                    ))
                }
            }
            IN_BIGINT_WIDE => match self.read_bigint_wide_u128()? {
                Some((false, magnitude)) => Ok(magnitude),
                _ => Err(WireError::message(
                    "Couldn't deserialize u128 from a BigInt outside u128::MIN..u128::MAX bounds",
                )),
            },
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_f64_value(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<f64, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_RAW_U8 => Ok(f64::from(self.read_u8()?)),
            IN_I32 => Ok(f64::from(self.read_i32()?)),
            IN_F64 => self.read_f64(),
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_char_value(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<char, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_STR => {
                let s = self.read_str()?;
                let mut chars = s.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => Ok(c),
                    _ => Err(de::Error::invalid_type(Unexpected::Str(s), expected)),
                }
            }
            IN_LONE_SURROGATE => Err(de::Error::invalid_type(
                Unexpected::Str("\u{FFFD}"),
                expected,
            )),
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_str_value(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<&'de str, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_STR => self.read_str(),
            IN_LONE_SURROGATE => Ok("\u{FFFD}"),
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_unit_value(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<(), WireError> {
        let tag = self.read_u8()?;
        if tag == IN_NULL || tag == IN_UNDEFINED {
            Ok(())
        } else {
            Err(self.invalid_type(tag, depth, expected))
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn peek_is_null_or_undef(&mut self) -> Result<bool, WireError> {
        let next = *self.bytes.get(self.pos).ok_or_else(unexpected_eof)?;
        if next == IN_NULL || next == IN_UNDEFINED {
            self.pos += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn begin_bytes_or_seq(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<BytesOrSeq<'_, 'de>, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_BYTES | IN_ARRAY_BUFFER => {
                let len = self.read_varint()?;
                Ok(BytesOrSeq::Bytes(self.read_slice(len)?))
            }
            IN_ARRAY | IN_ITERABLE => {
                let next = next_depth(depth)?;
                let remaining = self.read_varint()?;
                Ok(BytesOrSeq::Seq(WireSeqAccess {
                    reader: self,
                    depth: next,
                    kind: SeqKind::Stream { remaining },
                }))
            }
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn begin_seq(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<WireSeqAccess<'_, 'de>, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_ARRAY | IN_ITERABLE => {
                let next = next_depth(depth)?;
                let remaining = self.read_varint()?;
                Ok(WireSeqAccess {
                    reader: self,
                    depth: next,
                    kind: SeqKind::Stream { remaining },
                })
            }
            IN_BYTES => {
                let len = self.read_varint()?;
                let bytes = self.read_slice(len)?;
                Ok(WireSeqAccess {
                    reader: self,
                    depth,
                    kind: SeqKind::Bytes { bytes, index: 0 },
                })
            }
            IN_CYCLE_ARRAY | IN_TOO_DEEP => Err(depth_error()),
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }

    fn begin_map_from_tag(
        &mut self,
        tag: u8,
        depth: usize,
        allow_iterable: bool,
        expected: &dyn de::Expected,
    ) -> Result<WireMapAccess<'_, 'de>, WireError> {
        let (next, source) = match tag {
            IN_OBJ_DEF => {
                let next = next_depth(depth)?;
                let (shape_id, count) = self.read_obj_def()?;
                (
                    next,
                    MapSource::Shape {
                        shape_id,
                        index: 0,
                        count,
                    },
                )
            }
            IN_OBJ_REF => {
                let next = next_depth(depth)?;
                let (shape_id, count) = self.read_obj_ref()?;
                (
                    next,
                    MapSource::Shape {
                        shape_id,
                        index: 0,
                        count,
                    },
                )
            }
            IN_OBJ_RAW => {
                let next = next_depth(depth)?;
                let remaining = self.read_varint()?;
                (next, MapSource::RawObject { remaining })
            }
            IN_OBJ_MIXED => {
                let next = next_depth(depth)?;
                let enum_remaining = self.read_varint()?;
                let hidden_remaining = self.read_varint()?;
                (
                    next,
                    MapSource::MixedObject {
                        enum_remaining,
                        hidden_remaining,
                    },
                )
            }
            IN_MAP_ENTRIES => {
                let next = next_depth(depth)?;
                let remaining = self.read_varint()?;
                (next, MapSource::MapEntries { remaining })
            }
            IN_ITERABLE if allow_iterable => {
                let next = next_depth(depth)?;
                let remaining = self.read_varint()?;
                (next, MapSource::IterablePairs { remaining })
            }
            IN_CYCLE_OBJ | IN_TOO_DEEP => return Err(depth_error()),
            other => return Err(self.invalid_type(other, depth, expected)),
        };
        Ok(WireMapAccess {
            reader: self,
            depth: next,
            source,
        })
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn begin_map(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<WireMapAccess<'_, 'de>, WireError> {
        let tag = self.read_u8()?;
        self.begin_map_from_tag(tag, depth, /* allow_iterable */ true, expected)
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn begin_struct(
        &mut self,
        depth: usize,
        fields: &'static [&'static str],
        expected: &dyn de::Expected,
    ) -> Result<WireStructAccess<'_, 'de>, WireError> {
        let tag = self.read_u8()?;
        let (next, source) = match tag {
            IN_OBJ_DEF => {
                let next = next_depth(depth)?;
                let (shape_id, count) = self.read_obj_def()?;
                (
                    next,
                    StructSource::Shape {
                        shape_id,
                        index: 0,
                        count,
                    },
                )
            }
            IN_OBJ_REF => {
                let next = next_depth(depth)?;
                let (shape_id, count) = self.read_obj_ref()?;
                (
                    next,
                    StructSource::Shape {
                        shape_id,
                        index: 0,
                        count,
                    },
                )
            }
            IN_OBJ_RAW => {
                let next = next_depth(depth)?;
                let remaining = self.read_varint()?;
                (next, StructSource::Raw { remaining })
            }
            IN_OBJ_MIXED => {
                let next = next_depth(depth)?;
                let enum_count = self.read_varint()?;
                let hidden_count = self.read_varint()?;
                let remaining = enum_count
                    .checked_add(hidden_count)
                    .ok_or_else(|| WireError::message("object property count overflow"))?;
                (next, StructSource::Raw { remaining })
            }
            IN_MAP_ENTRIES => {
                let next = next_depth(depth)?;
                let count = self.read_varint()?;
                for _ in 0..count {
                    self.skip_value(next)?;
                    self.skip_value(next)?;
                }
                (next, StructSource::Raw { remaining: 0 })
            }
            IN_ITERABLE => {
                let next = next_depth(depth)?;
                let count = self.read_varint()?;
                for _ in 0..count {
                    self.skip_value(next)?;
                }
                (next, StructSource::Raw { remaining: 0 })
            }
            IN_CYCLE_OBJ | IN_TOO_DEEP => return Err(depth_error()),
            other => return Err(self.invalid_type(other, depth, expected)),
        };
        Ok(WireStructAccess {
            reader: self,
            depth: next,
            fields,
            source,
        })
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn begin_enum(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<WireEnumAccess<'_, 'de>, WireError> {
        let tag = self.read_u8()?;
        let (name, payload, trailing_skip, next) = match tag {
            IN_STR => (self.read_str()?, VariantPayload::Unit, 0, depth),
            IN_LONE_SURROGATE => ("\u{FFFD}", VariantPayload::Unit, 0, depth),
            IN_OBJ_DEF => {
                let next = next_depth(depth)?;
                let (shape_id, count) = self.read_obj_def()?;
                if count != 1 {
                    return Err(de::Error::invalid_length(count, &"1"));
                }
                (self.shapes[shape_id][0], VariantPayload::Stream, 0, next)
            }
            IN_OBJ_REF => {
                let next = next_depth(depth)?;
                let (shape_id, count) = self.read_obj_ref()?;
                if count != 1 {
                    return Err(de::Error::invalid_length(count, &"1"));
                }
                (self.shapes[shape_id][0], VariantPayload::Stream, 0, next)
            }
            IN_OBJ_RAW => {
                let next = next_depth(depth)?;
                let count = self.read_varint()?;
                if count != 1 {
                    return Err(de::Error::invalid_length(count, &"1"));
                }
                (self.read_str()?, VariantPayload::Stream, 0, next)
            }
            IN_OBJ_MIXED => {
                let next = next_depth(depth)?;
                let enum_count = self.read_varint()?;
                let hidden_count = self.read_varint()?;
                if enum_count != 1 {
                    return Err(de::Error::invalid_length(enum_count, &"1"));
                }
                (self.read_str()?, VariantPayload::Stream, hidden_count, next)
            }
            IN_CYCLE_OBJ | IN_TOO_DEEP => return Err(depth_error()),
            other => return Err(self.invalid_type(other, depth, expected)),
        };
        Ok(WireEnumAccess {
            tag: name,
            payload,
            trailing_skip,
            reader: self,
            depth: next,
        })
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_any_token(
        &mut self,
        depth: usize,
        expected: &dyn de::Expected,
    ) -> Result<AnyToken<'_, 'de>, WireError> {
        let tag = self.read_u8()?;
        match tag {
            IN_NULL | IN_UNDEFINED => Ok(AnyToken::Unit),
            IN_FALSE => Ok(AnyToken::Bool(false)),
            IN_TRUE => Ok(AnyToken::Bool(true)),
            IN_RAW_U8 => Ok(AnyToken::U8(self.read_u8()?)),
            IN_I32 => Ok(AnyToken::I64(i64::from(self.read_i32()?))),
            IN_F64 => {
                let value = self.read_f64()?;
                if is_safe_integer(value) {
                    Ok(AnyToken::I64(value as i64))
                } else {
                    Ok(AnyToken::F64(value))
                }
            }
            IN_BIGINT_I64 => Ok(AnyToken::I64(self.read_i64()?)),
            IN_BIGINT_U64 => Ok(AnyToken::U64(self.read_u64()?)),
            IN_BIGINT_WIDE => {
                let _ = self.read_bigint_wide_u128()?;
                Err(WireError::message(
                    "Couldn't deserialize i64 or u64 from a BigInt outside i64::MIN..u64::MAX bounds",
                ))
            }
            IN_STR => Ok(AnyToken::Str(self.read_str()?)),
            IN_LONE_SURROGATE => Ok(AnyToken::Str("\u{FFFD}")),
            IN_BYTES | IN_ARRAY_BUFFER => {
                let len = self.read_varint()?;
                Ok(AnyToken::Bytes(self.read_slice(len)?))
            }
            IN_ARRAY | IN_ITERABLE => {
                let next = next_depth(depth)?;
                let remaining = self.read_varint()?;
                Ok(AnyToken::Seq(WireSeqAccess {
                    reader: self,
                    depth: next,
                    kind: SeqKind::Stream { remaining },
                }))
            }
            IN_OBJ_DEF | IN_OBJ_REF | IN_OBJ_RAW | IN_OBJ_MIXED | IN_MAP_ENTRIES => {
                Ok(AnyToken::Map(self.begin_map_from_tag(
                    tag, depth, /* allow_iterable */ false, expected,
                )?))
            }
            IN_CYCLE_ARRAY | IN_CYCLE_OBJ | IN_TOO_DEEP => Err(depth_error()),
            other => Err(self.invalid_type(other, depth, expected)),
        }
    }
}

/// Append `text` as a JSON string literal to `out` without depending on `serde_json`.
#[cold]
#[inline(never)]
fn push_json_escaped(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cold]
#[inline(never)]
fn unexpected_eof() -> WireError {
    WireError::message("unexpected end of wire payload")
}

#[cold]
#[inline(never)]
fn format_js_debug_number(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else if value == f64::INFINITY {
        "Infinity".to_owned()
    } else if value == f64::NEG_INFINITY {
        "-Infinity".to_owned()
    } else if value == 0.0 {
        "0".to_owned()
    } else {
        value.to_string()
    }
}

#[inline]
fn is_safe_integer(value: f64) -> bool {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    value.is_finite() && value.trunc() == value && value.abs() <= MAX_SAFE_INTEGER
}

#[cold]
#[inline(never)]
fn depth_error() -> WireError {
    WireError::message(format!("must nest at most {MAX_DEPTH} levels deep"))
}

#[cfg_attr(not(target_arch = "wasm32"), inline)]
fn next_depth(depth: usize) -> Result<usize, WireError> {
    if depth < MAX_DEPTH {
        Ok(depth + 1)
    } else {
        Err(depth_error())
    }
}

enum BytesOrSeq<'a, 'de> {
    Bytes(&'de [u8]),
    Seq(WireSeqAccess<'a, 'de>),
}

enum AnyToken<'a, 'de> {
    Unit,
    Bool(bool),
    U8(u8),
    I64(i64),
    U64(u64),
    F64(f64),
    Str(&'de str),
    Bytes(&'de [u8]),
    Seq(WireSeqAccess<'a, 'de>),
    Map(WireMapAccess<'a, 'de>),
}

struct WireDeserializer<'a, 'de> {
    reader: &'a mut WireReader<'de>,
    depth: usize,
}

impl<'de> de::Deserializer<'de> for WireDeserializer<'_, 'de> {
    type Error = WireError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        match self.reader.read_any_token(self.depth, &visitor)? {
            AnyToken::Unit => visitor.visit_unit(),
            AnyToken::Bool(value) => visitor.visit_bool(value),
            AnyToken::U8(value) => visitor.visit_u8(value),
            AnyToken::I64(value) => visitor.visit_i64(value),
            AnyToken::U64(value) => visitor.visit_u64(value),
            AnyToken::F64(value) => visitor.visit_f64(value),
            AnyToken::Str(value) => visitor.visit_borrowed_str(value),
            AnyToken::Bytes(value) => visitor.visit_borrowed_bytes(value),
            AnyToken::Seq(access) => visitor.visit_seq(access),
            AnyToken::Map(access) => visitor.visit_map(access),
        }
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_bool_value(self.depth, &visitor)?;
        visitor.visit_bool(value)
    }

    fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_signed_value(self.depth, &visitor)?;
        visitor.visit_i64(value)
    }

    fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_signed_value(self.depth, &visitor)?;
        visitor.visit_i64(value)
    }

    fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_signed_value(self.depth, &visitor)?;
        visitor.visit_i64(value)
    }

    fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_i64_value(self.depth, &visitor)?;
        visitor.visit_i64(value)
    }

    fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_i128_value(self.depth, &visitor)?;
        visitor.visit_i128(value)
    }

    fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_unsigned_value(self.depth, &visitor)?;
        visitor.visit_u64(value)
    }

    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_unsigned_value(self.depth, &visitor)?;
        visitor.visit_u64(value)
    }

    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_unsigned_value(self.depth, &visitor)?;
        visitor.visit_u64(value)
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_u64_value(self.depth, &visitor)?;
        visitor.visit_u64(value)
    }

    fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_u128_value(self.depth, &visitor)?;
        visitor.visit_u128(value)
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_f64_value(self.depth, &visitor)?;
        visitor.visit_f64(value)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_f64_value(self.depth, &visitor)?;
        visitor.visit_f64(value)
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_char_value(self.depth, &visitor)?;
        visitor.visit_char(value)
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let value = self.reader.read_str_value(self.depth, &visitor)?;
        visitor.visit_borrowed_str(value)
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        match self.reader.begin_bytes_or_seq(self.depth, &visitor)? {
            BytesOrSeq::Bytes(bytes) => visitor.visit_borrowed_bytes(bytes),
            BytesOrSeq::Seq(access) => visitor.visit_seq(access),
        }
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        if self.reader.peek_is_null_or_undef()? {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        self.reader.read_unit_value(self.depth, &visitor)?;
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, WireError> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, WireError> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let access = self.reader.begin_seq(self.depth, &visitor)?;
        visitor.visit_seq(access)
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, WireError> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, WireError> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        let access = self.reader.begin_map(self.depth, &visitor)?;
        visitor.visit_map(access)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, WireError> {
        let access = self.reader.begin_struct(self.depth, fields, &visitor)?;
        visitor.visit_map(access)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, WireError> {
        let access = self.reader.begin_enum(self.depth, &visitor)?;
        visitor.visit_enum(access)
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, WireError> {
        self.reader.skip_value(self.depth)?;
        visitor.visit_unit()
    }
}

/// Pre-encoded `IN_RAW_U8` wire tokens for each `u8` so `IN_BYTES` sequences
/// reuse `WireDeserializer` instead of monomorphizing a second `SeqAccess`.
const BYTE_U8_TOKENS: [[u8; 2]; 256] = {
    let mut table = [[0_u8; 2]; 256];
    let mut index = 0;
    while index < 256 {
        table[index] = [IN_RAW_U8, index as u8];
        index += 1;
    }
    table
};

enum SeqKind<'de> {
    Stream { remaining: usize },
    Bytes { bytes: &'de [u8], index: usize },
}

struct WireSeqAccess<'a, 'de> {
    reader: &'a mut WireReader<'de>,
    depth: usize,
    kind: SeqKind<'de>,
}

impl<'de> de::SeqAccess<'de> for WireSeqAccess<'_, 'de> {
    type Error = WireError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, WireError> {
        let mut byte_reader;
        let reader = match &mut self.kind {
            SeqKind::Stream { remaining } => {
                if *remaining == 0 {
                    return Ok(None);
                }
                *remaining -= 1;
                &mut *self.reader
            }
            SeqKind::Bytes { bytes, index } => {
                let Some(&byte) = bytes.get(*index) else {
                    return Ok(None);
                };
                *index += 1;
                byte_reader = WireReader::new(&BYTE_U8_TOKENS[usize::from(byte)]);
                &mut byte_reader
            }
        };
        seed.deserialize(WireDeserializer {
            reader,
            depth: self.depth,
        })
        .map(Some)
    }

    fn size_hint(&self) -> Option<usize> {
        Some(match &self.kind {
            SeqKind::Stream { remaining } => (*remaining).min(self.reader.remaining()),
            SeqKind::Bytes { bytes, index } => bytes.len() - *index,
        })
    }
}

#[inline]
fn field_matches(fields: &'static [&'static str], index_hint: usize, key: &str) -> bool {
    fields.get(index_hint).is_some_and(|&field| field == key) || fields.contains(&key)
}

enum StructSource {
    Shape {
        shape_id: usize,
        index: usize,
        count: usize,
    },
    Raw {
        remaining: usize,
    },
}

/// Lean `MapAccess` for `deserialize_struct` that yields only `&'de str` keys
/// so struct visitors never instantiate `WireDeserializer` for field enums.
struct WireStructAccess<'a, 'de> {
    reader: &'a mut WireReader<'de>,
    depth: usize,
    fields: &'static [&'static str],
    source: StructSource,
}

impl<'de> WireStructAccess<'_, 'de> {
    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn next_field_key(&mut self) -> Result<Option<&'de str>, WireError> {
        match &mut self.source {
            StructSource::Shape {
                shape_id,
                index,
                count,
            } => {
                while *index < *count {
                    let current = *index;
                    let key = self.reader.shapes[*shape_id][current];
                    *index = current + 1;
                    if !field_matches(self.fields, current, key) {
                        self.reader.skip_value(self.depth)?;
                        continue;
                    }
                    return Ok(Some(key));
                }
                Ok(None)
            }
            StructSource::Raw { remaining } => {
                while *remaining > 0 {
                    *remaining -= 1;
                    let key = self.reader.read_str()?;
                    if !self.fields.contains(&key) {
                        self.reader.skip_value(self.depth)?;
                        continue;
                    }
                    return Ok(Some(key));
                }
                Ok(None)
            }
        }
    }
}

impl<'de> de::MapAccess<'de> for WireStructAccess<'_, 'de> {
    type Error = WireError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, WireError> {
        match self.next_field_key()? {
            Some(key) => seed
                .deserialize(de::value::BorrowedStrDeserializer::new(key))
                .map(Some),
            None => Ok(None),
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, WireError> {
        seed.deserialize(WireDeserializer {
            reader: self.reader,
            depth: self.depth,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        None
    }
}

enum MapSource {
    Shape {
        shape_id: usize,
        index: usize,
        count: usize,
    },
    RawObject {
        remaining: usize,
    },
    MixedObject {
        enum_remaining: usize,
        hidden_remaining: usize,
    },
    MapEntries {
        remaining: usize,
    },
    IterablePairs {
        remaining: usize,
    },
}

enum MapKey<'de> {
    Borrowed(&'de str),
    Stream,
}

struct WireMapAccess<'a, 'de> {
    reader: &'a mut WireReader<'de>,
    depth: usize,
    source: MapSource,
}

impl<'de> WireMapAccess<'_, 'de> {
    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn next_map_key(&mut self) -> Result<Option<MapKey<'de>>, WireError> {
        match &mut self.source {
            MapSource::Shape {
                shape_id,
                index,
                count,
            } => {
                if *index >= *count {
                    return Ok(None);
                }
                let current = *index;
                *index = current + 1;
                Ok(Some(MapKey::Borrowed(
                    self.reader.shapes[*shape_id][current],
                )))
            }
            MapSource::RawObject { remaining } => {
                if *remaining == 0 {
                    return Ok(None);
                }
                *remaining -= 1;
                Ok(Some(MapKey::Borrowed(self.reader.read_str()?)))
            }
            MapSource::MixedObject {
                enum_remaining,
                hidden_remaining,
            } => {
                if *enum_remaining == 0 {
                    if *hidden_remaining > 0 {
                        let skip = *hidden_remaining;
                        *hidden_remaining = 0;
                        self.reader.skip_raw_entries(skip, self.depth)?;
                    }
                    return Ok(None);
                }
                *enum_remaining -= 1;
                Ok(Some(MapKey::Borrowed(self.reader.read_str()?)))
            }
            MapSource::MapEntries { remaining } => {
                if *remaining == 0 {
                    return Ok(None);
                }
                *remaining -= 1;
                Ok(Some(MapKey::Stream))
            }
            MapSource::IterablePairs { remaining } => {
                if *remaining == 0 {
                    return Ok(None);
                }
                *remaining -= 1;
                let tag = self.reader.read_u8()?;
                if tag != IN_ARRAY && tag != IN_ITERABLE {
                    return Err(de::Error::invalid_type(
                        Unexpected::Other("non-pair"),
                        &"a [key, value] pair",
                    ));
                }
                let len = self.reader.read_varint()?;
                if len != 2 {
                    return Err(de::Error::invalid_length(len, &"2"));
                }
                Ok(Some(MapKey::Stream))
            }
        }
    }
}

impl<'de> de::MapAccess<'de> for WireMapAccess<'_, 'de> {
    type Error = WireError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, WireError> {
        match self.next_map_key()? {
            Some(MapKey::Borrowed(key)) => seed
                .deserialize(de::value::BorrowedStrDeserializer::new(key))
                .map(Some),
            Some(MapKey::Stream) => seed
                .deserialize(WireDeserializer {
                    reader: self.reader,
                    depth: self.depth,
                })
                .map(Some),
            None => Ok(None),
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, WireError> {
        seed.deserialize(WireDeserializer {
            reader: self.reader,
            depth: self.depth,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        let count = match self.source {
            MapSource::Shape { index, count, .. } => count - index,
            MapSource::RawObject { remaining }
            | MapSource::MapEntries { remaining }
            | MapSource::IterablePairs { remaining } => remaining,
            MapSource::MixedObject { enum_remaining, .. } => enum_remaining,
        };
        Some(count.min(self.reader.remaining()))
    }
}

enum VariantPayload {
    Unit,
    Stream,
}

struct WireEnumAccess<'a, 'de> {
    tag: &'de str,
    payload: VariantPayload,
    trailing_skip: usize,
    reader: &'a mut WireReader<'de>,
    depth: usize,
}

impl<'a, 'de> de::EnumAccess<'de> for WireEnumAccess<'a, 'de> {
    type Error = WireError;
    type Variant = WireVariantAccess<'a, 'de>;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), WireError> {
        let variant = seed.deserialize(de::value::BorrowedStrDeserializer::new(self.tag))?;
        Ok((
            variant,
            WireVariantAccess {
                payload: self.payload,
                trailing_skip: self.trailing_skip,
                reader: self.reader,
                depth: self.depth,
            },
        ))
    }
}

/// Synthetic 1-byte `IN_UNDEFINED` payload used when a bare string selects a
/// data-carrying enum variant (such as `"pause"` for `Pause(Option<f64>)`).
const UNDEFINED_PAYLOAD: [u8; 1] = [IN_UNDEFINED];

struct WireVariantAccess<'a, 'de> {
    payload: VariantPayload,
    trailing_skip: usize,
    reader: &'a mut WireReader<'de>,
    depth: usize,
}

impl WireVariantAccess<'_, '_> {
    #[cold]
    #[inline(never)]
    fn skip_trailing(
        reader: &mut WireReader<'_>,
        count: usize,
        depth: usize,
    ) -> Result<(), WireError> {
        reader.skip_raw_entries(count, depth)
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn read_unit_variant(self) -> Result<(), WireError> {
        match self.payload {
            VariantPayload::Unit => Ok(()),
            VariantPayload::Stream => {
                self.reader.read_unit_value(self.depth, &"unit")?;
                if self.trailing_skip > 0 {
                    Self::skip_trailing(self.reader, self.trailing_skip, self.depth)?;
                }
                Ok(())
            }
        }
    }
}

impl<'de> de::VariantAccess<'de> for WireVariantAccess<'_, 'de> {
    type Error = WireError;

    fn unit_variant(self) -> Result<(), WireError> {
        self.read_unit_variant()
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, WireError> {
        let mut synthetic;
        let (reader, trailing) = match self.payload {
            VariantPayload::Unit => {
                synthetic = WireReader::new(&UNDEFINED_PAYLOAD);
                (&mut synthetic, 0)
            }
            VariantPayload::Stream => (self.reader, self.trailing_skip),
        };
        let value = seed.deserialize(WireDeserializer {
            reader,
            depth: self.depth,
        })?;
        if trailing > 0 {
            Self::skip_trailing(reader, trailing, self.depth)?;
        }
        Ok(value)
    }

    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, WireError> {
        let mut synthetic;
        let (reader, trailing) = match self.payload {
            VariantPayload::Unit => {
                synthetic = WireReader::new(&UNDEFINED_PAYLOAD);
                (&mut synthetic, 0)
            }
            VariantPayload::Stream => (self.reader, self.trailing_skip),
        };
        let value = de::Deserializer::deserialize_tuple(
            WireDeserializer {
                reader,
                depth: self.depth,
            },
            len,
            visitor,
        )?;
        if trailing > 0 {
            Self::skip_trailing(reader, trailing, self.depth)?;
        }
        Ok(value)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, WireError> {
        let mut synthetic;
        let (reader, trailing) = match self.payload {
            VariantPayload::Unit => {
                synthetic = WireReader::new(&UNDEFINED_PAYLOAD);
                (&mut synthetic, 0)
            }
            VariantPayload::Stream => (self.reader, self.trailing_skip),
        };
        let value = de::Deserializer::deserialize_struct(
            WireDeserializer {
                reader,
                depth: self.depth,
            },
            "",
            fields,
            visitor,
        )?;
        if trailing > 0 {
            Self::skip_trailing(reader, trailing, self.depth)?;
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Serialize};

    use super::*;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Point {
        x: f64,
        y: f64,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    enum Shape {
        Empty,
        Radius(f64),
        Pair(i32, String),
        Box { width: u32, height: u32 },
    }

    fn encode_varint(buf: &mut Vec<u8>, mut v: u32) {
        while v >= 0x80 {
            buf.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        buf.push(v as u8);
    }

    fn encode_raw_str(buf: &mut Vec<u8>, s: &str) {
        encode_varint(buf, s.len() as u32);
        buf.extend_from_slice(s.as_bytes());
    }

    #[test]
    fn outbound_interns_repeated_struct_shapes_and_pools_utf16_strings() {
        let points = vec![
            Point { x: 1.0, y: 2.0 },
            Point { x: 3.5, y: 4.5 },
            Point { x: -1.0, y: 0.0 },
        ];
        let payload = with_serialized(&points, |bytes| Ok::<_, WireError>(bytes.to_vec()))
            .expect("serialize points");
        let shapes_offset = u32::from_le_bytes(payload[0..4].try_into().expect("u32")) as usize;
        let strings_offset = u32::from_le_bytes(payload[4..8].try_into().expect("u32")) as usize;
        assert!(shapes_offset > 8);
        assert!(strings_offset > shapes_offset);
        // Only one shape ("x", "y") is recorded for all three structs.
        assert_eq!(payload[shapes_offset], 1);
        assert_eq!(payload[shapes_offset + 1], 2);

        // Non-ASCII surrogate pair emoji counts as 2 UTF-16 code units.
        let emoji = "a🚀b";
        let str_payload = with_serialized(&emoji, |bytes| Ok::<_, WireError>(bytes.to_vec()))
            .expect("serialize emoji");
        let str_offset = u32::from_le_bytes(str_payload[4..8].try_into().expect("u32")) as usize;
        assert_eq!(str_payload[8], OUT_STR);
        assert_eq!(str_payload[9], 4);
        assert_eq!(&str_payload[str_offset..], emoji.as_bytes());
    }

    #[test]
    fn inbound_decodes_interned_shapes_and_skipped_nested_shapes() {
        let mut buf = Vec::new();
        buf.push(IN_ARRAY);
        encode_varint(&mut buf, 2);
        // Element 0 defines shape 0 (`extra`, `x`, `y`) with nested shape 1 (`k`) skipped by `Point`.
        buf.push(IN_OBJ_DEF);
        buf.extend_from_slice(&0_u16.to_le_bytes());
        encode_varint(&mut buf, 3);
        encode_raw_str(&mut buf, "extra");
        encode_raw_str(&mut buf, "x");
        encode_raw_str(&mut buf, "y");
        buf.push(IN_OBJ_DEF);
        buf.extend_from_slice(&1_u16.to_le_bytes());
        encode_varint(&mut buf, 1);
        encode_raw_str(&mut buf, "k");
        buf.push(IN_I32);
        buf.extend_from_slice(&1_i32.to_le_bytes());
        buf.push(IN_I32);
        buf.extend_from_slice(&3_i32.to_le_bytes());
        buf.push(IN_F64);
        buf.extend_from_slice(&4.5_f64.to_le_bytes());

        // Element 1 references both shapes, verifying shape 1 stayed registered when skipped.
        buf.push(IN_OBJ_REF);
        buf.extend_from_slice(&0_u16.to_le_bytes());
        buf.push(IN_OBJ_REF);
        buf.extend_from_slice(&1_u16.to_le_bytes());
        buf.push(IN_I32);
        buf.extend_from_slice(&2_i32.to_le_bytes());
        buf.push(IN_I32);
        buf.extend_from_slice(&7_i32.to_le_bytes());
        buf.push(IN_I32);
        buf.extend_from_slice(&8_i32.to_le_bytes());

        let decoded: Vec<Point> = from_bytes(&buf).expect("decode points with skipped shape");
        assert_eq!(
            decoded,
            vec![Point { x: 3.0, y: 4.5 }, Point { x: 7.0, y: 8.0 }]
        );
    }

    #[test]
    fn inbound_reports_exact_cycle_and_depth_errors() {
        let mut buf = Vec::new();
        buf.push(IN_ARRAY);
        encode_varint(&mut buf, 1);
        buf.push(IN_OBJ_DEF);
        buf.extend_from_slice(&0_u16.to_le_bytes());
        encode_varint(&mut buf, 2);
        encode_raw_str(&mut buf, "x");
        encode_raw_str(&mut buf, "y");
        buf.push(IN_ARRAY);
        encode_varint(&mut buf, 1);
        buf.push(IN_CYCLE_ARRAY);
        buf.push(IN_I32);
        buf.extend_from_slice(&0_i32.to_le_bytes());

        let error = from_bytes::<Vec<Point>>(&buf).expect_err("cyclic x fails");
        assert_eq!(
            error.to_string(),
            "invalid type: JsValue([[…]]), expected f64"
        );

        let cyclic = [IN_ARRAY, 1, IN_CYCLE_ARRAY];
        let error = from_bytes::<serde_json::Value>(&cyclic).expect_err("cyclic json fails");
        assert_eq!(error.to_string(), "must nest at most 128 levels deep");
    }

    #[test]
    fn inbound_decodes_enums_bigints_and_maps() {
        let mut buf = Vec::new();
        buf.push(IN_STR);
        encode_raw_str(&mut buf, "Empty");
        assert_eq!(
            from_bytes::<Shape>(&buf).expect("unit variant"),
            Shape::Empty
        );

        buf.clear();
        buf.push(IN_OBJ_DEF);
        buf.extend_from_slice(&0_u16.to_le_bytes());
        encode_varint(&mut buf, 1);
        encode_raw_str(&mut buf, "Box");
        buf.push(IN_OBJ_DEF);
        buf.extend_from_slice(&1_u16.to_le_bytes());
        encode_varint(&mut buf, 2);
        encode_raw_str(&mut buf, "width");
        encode_raw_str(&mut buf, "height");
        buf.push(IN_I32);
        buf.extend_from_slice(&10_i32.to_le_bytes());
        buf.push(IN_I32);
        buf.extend_from_slice(&20_i32.to_le_bytes());
        assert_eq!(
            from_bytes::<Shape>(&buf).expect("struct variant"),
            Shape::Box {
                width: 10,
                height: 20,
            }
        );

        buf.clear();
        buf.push(IN_BIGINT_U64);
        buf.extend_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(from_bytes::<u64>(&buf).expect("u64 max"), u64::MAX);
        assert!(
            from_bytes::<i64>(&buf)
                .expect_err("u64::MAX overflows i64")
                .to_string()
                .contains("outside i64::MIN..i64::MAX bounds")
        );

        buf.clear();
        buf.push(IN_OBJ_RAW);
        encode_varint(&mut buf, 1);
        encode_raw_str(&mut buf, "__proto__");
        buf.push(IN_I32);
        buf.extend_from_slice(&42_i32.to_le_bytes());
        let map: BTreeMap<String, i32> = from_bytes(&buf).expect("map with __proto__");
        assert_eq!(map.get("__proto__"), Some(&42));
    }

    #[test]
    fn inbound_rejects_untrusted_counts_and_deep_skipped_values() {
        let mut huge_def = vec![IN_OBJ_DEF, 0, 0];
        encode_varint(&mut huge_def, u32::MAX);
        assert!(from_bytes::<Point>(&huge_def).is_err());

        let mut huge_array = vec![IN_ARRAY];
        encode_varint(&mut huge_array, u32::MAX);
        assert!(from_bytes::<Vec<u8>>(&huge_array).is_err());

        let mut huge_raw = vec![IN_OBJ_RAW];
        encode_varint(&mut huge_raw, u32::MAX);
        assert!(from_bytes::<BTreeMap<String, i32>>(&huge_raw).is_err());

        // 200k-deep nested array inside an ignored struct field must hit MAX_DEPTH instead of overflowing the stack.
        let mut deep_skip = Vec::new();
        deep_skip.push(IN_OBJ_RAW);
        encode_varint(&mut deep_skip, 3);
        encode_raw_str(&mut deep_skip, "extra");
        for _ in 0..200_000 {
            deep_skip.push(IN_ARRAY);
            encode_varint(&mut deep_skip, 1);
        }
        deep_skip.push(IN_NULL);
        encode_raw_str(&mut deep_skip, "x");
        deep_skip.push(IN_I32);
        deep_skip.extend_from_slice(&1_i32.to_le_bytes());
        encode_raw_str(&mut deep_skip, "y");
        deep_skip.push(IN_I32);
        deep_skip.extend_from_slice(&2_i32.to_le_bytes());
        let error = from_bytes::<Point>(&deep_skip).expect_err("deep skipped field must fail");
        assert_eq!(error.to_string(), "must nest at most 128 levels deep");
    }

    #[test]
    fn inbound_filters_struct_fields_and_deferred_throws() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Strict {
            version: String,
        }

        let mut buf = Vec::new();
        buf.push(IN_OBJ_DEF);
        buf.extend_from_slice(&0_u16.to_le_bytes());
        encode_varint(&mut buf, 2);
        encode_raw_str(&mut buf, "version");
        encode_raw_str(&mut buf, "junk");
        buf.push(IN_STR);
        encode_raw_str(&mut buf, "v1");
        buf.push(IN_THROWN);
        encode_varint(&mut buf, 0);

        // Extra keys and throwing getters on them are skipped for structs, matching serde-wasm-bindgen.
        let decoded: Strict = from_bytes(&buf).expect("extra throwing field ignored");
        assert_eq!(
            decoded,
            Strict {
                version: "v1".to_owned()
            }
        );

        // A throwing getter on a field the struct actually reads propagates as WireError::Thrown.
        let mut read_throw = Vec::new();
        read_throw.push(IN_OBJ_RAW);
        encode_varint(&mut read_throw, 1);
        encode_raw_str(&mut read_throw, "version");
        read_throw.push(IN_THROWN);
        encode_varint(&mut read_throw, 7);
        assert_eq!(
            from_bytes::<Strict>(&read_throw).expect_err("read throwing field fails"),
            WireError::thrown(7)
        );

        // Maps read every enumerable key, so a throwing getter propagates.
        let mut map_throw = Vec::new();
        map_throw.push(IN_OBJ_RAW);
        encode_varint(&mut map_throw, 1);
        encode_raw_str(&mut map_throw, "k");
        map_throw.push(IN_THROWN);
        encode_varint(&mut map_throw, 3);
        assert_eq!(
            from_bytes::<BTreeMap<String, i32>>(&map_throw).expect_err("map throwing value fails"),
            WireError::thrown(3)
        );
    }

    #[test]
    fn inbound_handles_mixed_enumerable_and_hidden_properties() {
        let mut buf = Vec::new();
        buf.push(IN_ARRAY);
        encode_varint(&mut buf, 2);
        buf.push(IN_OBJ_MIXED);
        encode_varint(&mut buf, 1);
        encode_varint(&mut buf, 1);
        encode_raw_str(&mut buf, "x");
        buf.push(IN_I32);
        encode_varint_i32(&mut buf, 3);
        encode_raw_str(&mut buf, "y");
        buf.push(IN_I32);
        encode_varint_i32(&mut buf, 4);
        buf.push(IN_OBJ_RAW);
        encode_varint(&mut buf, 2);
        encode_raw_str(&mut buf, "x");
        buf.push(IN_I32);
        encode_varint_i32(&mut buf, 5);
        encode_raw_str(&mut buf, "y");
        buf.push(IN_I32);
        encode_varint_i32(&mut buf, 6);

        let points: Vec<Point> = from_bytes(&buf).expect("struct reads hidden property");
        assert_eq!(
            points,
            vec![Point { x: 3.0, y: 4.0 }, Point { x: 5.0, y: 6.0 }]
        );

        let maps: Vec<BTreeMap<String, f64>> =
            from_bytes(&buf).expect("map skips hidden property and stays aligned");
        assert_eq!(maps[0], BTreeMap::from([("x".to_owned(), 3.0)]));
        assert_eq!(
            maps[1],
            BTreeMap::from([("x".to_owned(), 5.0), ("y".to_owned(), 6.0)])
        );

        let mut enum_buf = Vec::new();
        enum_buf.push(IN_ARRAY);
        encode_varint(&mut enum_buf, 2);
        enum_buf.push(IN_OBJ_MIXED);
        encode_varint(&mut enum_buf, 1);
        encode_varint(&mut enum_buf, 1);
        encode_raw_str(&mut enum_buf, "Radius");
        enum_buf.push(IN_F64);
        enum_buf.extend_from_slice(&5.5_f64.to_le_bytes());
        encode_raw_str(&mut enum_buf, "hidden");
        enum_buf.push(IN_I32);
        encode_varint_i32(&mut enum_buf, 99);
        enum_buf.push(IN_STR);
        encode_raw_str(&mut enum_buf, "Empty");

        let shapes: Vec<Shape> = from_bytes(&enum_buf).expect("enum skips hidden property");
        assert_eq!(shapes, vec![Shape::Radius(5.5), Shape::Empty]);
    }

    fn encode_varint_i32(buf: &mut Vec<u8>, value: i32) {
        buf.extend_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn inbound_matches_serde_wasm_bindgen_edge_cases_and_debug_text() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Action {
            Pause(Option<f64>),
        }

        let mut bare = vec![IN_STR];
        encode_raw_str(&mut bare, "pause");
        assert_eq!(
            from_bytes::<Action>(&bare).expect("bare string optional variant"),
            Action::Pause(None)
        );

        let mut lone = vec![IN_LONE_SURROGATE];
        lone.extend_from_slice(&0xd800_u16.to_le_bytes());
        assert!(from_bytes::<char>(&lone).is_err());
        assert_eq!(
            from_bytes::<String>(&lone).expect("lone surrogate in string"),
            "\u{fffd}"
        );

        let mut ab = vec![IN_ARRAY_BUFFER];
        encode_varint(&mut ab, 3);
        ab.extend_from_slice(&[1, 2, 3]);
        let ab_seq_err = from_bytes::<Vec<u8>>(&ab).expect_err("ArrayBuffer is not a sequence");
        assert_eq!(
            ab_seq_err.to_string(),
            "invalid type: JsValue(ArrayBuffer), expected a sequence"
        );

        struct BytesOnly(Vec<u8>);
        impl<'de> Deserialize<'de> for BytesOnly {
            fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct BytesVisitor;
                impl de::Visitor<'_> for BytesVisitor {
                    type Value = BytesOnly;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("bytes")
                    }
                    fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                        Ok(BytesOnly(v.to_vec()))
                    }
                }
                deserializer.deserialize_bytes(BytesVisitor)
            }
        }
        assert_eq!(
            from_bytes::<BytesOnly>(&ab)
                .expect("ArrayBuffer as bytes")
                .0,
            [1, 2, 3]
        );

        let mut bigint = vec![IN_BIGINT_I64];
        bigint.extend_from_slice(&42_i64.to_le_bytes());
        assert_eq!(
            from_bytes::<String>(&bigint)
                .expect_err("BigInt for string")
                .to_string(),
            "invalid type: JsValue(BigInt), expected a string"
        );

        let mut obj = vec![IN_OBJ_RAW];
        encode_varint(&mut obj, 1);
        encode_raw_str(&mut obj, "a");
        obj.push(IN_I32);
        obj.extend_from_slice(&1_i32.to_le_bytes());
        assert_eq!(
            from_bytes::<f64>(&obj)
                .expect_err("Object for f64")
                .to_string(),
            "invalid type: JsValue(Object({\"a\":1})), expected f64"
        );
    }

    #[test]
    fn inbound_decodes_uint8array_into_wide_integer_and_numeric_sequences() {
        let mut bytes = vec![IN_BYTES];
        encode_varint(&mut bytes, 3);
        bytes.extend_from_slice(&[0, 7, 255]);

        assert_eq!(
            from_bytes::<Vec<u128>>(&bytes).expect("Uint8Array as Vec<u128>"),
            vec![0_u128, 7, 255]
        );
        assert_eq!(
            from_bytes::<Vec<i128>>(&bytes).expect("Uint8Array as Vec<i128>"),
            vec![0_i128, 7, 255]
        );
        assert_eq!(
            from_bytes::<Vec<u8>>(&bytes).expect("Uint8Array as Vec<u8>"),
            vec![0_u8, 7, 255]
        );
        assert_eq!(
            from_bytes::<Vec<f64>>(&bytes).expect("Uint8Array as Vec<f64>"),
            vec![0.0, 7.0, 255.0]
        );
        assert_eq!(
            from_bytes::<Vec<serde_json::Value>>(&bytes).expect("Uint8Array as JSON array"),
            vec![
                serde_json::json!(0),
                serde_json::json!(7),
                serde_json::json!(255)
            ]
        );
        assert!(from_bytes::<Vec<i8>>(&bytes).is_err());

        let mut single = vec![IN_BYTES];
        encode_varint(&mut single, 1);
        single.push(7);
        assert_eq!(
            from_bytes::<Vec<i8>>(&single).expect("in-range Uint8Array as Vec<i8>"),
            vec![7_i8]
        );
        assert_eq!(
            from_bytes::<Vec<String>>(&single)
                .expect_err("Uint8Array as Vec<String>")
                .to_string(),
            "invalid type: integer `7`, expected a string"
        );
    }
}
