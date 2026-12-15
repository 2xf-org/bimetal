//! Deserialize JavaScript values as serde-wasm-bindgen 0.6 does, so that an
//! argument reads alike in the Wasm module and the Node.js addon: the same
//! checks in the same order, own enumerable keys for objects, a bigint or a
//! safe integer for a 64-bit integer, and the same messages.
//!
//! Where serde-wasm-bindgen catches an exception, while it iterates a value,
//! the exception becomes the message of the argument's `TypeError`. Where an
//! exception would trap the Wasm module, such as one that a getter throws, it
//! stays pending here, and the call throws it. A value nested past
//! [`MAX_DEPTH`] fails here, where serde-wasm-bindgen would recurse until the
//! stack overflows.

use std::cell::Cell;
use std::fmt::Display;
use std::{slice, vec};

use serde::de::value::StrDeserializer;
use serde::de::{self, DeserializeOwned, DeserializeSeed, IntoDeserializer, Unexpected, Visitor};

use super::names::Names;
use crate::runtime::node::{BigIntValue, Element, Env, Error, Kind, State, Value};

impl de::Error for Error {
    fn custom<T: Display>(message: T) -> Self {
        Self::Message(message.to_string())
    }
}

/// How deep arrays and objects may nest in a value that Rust reads or
/// describes, as in serde_json. Deeper recursion could overflow the native
/// stack, which would end the Node.js process.
const MAX_DEPTH: usize = 128;

/// Deserialize `T` from a JavaScript value.
pub(super) fn from_value<T: DeserializeOwned>(value: Value<'_>) -> Result<T, Error> {
    let context = Context::new(value.env());
    let scope = Scope {
        context: &context,
        depth: 0,
    };
    T::deserialize(scope.read(value))
}

/// Shared state for one conversion: interned field names, plus cached
/// environment handles that would otherwise require repeated Node-API lookups.
struct Context<'env> {
    env: Env<'env>,
    names: Names<'env>,
    state: Cell<Option<&'env State>>,
    iterator_symbol: Cell<Option<Value<'env>>>,
}

impl<'env> Context<'env> {
    fn new(env: Env<'env>) -> Self {
        Self {
            env,
            names: Names::new(env),
            state: Cell::new(None),
            iterator_symbol: Cell::new(None),
        }
    }

    fn state(&self) -> Result<&'env State, Error> {
        if let Some(state) = self.state.get() {
            return Ok(state);
        }
        let state = self.env.state()?;
        self.state.set(Some(state));
        Ok(state)
    }

    fn iterator_symbol(&self) -> Result<Value<'env>, Error> {
        if let Some(symbol) = self.iterator_symbol.get() {
            return Ok(symbol);
        }
        let symbol = self.state()?.iterator_symbol(self.env)?;
        self.iterator_symbol.set(Some(symbol));
        Ok(symbol)
    }

    fn is_map(&self, value: Value<'env>) -> Result<bool, Error> {
        self.state()?.is_map(self.env, value)
    }
}

/// Where a value sits in the conversion that reads it: the conversion's
/// context, and how many arrays and objects hold the value.
#[derive(Clone, Copy)]
struct Scope<'context, 'env> {
    context: &'context Context<'env>,
    depth: usize,
}

impl<'context, 'env> Scope<'context, 'env> {
    /// Return the deserializer of `value` in this scope.
    fn read(self, value: Value<'env>) -> Deserializer<'context, 'env> {
        Deserializer {
            value,
            kind: Cell::new(None),
            scope: self,
        }
    }

    /// Return the deserializer of `value` with its already-queried `kind`.
    fn read_known(self, value: Value<'env>, kind: Kind) -> Deserializer<'context, 'env> {
        Deserializer {
            value,
            kind: Cell::new(Some(kind)),
            scope: self,
        }
    }

    /// Return the scope of the values inside an array or object in this
    /// scope, or an error past [`MAX_DEPTH`].
    fn inner(self) -> Result<Self, Error> {
        if self.depth < MAX_DEPTH {
            Ok(Self {
                depth: self.depth + 1,
                ..self
            })
        } else {
            Err(Error::Message(format!(
                "must nest at most {MAX_DEPTH} levels deep"
            )))
        }
    }
}

