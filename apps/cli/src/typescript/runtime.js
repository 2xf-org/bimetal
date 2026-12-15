// The adapters. `prepareHost` and `restoreHost` walk a value with its schema,
// `[kind, ...]` or null, and a `named` schema names a model's schema in
// `nativeSchemas`.

// A number crosses as a float unless it is a safe integer; a wider integer
// that must stay exact is a bigint.
function prepareJson(value) {
  if (typeof value === "number") {
    if (!Number.isFinite(value)) throw new RangeError("JSON numbers must be finite");
    return value;
  }
  if (typeof value === "bigint" || value == null || typeof value !== "object") return value;
  if (value instanceof Date) return value.toISOString();
  if (Array.isArray(value)) return prepareItems(value, prepareJson);
  return prepareEntries(value, prepareJson);
}

// A `Map` or `Set` keeps its entries where `Object.entries` cannot see them,
// so it would cross as an empty object.
function isCollection(value) {
  return value instanceof Map || value instanceof Set;
}

// Prepare each item of an array, which is copied once an item changes.
function prepareItems(value, prepare) {
  let prepared;
  for (let index = 0; index < value.length; index++) {
    const item = value[index];
    const next = prepare(item, index);
    if (prepared === undefined && next !== item) prepared = value.slice(0, index);
    if (prepared !== undefined) prepared.push(next);
  }
  return prepared ?? value;
}

// Prepare each value of an object by its key, copying a plain object once a value
// changes, and rebuilding any other as a plain one of its enumerable string keys.
function prepareEntries(value, prepare) {
  if (isCollection(value)) {
    throw new TypeError(`${typeName(value)} values cannot cross as objects; pass a plain object`);
  }
  const prototype = Object.getPrototypeOf(value);
  const plain = prototype === Object.prototype || prototype === null;
  const keys = Object.keys(value);
  let prepared = plain ? undefined : {};
  for (let index = 0; index < keys.length; index++) {
    const key = keys[index];
    const item = value[key];
    const next = prepare(item, key);
    if (prepared === undefined && next !== item) {
      prepared = {};
      for (let earlier = 0; earlier < index; earlier++) defineEntry(prepared, keys[earlier], value[keys[earlier]]);
    }
    if (prepared !== undefined) defineEntry(prepared, key, next);
  }
  return prepared ?? value;
}

// Assigning `__proto__` would set the prototype, so that key is defined as a property.
function defineEntry(target, key, item) {
  if (key === "__proto__") {
    Object.defineProperty(target, key, { value: item, writable: true, enumerable: true, configurable: true });
  } else {
    target[key] = item;
  }
}

const compiledPreparers = new WeakMap();

export function prepareHost(value, spec = null) {
  // A scalar crosses as it is, and Rust names a value of the wrong type.
  if (value == null || spec == null) return value;
  let prepare = compiledPreparers.get(spec);
  if (prepare === undefined) {
    prepare = compilePreparer(spec, new Map());
    compiledPreparers.set(spec, prepare);
  }
  return prepare(value);
}

function compilePreparer(spec, seen) {
  if (spec == null) return (value) => value;
  const cached = seen.get(spec);
  if (cached !== undefined) return cached;
  let resolved;
  const thunk = (value) => resolved(value);
  seen.set(spec, thunk);
  resolved = buildPreparer(spec, seen);
  seen.set(spec, resolved);
  return resolved;
}