/// A JavaScript value that Serde reads.
struct Deserializer<'context, 'env> {
    value: Value<'env>,
    kind: Cell<Option<Kind>>,
    scope: Scope<'context, 'env>,
}

/// Return whether `value` is an integer that a number holds exactly, as
/// `Number.isSafeInteger` does.
fn is_safe_integer(value: f64) -> bool {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    value.is_finite() && value.trunc() == value && value.abs() <= MAX_SAFE_INTEGER
}

/// Report a value of the wrong type for `expected` without taking `&Context`,
/// so scalar deserializers never spill their context onto the stack.
#[cold]
fn invalid_type_of(value: Value<'_>, expected: &dyn de::Expected) -> Error {
    match unexpected_of(value, expected) {
        Ok(error) | Err(error) => error,
    }
}

/// Describe `value` as serde-wasm-bindgen does in the error for a value of the
/// wrong type: by its type, or as wasm-bindgen debugs it.
fn unexpected_of(value: Value<'_>, expected: &dyn de::Expected) -> Result<Error, Error> {
    let text;
    let unexpected = match value.kind()? {
        Kind::Undefined | Kind::Null => Unexpected::Unit,
        Kind::Boolean => Unexpected::Bool(value.as_bool()?),
        Kind::Number => Unexpected::Float(value.as_f64()?),
        Kind::String => {
            text = value.as_string()?;
            Unexpected::Str(&text)
        }
        _ if value.typed_array_type()? == Some(u8::TYPE) || value.is_array_buffer()? => {
            Unexpected::Bytes(&[])
        }
        _ => {
            text = format!("JsValue({})", debug_string(value, &mut Vec::new())?);
            Unexpected::Other(&text)
        }
    };
    Ok(de::Error::invalid_type(unexpected, expected))
}

/// Turn an exception that JavaScript code threw into the message of the
/// argument's error, as serde-wasm-bindgen does where it catches one: the
/// exception's `String()`, without the prefix `Error: `.
fn caught<'env>(env: Env<'env>, result: Result<Value<'env>, Error>) -> Result<Value<'env>, Error> {
    let Err(Error::Pending) = result else {
        return result;
    };
    let Some(exception) = env.take_exception() else {
        return Err(Error::Pending);
    };
    let text = exception.to_js_string()?;
    Err(Error::Message(match text.strip_prefix("Error: ") {
        Some(message) => message.to_owned(),
        None => text,
    }))
}

/// A JavaScript iterator, which serde-wasm-bindgen reads through
/// `js_sys::try_iter`.
struct JsIterator<'env> {
    iterator: Value<'env>,
    next: Value<'env>,
}

impl<'env> JsIterator<'env> {
    /// Return the iterator of `value`, or `None` when it is not iterable.
    fn of(context: &Context<'env>, value: Value<'env>, kind: Kind) -> Result<Option<Self>, Error> {
        let env = value.env();
        if !matches!(kind, Kind::Object | Kind::Function) {
            // `js_sys::try_iter` reads the method with `Reflect.get`, which
            // throws for a primitive.
            return Err(Error::Message(
                "TypeError: Reflect.get called on non-object".to_owned(),
            ));
        }
        let method = caught(env, value.property(context.iterator_symbol()?))?;
        if method.kind()? != Kind::Function {
            return Ok(None);
        }
        let iterator = caught(env, method.call(value, []))?;
        if iterator.kind()? != Kind::Object {
            return Ok(None);
        }
        let next = iterator.named(c"next")?;
        if next.kind()? != Kind::Function {
            return Ok(None);
        }
        Ok(Some(Self { iterator, next }))
    }

    /// Return the next value, or `None` when the iterator is done.
    fn next(&mut self) -> Result<Option<Value<'env>>, Error> {
        let env = self.iterator.env();
        let step = caught(env, self.next.call(self.iterator, []))?;
        let done = step.named(c"done")?;
        // wasm-bindgen reads `done` as a `bool` through an `i32`, which
        // JavaScript converts with `ToInt32`.
        let done = match done.kind()? {
            Kind::Boolean => done.as_bool()?,
            _ => {
                let number = done.to_number()?;
                number.is_finite() && number.trunc() % 4_294_967_296.0 != 0.0
            }
        };
        if done {
            return Ok(None);
        }
        step.named(c"value").map(Some)
    }
}

impl Deserializer<'_, '_> {
    /// Return this value's cached JavaScript `typeof` kind, querying Node-API
    /// at most once per value.
    fn kind(&self) -> Result<Kind, Error> {
        if let Some(kind) = self.kind.get() {
            return Ok(kind);
        }
        let kind = self.value.kind()?;
        self.kind.set(Some(kind));
        Ok(kind)
    }

    /// Return whether the value is `undefined` or `null`, which `== null`
    /// accepts.
    fn is_nullish(&self) -> Result<bool, Error> {
        Ok(matches!(self.kind()?, Kind::Undefined | Kind::Null))
    }

    /// Return a boolean's value.
    fn as_bool(&self) -> Result<Option<bool>, Error> {
        if let Some(kind) = self.kind.get()
            && kind != Kind::Boolean
        {
            return Ok(None);
        }
        self.value.try_bool()
    }

    /// Return a number's value.
    fn as_f64(&self) -> Result<Option<f64>, Error> {
        if let Some(kind) = self.kind.get()
            && kind != Kind::Number
        {
            return Ok(None);
        }
        self.value.try_f64()
    }

    /// Return a string's value.
    fn as_string(&self) -> Result<Option<String>, Error> {
        if let Some(kind) = self.kind.get()
            && kind != Kind::String
        {
            return Ok(None);
        }
        self.value.try_string()
    }

    /// Return the bytes of a `Uint8Array` or an `ArrayBuffer`.
    fn as_bytes(&self) -> Result<Option<Vec<u8>>, Error> {
        match self.value.typed_array_values::<u8>()? {
            Some(bytes) => Ok(Some(bytes)),
            None => self.value.array_buffer_bytes(),
        }
    }

    /// Return a number's value when it is a safe integer, which an `i64`
    /// holds exactly.
    fn as_safe_integer(&self) -> Result<Option<i64>, Error> {
        Ok(self
            .as_f64()?
            .filter(|value| is_safe_integer(*value))
            .map(|value| value as i64))
    }

    /// Report a value of the wrong type for `expected`.
    #[inline]
    fn invalid_type(&self, expected: &dyn de::Expected) -> Error {
        invalid_type_of(self.value, expected)
    }