function buildPreparer(spec, seen) {
  const kind = spec[0];
  if (kind === "date") {
    return (value) => (typeof value === "object" && value instanceof Date ? value.toISOString() : value);
  }
  if (kind === "json") {
    return (value) => (value == null ? value : prepareJson(value));
  }
  if (kind === "duration") {
    // A duration is its nanoseconds here, and Serde reads `{secs, nanos}`.
    // Rust names the argument that holds anything else.
    return (value) => {
      if ((typeof value === "bigint" || Number.isSafeInteger(value)) && value >= 0) {
        const nanoseconds = BigInt(value);
        return { secs: nanoseconds / 1_000_000_000n, nanos: Number(nanoseconds % 1_000_000_000n) };
      }
      return value;
    };
  }
  if (kind === "named") {
    return compilePreparer(nativeSchemas[spec[1]], seen);
  }
  if (kind === "list") {
    const detail = spec[1];
    if (detail == null) {
      return (value) => {
        if (Array.isArray(value) || value == null || typeof value !== "object" || ArrayBuffer.isView(value)) return value;
        if (typeof value[Symbol.iterator] !== "function") return value;
        return Array.from(value);
      };
    }
    const itemFn = compilePreparer(detail, seen);
    return (value) => {
      if (Array.isArray(value)) {
        let prepared;
        for (let index = 0; index < value.length; index++) {
          const item = value[index];
          const next = itemFn(item);
          if (prepared === undefined && next !== item) prepared = value.slice(0, index);
          if (prepared !== undefined) prepared.push(next);
        }
        return prepared ?? value;
      }
      if (value == null || typeof value !== "object" || ArrayBuffer.isView(value)) return value;
      if (typeof value[Symbol.iterator] !== "function") return value;
      return Array.from(value, itemFn);
    };
  }
  if (kind === "tuple") {
    const itemFns = spec[1].map((item) => compilePreparer(item, seen));
    const prepareItem = (item, index) => (index < itemFns.length ? itemFns[index](item) : item);
    return (value) => {
      if (Array.isArray(value)) return prepareItems(value, prepareItem);
      if (value == null || typeof value !== "object" || ArrayBuffer.isView(value)) return value;
      if (typeof value[Symbol.iterator] !== "function") return value;
      return Array.from(value, prepareItem);
    };
  }
  if (kind === "map") {
    const itemFn = compilePreparer(spec[1], seen);
    return (value) => {
      if (value == null || typeof value !== "object" || ArrayBuffer.isView(value)) return value;
      return prepareEntries(value, itemFn);
    };
  }
  if (kind === "struct") {
    return compileStructPreparer(spec[1], spec[2], seen);
  }
  if (kind === "tagged") {
    const tagField = spec[1];
    const variantFields = spec[2];
    const variantRequired = spec[3];
    return (value) => {
      if (value == null || typeof value !== "object" || ArrayBuffer.isView(value)) return value;
      const variant = tagField != null ? value[tagField] : undefined;
      return prepareFields(value, variantFields?.[variant], variantRequired?.[variant]);
    };
  }
  if (kind === "external") {
    const variants = spec[1];
    return (value) => {
      if (value == null || typeof value !== "object" || ArrayBuffer.isView(value)) return value;
      return variants == null
        ? prepareFields(value, null, undefined)
        : prepareEntries(value, (item, key) => prepareHost(item, variants[key]));
    };
  }
  return (value) => value;
}