    fn deserialize_signed<'de, V: Visitor<'de>>(&self, visitor: V) -> Result<V::Value, Error> {
        match self.as_safe_integer()? {
            Some(value) => visitor.visit_i64(value),
            None => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_unsigned<'de, V: Visitor<'de>>(&self, visitor: V) -> Result<V::Value, Error> {
        match self.as_safe_integer()? {
            Some(value) if value >= 0 => visitor.visit_u64(value.unsigned_abs()),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    /// Read a bigint as a 128-bit integer, or `None` when it is outside
    /// `i128`'s range.
    fn as_i128(&self) -> Result<Option<i128>, Error> {
        let Some((negative, magnitude)) = self.as_u128_magnitude()? else {
            return Ok(None);
        };
        Ok(if negative {
            0_i128.checked_sub_unsigned(magnitude)
        } else {
            i128::try_from(magnitude).ok()
        })
    }

    /// Read a bigint's sign and its magnitude, or `None` when the magnitude
    /// needs more than 128 bits.
    fn as_u128_magnitude(&self) -> Result<Option<(bool, u128)>, Error> {
        let (negative, words) = self.value.as_words()?;
        let mut magnitude = 0_u128;
        for (index, word) in words.iter().enumerate() {
            if *word == 0 {
                continue;
            }
            if index > 1 {
                return Ok(None);
            }
            magnitude |= u128::from(*word) << (64 * index);
        }
        Ok(Some((negative && magnitude != 0, magnitude)))
    }
}

/// Pre-dispatched value for [`Deserializer::deserialize_any`], keeping Node-API
/// inspection non-generic.
enum AnyValue<'context, 'env> {
    Unit,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    String(String),
    Bytes(Vec<u8>),
    Seq(SeqAccess<'context, 'env>),
    Map(MapAccess<'context, 'env>),
    Invalid(Value<'env>),
}

#[cold]
#[inline(never)]
fn missing_map_value() -> ! {
    panic!("Serde reads each key before its value");
}

impl<'context, 'env> Deserializer<'context, 'env> {
    #[inline(never)]
    fn prepare_any(self) -> Result<AnyValue<'context, 'env>, Error> {
        let kind = self.kind()?;
        match kind {
            Kind::Undefined | Kind::Null => return Ok(AnyValue::Unit),
            Kind::Boolean => return Ok(AnyValue::Bool(self.value.as_bool()?)),
            Kind::BigInt => {
                if let Some(value) = self.value.as_i64()? {
                    return Ok(AnyValue::I64(value));
                }
                return match self.value.as_u64()? {
                    Some(value) => Ok(AnyValue::U64(value)),
                    None => Err(de::Error::custom(
                        "Couldn't deserialize i64 or u64 from a BigInt outside i64::MIN..u64::MAX bounds",
                    )),
                };
            }
            Kind::Number => {
                let value = self.value.as_f64()?;
                return Ok(if is_safe_integer(value) {
                    AnyValue::I64(value as i64)
                } else {
                    AnyValue::F64(value)
                });
            }
            Kind::String => return Ok(AnyValue::String(self.value.as_string()?)),
            _ => {}
        }
        let value = self.value;
        if value.is_array()? {
            return Ok(match self.prepare_seq()? {
                Some(seq) => AnyValue::Seq(seq),
                None => AnyValue::Invalid(value),
            });
        }
        if let Some(bytes) = self.as_bytes()? {
            // Serde reads an internally tagged enum through `deserialize_any`.
            return Ok(AnyValue::Bytes(bytes));
        }
        // An object is a map, as an internally tagged enum reads it, unless
        // it is an iterable other than a `Map`, such as a `Set`.
        if kind == Kind::Object {
            if !value.has(self.scope.context.iterator_symbol()?)? {
                return Ok(AnyValue::Map(MapAccess::Entries(EntriesAccess {
                    entries: entries(value)?.into_iter(),
                    next_value: None,
                    scope: self.scope.inner()?,
                })));
            }
            if self.scope.context.is_map(value)? {
                return Ok(match self.prepare_map()? {
                    Some(map) => AnyValue::Map(map),
                    None => AnyValue::Invalid(value),
                });
            }
        }
        Ok(AnyValue::Invalid(value))
    }

    #[inline(never)]
    fn prepare_seq(self) -> Result<Option<SeqAccess<'context, 'env>>, Error> {
        if self.value.is_array()? {
            return Ok(Some(SeqAccess::Array(ArrayAccess {
                array: self.value,
                index: 0,
                length: self.value.array_length()?,
                scope: self.scope.inner()?,
            })));
        }
        let kind = self.kind()?;
        match JsIterator::of(self.scope.context, self.value, kind)? {
            Some(iterator) => Ok(Some(SeqAccess::Iterator(IteratorAccess {
                iterator,
                scope: self.scope.inner()?,
            }))),
            None => Ok(None),
        }
    }

    #[inline(never)]
    fn prepare_map(self) -> Result<Option<MapAccess<'context, 'env>>, Error> {
        let kind = self.kind()?;
        if kind == Kind::Object && !self.value.has(self.scope.context.iterator_symbol()?)? {
            return Ok(Some(MapAccess::Entries(EntriesAccess {
                entries: entries(self.value)?.into_iter(),
                next_value: None,
                scope: self.scope.inner()?,
            })));
        }
        if let Some(iterator) = JsIterator::of(self.scope.context, self.value, kind)? {
            return Ok(Some(MapAccess::Pairs(PairsAccess {
                iterator,
                next_value: None,
                scope: self.scope.inner()?,
            })));
        }
        if kind != Kind::Object {
            return Ok(None);
        }
        Ok(Some(MapAccess::Entries(EntriesAccess {
            entries: entries(self.value)?.into_iter(),
            next_value: None,
            scope: self.scope.inner()?,
        })))
    }

    #[inline(never)]
    fn prepare_struct(
        self,
        fields: &'static [&'static str],
    ) -> Result<Option<ObjectAccess<'context, 'env>>, Error> {
        if self.kind()? != Kind::Object {
            return Ok(None);
        }
        Ok(Some(ObjectAccess {
            object: self.value,
            fields: fields.iter(),
            next_value: None,
            scope: self.scope.inner()?,
        }))
    }

    #[inline(never)]
    fn prepare_enum(self) -> Result<Option<EnumAccess<'context, 'env>>, Error> {
        let kind = self.kind()?;
        if kind == Kind::String {
            Ok(Some(EnumAccess {
                tag: self.value,
                payload: self.value.env().undefined(),
                scope: self.scope,
            }))
        } else if kind == Kind::Object {
            let mut entries = entries(self.value)?;
            if entries.len() != 1 {
                return Err(de::Error::invalid_length(entries.len(), &"1"));
            }
            let (tag, payload) = entries.remove(0);
            Ok(Some(EnumAccess {
                tag,
                payload,
                scope: self.scope.inner()?,
            }))
        } else {
            Ok(None)
        }
    }
}

impl<'de> de::Deserializer<'de> for Deserializer<'_, '_> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.prepare_any()? {
            AnyValue::Unit => visitor.visit_unit(),
            AnyValue::Bool(value) => visitor.visit_bool(value),
            AnyValue::I64(value) => visitor.visit_i64(value),
            AnyValue::U64(value) => visitor.visit_u64(value),
            AnyValue::F64(value) => visitor.visit_f64(value),
            AnyValue::String(value) => visitor.visit_string(value),
            AnyValue::Bytes(bytes) => visitor.visit_byte_buf(bytes),
            AnyValue::Seq(seq) => visitor.visit_seq(seq),
            AnyValue::Map(map) => visitor.visit_map(map),
            AnyValue::Invalid(value) => Err(invalid_type_of(value, &visitor)),
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.is_nullish()? {
            visitor.visit_unit()
        } else {
            Err(self.invalid_type(&visitor))
        }
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.as_bool()? {
            Some(value) => visitor.visit_bool(value),
            None => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_f64(visitor)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.as_f64()? {
            Some(value) => visitor.visit_f64(value),
            None => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_string(visitor)
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_string(visitor)
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.as_string()? {
            Some(value) => visitor.visit_string(value),
            None => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_signed(visitor)
    }

    fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_signed(visitor)
    }

    fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_signed(visitor)
    }

    fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_unsigned(visitor)
    }

    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_unsigned(visitor)
    }

    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_unsigned(visitor)
    }

    fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if let Some(kind) = self.kind.get()
            && kind != Kind::BigInt
        {
            return self.deserialize_signed(visitor);
        }
        match self.value.try_i64()? {
            BigIntValue::Value(value) => visitor.visit_i64(value),
            BigIntValue::OutOfRange => Err(de::Error::custom(
                "Couldn't deserialize i64 from a BigInt outside i64::MIN..i64::MAX bounds",
            )),
            BigIntValue::NotBigInt => self.deserialize_signed(visitor),
        }
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if let Some(kind) = self.kind.get()
            && kind != Kind::BigInt
        {
            return self.deserialize_unsigned(visitor);
        }
        match self.value.try_u64()? {
            BigIntValue::Value(value) => visitor.visit_u64(value),
            BigIntValue::OutOfRange => Err(de::Error::custom(
                "Couldn't deserialize u64 from a BigInt outside u64::MIN..u64::MAX bounds",
            )),
            BigIntValue::NotBigInt => self.deserialize_unsigned(visitor),
        }
    }

    fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.kind()? != Kind::BigInt {
            return Err(self.invalid_type(&visitor));
        }
        match self.as_i128()? {
            Some(value) => visitor.visit_i128(value),
            None => Err(de::Error::custom(
                "Couldn't deserialize i128 from a BigInt outside i128::MIN..i128::MAX bounds",
            )),
        }
    }

    fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.kind()? != Kind::BigInt {
            return Err(self.invalid_type(&visitor));
        }
        match self.as_u128_magnitude()? {
            Some((false, value)) => visitor.visit_u128(value),
            _ => Err(de::Error::custom(
                "Couldn't deserialize u128 from a BigInt outside u128::MIN..u128::MAX bounds",
            )),
        }
    }

    /// Read a string of one character, as `JsString::as_char` does: by its
    /// first code point, which must make up the whole string.
    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.kind()? == Kind::String {
            let units = self.value.as_utf16()?;
            let point = match units.as_slice() {
                [high @ 0xd800..=0xdbff, low @ 0xdc00..=0xdfff, ..] => {
                    0x1_0000 + ((u32::from(*high) - 0xd800) << 10) + (u32::from(*low) - 0xdc00)
                }
                [unit, ..] => u32::from(*unit),
                [] => u32::MAX,
            };
            if let Some(character) = char::from_u32(point)
                && character.len_utf16() == units.len()
            {
                return visitor.visit_char(character);
            }
        }
        Err(self.invalid_type(&visitor))
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.is_nullish()? {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        let value = self.value;
        match self.prepare_seq()? {
            Some(seq) => visitor.visit_seq(seq),
            None => Err(invalid_type_of(value, &visitor)),
        }
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _length: usize,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _length: usize,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_seq(visitor)
    }

    /// Read an iterable of `[key, value]` pairs, or else an object's own
    /// enumerable string-keyed properties, as `Object.entries` lists them.
    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        let value = self.value;
        match self.prepare_map()? {
            Some(map) => visitor.visit_map(map),
            None => Err(invalid_type_of(value, &visitor)),
        }
    }

    /// Read each field by its name, and skip one that is `undefined` and not
    /// `in` the object.
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        let value = self.value;
        match self.prepare_struct(fields)? {
            Some(access) => visitor.visit_map(access),
            None => Err(invalid_type_of(value, &visitor)),
        }
    }

    /// Read `"Variant"` as a unit variant, and `{"Variant": payload}` as any
    /// variant, as serde_json does.
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        let value = self.value;
        match self.prepare_enum()? {
            Some(access) => visitor.visit_enum(access),
            None => Err(invalid_type_of(value, &visitor)),
        }
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_unit()
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_byte_buf(visitor)
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if let Some(bytes) = self.as_bytes()? {
            return visitor.visit_byte_buf(bytes);
        }
        if self.value.is_array()? {
            return self.deserialize_seq(visitor);
        }
        Err(self.invalid_type(&visitor))
    }

    fn is_human_readable(&self) -> bool {
        true
    }
}