function isFastPlainObject(value) {
  const prototype = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

function preparePlainStruct(value) {
  if (value == null || typeof value !== "object") return value;
  if (isFastPlainObject(value)) return value;
  if (ArrayBuffer.isView(value)) return value;
  return prepareFields(value, null, undefined);
}

function compileStructPreparer(fields, required, seen) {
  const entries = fields == null ? [] : Object.entries(fields);
  const keys = entries.map(([key]) => key);
  const fns = entries.map(([, fieldSpec]) => compilePreparer(fieldSpec, seen));
  const hasRequired = required !== undefined && required.length > 0;

  if (keys.length === 0 && !hasRequired) {
    return preparePlainStruct;
  }
  if (keys.length === 1 && !hasRequired) {
    const key = keys[0];
    const fn = fns[0];
    return (value) => {
      if (value == null || typeof value !== "object") return value;
      if (!isFastPlainObject(value)) {
        if (ArrayBuffer.isView(value)) return value;
        return prepareFields(value, fields, required);
      }
      if (!Object.hasOwn(value, key)) return value;
      const item = value[key];
      const next = fn(item);
      if (next === item) return value;
      const prepared = {};
      for (const each of Object.keys(value)) defineEntry(prepared, each, value[each]);
      defineEntry(prepared, key, next);
      return prepared;
    };
  }
  return (value) => {
    if (value == null || typeof value !== "object") return value;
    if (!isFastPlainObject(value)) {
      if (ArrayBuffer.isView(value)) return value;
      return prepareFields(value, fields, required);
    }
    if (hasRequired) requirePresent(value, required);
    let prepared;
    for (let index = 0; index < keys.length; index++) {
      const key = keys[index];
      if (!Object.hasOwn(value, key)) continue;
      const item = value[key];
      const next = fns[index](item);
      if (next === item) continue;
      if (prepared === undefined) {
        prepared = {};
        for (const each of Object.keys(value)) defineEntry(prepared, each, value[each]);
      }
      defineEntry(prepared, key, next);
    }
    return prepared ?? value;
  };
}

// The `[key, spec]` pairs of each field-spec object, cached because those
// objects have no prototype and V8 keeps them in dictionary mode.
const specifiedFields = new WeakMap();

function specified(fields) {
  let entries = specifiedFields.get(fields);
  if (entries === undefined) {
    entries = Object.entries(fields);
    specifiedFields.set(fields, entries);
  }
  return entries;
}

// Serde reads a missing `Option` field as `None`, so the fields in `required` must be present.
function requirePresent(value, required) {
  if (required === undefined) return;
  for (const key of required) {
    if (value[key] === undefined) throw new TypeError(`missing field \`${key}\``);
  }
}

// Prepare the fields of a struct by their specs once its `required` fields are
// present, copying or rebuilding the object as `prepareEntries` does.
function prepareFields(value, fields, required) {
  if (isCollection(value)) {
    throw new TypeError(`${typeName(value)} values cannot cross as objects; pass a plain object`);
  }
  requirePresent(value, required);
  const prototype = Object.getPrototypeOf(value);
  if (prototype !== Object.prototype && prototype !== null) {
    return prepareEntries(value, (item, key) => prepareHost(item, fields?.[key]));
  }
  if (fields == null) return value;
  let prepared;
  for (const [key, spec] of specified(fields)) {
    if (!Object.hasOwn(value, key)) continue;
    const item = value[key];
    const next = prepareHost(item, spec);
    if (next === item) continue;
    if (prepared === undefined) {
      prepared = {};
      for (const each of Object.keys(value)) defineEntry(prepared, each, value[each]);
    }
    defineEntry(prepared, key, next);
  }
  return prepared ?? value;
}

// The typed array of each buffer element type, by NumPy's name for it.
const bufferConstructors = {
  uint8: Uint8Array, int8: Int8Array, uint16: Uint16Array, int16: Int16Array,
  uint32: Uint32Array, int32: Int32Array, uint64: BigUint64Array, int64: BigInt64Array,
  float32: Float32Array, float64: Float64Array,
};

// Rust maps arrive as `Map`s (on Wasm) or plain objects (on the addon), and
// constants as objects. `defineEntry` keeps `__proto__` as an own property.
function restoreEntries(value, restore) {
  const target = {};
  if (value instanceof Map) {
    for (const [key, item] of value) defineEntry(target, key, restore(item));
  } else {
    for (const key of Object.keys(value)) defineEntry(target, key, restore(value[key]));
  }
  return Object.freeze(target);
}

// Restore the items of an array that Rust made, in place unless it is frozen,
// and freeze it.
function restoreItems(value, restore) {
  const items = Object.isFrozen(value) ? Array.from(value) : value;
  for (let index = 0; index < items.length; index++) items[index] = restore(items[index], index);
  return Object.freeze(items);
}

// Restore the values of an object that Rust made by their specs, in place
// unless it is frozen, and freeze it.
function restoreFields(value, fields) {
  let target = value;
  if (fields != null) {
    const restored = specified(fields);
    if (restored.length > 0 && Object.isFrozen(value)) {
      target = {};
      for (const key of Object.keys(value)) defineEntry(target, key, value[key]);
    }
    for (const [key, spec] of restored) {
      if (Object.hasOwn(target, key)) defineEntry(target, key, restoreHost(target[key], spec));
    }
  }
  return Object.freeze(target);
}

// Whether a spec only freezes, by spec.
const onlyFreezes = new WeakMap();

// Both Wasm and the addon decode frozen objects, arrays, and maps, so nothing
// is left to restore where the spec only freezes.
function freezesOnly(spec) {
  let known = onlyFreezes.get(spec);
  if (known === undefined) {
    known = specFreezesOnly(spec, new Set());
    onlyFreezes.set(spec, known);
  }
  return known;
}

// A spec seen earlier in the walk is checked where it was first met.
function specFreezesOnly(spec, seen) {
  if (spec == null || seen.has(spec)) return true;
  seen.add(spec);
  const every = (specs) => specs.every((item) => specFreezesOnly(item, seen));
  switch (spec[0]) {
    case "date":
      return true;
    case "list":
    case "map":
      return specFreezesOnly(spec[1], seen);
    case "tuple":
      return every(spec[1]);
    case "named":
      return specFreezesOnly(nativeSchemas[spec[1]], seen);
    case "struct":
    case "external":
      return spec[1] == null || every(Object.values(spec[1]));
    case "tagged":
      return spec[2] == null || Object.values(spec[2]).every((fields) => fields == null || every(Object.values(fields)));
    default:
      return false;
  }
}

function restoreJson(value) {
  if (typeof value === "bigint") {
    const number = Number(value);
    return Number.isSafeInteger(number) && BigInt(number) === value ? number : value;
  }
  if (Array.isArray(value)) return restoreItems(value, restoreJson);
  if (value !== null && typeof value === "object") return restoreEntries(value, restoreJson);
  return value;
}

export function restoreHost(value, spec) {
  if (value == null || spec == null) return value;
  if (typeof value === "object" && Object.isFrozen(value) && freezesOnly(spec)) return value;
  const kind = spec[0];
  if (kind === "bytes") return value instanceof Uint8Array ? value : new Uint8Array(value);
  if (kind === "buffer") {
    const BufferType = bufferConstructors[spec[1]];
    return value instanceof BufferType ? value : new BufferType(value);
  }
  if (kind === "json") return restoreJson(value);
  if (kind === "duration") return BigInt(value.secs) * 1_000_000_000n + BigInt(value.nanos);
  if (kind === "list") {
    const detail = spec[1];
    return detail == null ? Object.freeze(value) : restoreItems(value, (item) => restoreHost(item, detail));
  }
  if (kind === "map") {
    const detail = spec[1];
    return restoreEntries(value, (item) => restoreHost(item, detail));
  }
  if (kind === "tuple") {
    const detail = spec[1];
    return restoreItems(value, (item, index) => restoreHost(item, detail[index]));
  }
  if (kind === "named") return restoreHost(value, nativeSchemas[spec[1]]);
  if (kind === "struct") return restoreFields(value, spec[1]);
  if (kind === "tagged") return restoreFields(value, spec[2]?.[value[spec[1]]]);
  if (kind === "external" && typeof value === "object") return restoreFields(value, spec[1]);
  return value;
}

// Every wrapper throws what this returns. Rust throws a typed contract error
// as a payload with `bimetalErrorCode`, and every other failure as an `Error`.
export function nativeError(error, ErrorType) {
  if (ErrorType !== undefined && typeof error?.bimetalErrorCode === "string") {
    const details = error.bimetalErrorDetails;
    return details === undefined
      ? new ErrorType(error.bimetalErrorCode, error.message)
      : new ErrorType(error.bimetalErrorCode, error.message, JSON.parse(details));
  }
  return error;
}

// The native object of a resource argument.
export function nativeResource(value, ResourceType, label) {
  if (value instanceof ResourceType) return value.nativeResource;
  throw new TypeError(`${label} must be a ${ResourceType.name}, got ${typeName(value)}`);
}

// What Rust calls in place of a JavaScript function: the function reads its
// arguments as an export's results read, and returns what an export's
// arguments read.
export function callbackFromHost(callback, parameters, returns, label) {
  if (typeof callback !== "function") {
    throw new TypeError(`${label} must be a function, got ${typeName(callback)}`);
  }
  if (returns == null && parameters.every((parameter) => parameter == null)) {
    return callback;
  }
  return (...values) => prepareHost(
    callback(...values.map((value, index) => restoreHost(value, parameters[index]))),
    returns,
  );
}

// What `checkArgument` requires of each kind of argument, and how its error
// names that kind. Nullable variants (`kind?`) are pre-populated so each call
// is one lookup.
const argumentKinds = {
  boolean: ["a boolean", (value) => typeof value === "boolean"],
  number: ["a number", (value) => typeof value === "number"],
  // Rust's 64-bit integers also read a number that is a safe integer.
  bigint: ["a bigint", (value) => typeof value === "bigint" || typeof value === "number"],
  string: ["a string", (value) => typeof value === "string"],
  date: ["a date-time string or a Date", (value) => typeof value === "string" || value instanceof Date],
  array: ["an array", Array.isArray],
  object: ["an object", (value) => typeof value === "object" && value !== null && !Array.isArray(value) && !isCollection(value)],
};
for (const [key, BufferType] of Object.entries(bufferConstructors)) {
  const article = BufferType.name.startsWith("I") ? "an" : "a";
  argumentKinds[key] = [`${article} ${BufferType.name}`, (value) => value instanceof BufferType];
}
for (const [key, [expected, accepts]] of Object.entries(argumentKinds)) {
  argumentKinds[`${key}?`] = [`${expected} or null`, (value) => value == null || accepts(value)];
}

// Throw a TypeError, before the call enters the module, when an argument is
// not the kind of value that its parameter's type needs. Rust reports what
// this does not see, such as a field of the wrong type inside a model.
export function checkArgument(value, kind, label) {
  const entry = argumentKinds[kind];
  if (entry[1](value)) return;
  throw new TypeError(`${label} must be ${entry[0]}, got ${typeName(value)}`);
}

const I64_MIN = -(1n << 63n);
const I64_MAX = (1n << 63n) - 1n;
const U64_MAX = (1n << 64n) - 1n;

function formatFloat(value) {
  if (Object.is(value, -0)) return "-0.0";
  if (Number.isNaN(value)) return "NaN";
  if (value === Infinity) return "inf";
  if (value === -Infinity) return "-inf";
  const text = String(value);
  const expIndex = text.indexOf("e");
  if (expIndex === -1) return text.includes(".") ? text : `${text}.0`;
  const sign = text.startsWith("-") ? "-" : "";
  const mantissa = text.slice(sign.length, expIndex);
  const exponent = Number(text.slice(expIndex + 1));
  const dot = mantissa.indexOf(".");
  const digits = dot === -1 ? mantissa : mantissa.slice(0, dot) + mantissa.slice(dot + 1);
  const fractionDigits = dot === -1 ? 0 : mantissa.length - dot - 1;
  const point = digits.length - fractionDigits + exponent;
  if (point <= 0) return `${sign}0.${"0".repeat(-point)}${digits}`;
  if (point >= digits.length) return `${sign}${digits}${"0".repeat(point - digits.length)}.0`;
  return `${sign}${digits.slice(0, point)}.${digits.slice(point)}`;
}

// Validate a 64-bit signed integer argument (bigint or safe integer number)
// and return it as a BigInt so Wasm can take a raw i64 parameter.
export function checkI64(value, label, expected = "i64") {
  if (typeof value === "bigint") {
    if (value >= I64_MIN && value <= I64_MAX) return value;
    throw new TypeError(
      `${label}: Couldn't deserialize i64 from a BigInt outside i64::MIN..i64::MAX bounds`,
    );
  }
  if (typeof value === "number") {
    if (Number.isSafeInteger(value)) return BigInt(value);
    throw new TypeError(
      `${label}: invalid type: floating point \`${formatFloat(value)}\`, expected ${expected}`,
    );
  }
  throw new TypeError(`${label} must be a bigint, got ${typeName(value)}`);
}

// Validate a 64-bit unsigned integer argument (bigint or non-negative safe
// integer number) and return it as a BigInt so Wasm can take a raw u64.
export function checkU64(value, label, expected = "u64") {
  if (typeof value === "bigint") {
    if (value >= 0n && value <= U64_MAX) return value;
    throw new TypeError(
      `${label}: Couldn't deserialize u64 from a BigInt outside u64::MIN..u64::MAX bounds`,
    );
  }
  if (typeof value === "number") {
    if (Number.isSafeInteger(value) && value >= 0) return BigInt(value);
    throw new TypeError(
      `${label}: invalid type: floating point \`${formatFloat(value)}\`, expected ${expected}`,
    );
  }
  throw new TypeError(`${label} must be a bigint, got ${typeName(value)}`);
}

function typeName(value) {
  if (value === null) return "null";
  if (Array.isArray(value)) return "array";
  if (typeof value !== "object") return typeof value;
  const name = value.constructor?.name;
  return name && name !== "Object" ? name : "object";
}

// `bimetal build` defines `nativeSchemas`, the indexed schemas of the models
// that the generated API modules reach, below.