impl<'de> de::VariantAccess<'de> for Deserializer<'_, '_> {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        de::Deserialize::deserialize(self)
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Error> {
        seed.deserialize(self)
    }

    fn tuple_variant<V: Visitor<'de>>(self, length: usize, visitor: V) -> Result<V::Value, Error> {
        de::Deserializer::deserialize_tuple(self, length, visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        de::Deserializer::deserialize_struct(self, "", fields, visitor)
    }
}

/// Return an object's own enumerable string-keyed properties with their
/// values, as `Object.entries` does.
fn entries<'env>(object: Value<'env>) -> Result<Vec<(Value<'env>, Value<'env>)>, Error> {
    let keys = object.keys()?;
    let mut entries = Vec::with_capacity(keys.len());
    for key in keys {
        entries.push((key, object.property(key)?));
    }
    Ok(entries)
}

/// Unified `SeqAccess` over a JavaScript array or iterator, avoiding duplicate
/// `Visitor::visit_seq` monomorphizations per collection type.
enum SeqAccess<'context, 'env> {
    Array(ArrayAccess<'context, 'env>),
    Iterator(IteratorAccess<'context, 'env>),
}

impl<'context, 'env> SeqAccess<'context, 'env> {
    #[inline(never)]
    fn next_element_reader(&mut self) -> Result<Option<Deserializer<'context, 'env>>, Error> {
        match self {
            Self::Array(array) => {
                if array.index >= array.length {
                    return Ok(None);
                }
                let element = array.array.element(array.index)?;
                array.index += 1;
                Ok(Some(array.scope.read(element)))
            }
            Self::Iterator(iterator) => Ok(iterator
                .iterator
                .next()?
                .map(|value| iterator.scope.read(value))),
        }
    }
}

impl<'de> de::SeqAccess<'de> for SeqAccess<'_, '_> {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        let Some(reader) = self.next_element_reader()? else {
            return Ok(None);
        };
        seed.deserialize(reader).map(Some)
    }

    fn size_hint(&self) -> Option<usize> {
        match self {
            Self::Array(array) => usize::try_from(array.length - array.index).ok(),
            Self::Iterator(_) => None,
        }
    }
}

/// The elements of an array, by index, up to its length when Rust started
/// reading it.
struct ArrayAccess<'context, 'env> {
    array: Value<'env>,
    index: u32,
    length: u32,
    scope: Scope<'context, 'env>,
}

/// The values of a JavaScript iterator, as a sequence.
struct IteratorAccess<'context, 'env> {
    iterator: JsIterator<'env>,
    scope: Scope<'context, 'env>,
}

/// Unified `MapAccess` over object entries or iterable pairs, avoiding
/// duplicate `Visitor::visit_map` monomorphizations per map type.
enum MapAccess<'context, 'env> {
    Entries(EntriesAccess<'context, 'env>),
    Pairs(PairsAccess<'context, 'env>),
}

impl<'context, 'env> MapAccess<'context, 'env> {
    #[inline(never)]
    fn next_key_reader(&mut self) -> Result<Option<Deserializer<'context, 'env>>, Error> {
        match self {
            Self::Entries(entries) => {
                let Some((key, value)) = entries.entries.next() else {
                    return Ok(None);
                };
                entries.next_value = Some(value);
                Ok(Some(entries.scope.read(key)))
            }
            Self::Pairs(pairs) => {
                let Some(pair) = pairs.iterator.next()? else {
                    return Ok(None);
                };
                pairs.next_value = Some(pair.element(1)?);
                Ok(Some(pairs.scope.read(pair.element(0)?)))
            }
        }
    }

    #[inline(never)]
    fn next_value_reader(&mut self) -> Deserializer<'context, 'env> {
        match self {
            Self::Entries(entries) => {
                let value = entries
                    .next_value
                    .take()
                    .unwrap_or_else(|| missing_map_value());
                entries.scope.read(value)
            }
            Self::Pairs(pairs) => {
                let value = pairs
                    .next_value
                    .take()
                    .unwrap_or_else(|| missing_map_value());
                pairs.scope.read(value)
            }
        }
    }
}

impl<'de> de::MapAccess<'de> for MapAccess<'_, '_> {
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
        seed.deserialize(self.next_value_reader())
    }

    fn size_hint(&self) -> Option<usize> {
        match self {
            Self::Entries(entries) => Some(entries.entries.len()),
            Self::Pairs(_) => None,
        }
    }
}

/// The `[key, value]` pairs of a JavaScript iterator, whose value waits for
/// its key.
struct PairsAccess<'context, 'env> {
    iterator: JsIterator<'env>,
    next_value: Option<Value<'env>>,
    scope: Scope<'context, 'env>,
}

/// An object's entries, whose value waits for its key.
struct EntriesAccess<'context, 'env> {
    entries: vec::IntoIter<(Value<'env>, Value<'env>)>,
    next_value: Option<Value<'env>>,
    scope: Scope<'context, 'env>,
}

/// A struct's fields, read by name from an object.
struct ObjectAccess<'context, 'env> {
    object: Value<'env>,
    fields: slice::Iter<'static, &'static str>,
    next_value: Option<(Value<'env>, Kind)>,
    scope: Scope<'context, 'env>,
}

impl ObjectAccess<'_, '_> {
    #[inline(never)]
    fn next_present_field(&mut self) -> Result<Option<&'static str>, Error> {
        for field in &mut self.fields {
            let key = self.scope.context.names.string(field)?;
            let value = self.object.property(key)?;
            let kind = value.kind()?;
            // An `undefined` value can be a missing field, which `in` tells.
            if kind == Kind::Undefined && !self.object.has(key)? {
                continue;
            }
            self.next_value = Some((value, kind));
            return Ok(Some(field));
        }
        Ok(None)
    }
}

impl<'de> de::MapAccess<'de> for ObjectAccess<'_, '_> {
    type Error = Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        let Some(field) = self.next_present_field()? else {
            return Ok(None);
        };
        let field: StrDeserializer<'_, Error> = field.into_deserializer();
        seed.deserialize(field).map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Error> {
        let (value, kind) = self
            .next_value
            .take()
            .unwrap_or_else(|| missing_map_value());
        seed.deserialize(self.scope.read_known(value, kind))
    }
}

/// An enum's tag and its payload.
struct EnumAccess<'context, 'env> {
    tag: Value<'env>,
    payload: Value<'env>,
    scope: Scope<'context, 'env>,
}

impl<'de, 'context, 'env> de::EnumAccess<'de> for EnumAccess<'context, 'env> {
    type Error = Error;
    type Variant = Deserializer<'context, 'env>;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Error> {
        let variant = seed.deserialize(self.scope.read(self.tag))?;
        Ok((variant, self.scope.read(self.payload)))
    }
}

/// Describe a value inside `arrays` as wasm-bindgen's `Debug` for a
/// `JsValue` does, whose `debugString` this follows. An array inside itself,
/// or inside [`MAX_DEPTH`] arrays, reads `[…]`, where `debugString` would
/// recurse until the stack overflows.
fn debug_string<'env>(value: Value<'env>, arrays: &mut Vec<Value<'env>>) -> Result<String, Error> {
    match value.kind()? {
        Kind::Number | Kind::Boolean | Kind::Undefined | Kind::Null => return value.to_js_string(),
        Kind::String => return Ok(format!("\"{}\"", value.as_string()?)),
        Kind::Symbol => {
            let description = value.named(c"description")?;
            return Ok(match description.kind()? {
                Kind::Undefined | Kind::Null => "Symbol".to_owned(),
                _ => format!("Symbol({})", description.to_js_string()?),
            });
        }
        Kind::Function => {
            let name = value.named(c"name")?;
            if name.kind()? == Kind::String {
                let name = name.as_string()?;
                if !name.is_empty() {
                    return Ok(format!("Function({name})"));
                }
            }
            return Ok("Function".to_owned());
        }
        Kind::BigInt | Kind::Object | Kind::External => {}
    }
    if value.is_array()? {
        for array in arrays.iter() {
            if array.strict_equals(value)? {
                return Ok("[…]".to_owned());
            }
        }
        if arrays.len() == MAX_DEPTH {
            return Ok("[…]".to_owned());
        }
        arrays.push(value);
        let mut debug = String::from("[");
        for index in 0..value.array_length()? {
            if index > 0 {
                debug.push_str(", ");
            }
            debug.push_str(&debug_string(value.element(index)?, arrays)?);
        }
        arrays.pop();
        debug.push(']');
        return Ok(debug);
    }
    let env = value.env();
    let global = env.global()?;
    let to_string = global
        .named(c"Object")?
        .named(c"prototype")?
        .named(c"toString")?;
    let described = to_string.call(value, [])?.as_string()?;
    let class_name = described
        .strip_prefix("[object ")
        .and_then(|rest| rest.split(']').next())
        .filter(|name| !name.is_empty());
    let Some(class_name) = class_name else {
        return Ok(described);
    };
    if class_name == "Object" {
        // `JSON.stringify` throws for a cycle, among others.
        let json = global.named(c"JSON")?;
        return match json.named(c"stringify")?.call(json, [value]) {
            Ok(text) => Ok(format!("Object({})", text.to_js_string()?)),
            Err(_) => {
                env.take_exception();
                Ok("Object".to_owned())
            }
        };
    }
    if value.instance_of(global.named(c"Error")?)? {
        return Ok(format!(
            "{}: {}\n{}",
            value.named(c"name")?.to_js_string()?,
            value.named(c"message")?.to_js_string()?,
            value.named(c"stack")?.to_js_string()?
        ));
    }
    Ok(class_name.to_owned())
}
