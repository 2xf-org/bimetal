import {
  Binary,
  BinaryView,
  Bool,
  Data,
  DateDay,
  DateMillisecond,
  DateUnit,
  Decimal,
  DenseUnion,
  Dictionary,
  DurationMicrosecond,
  DurationMillisecond,
  DurationNanosecond,
  DurationSecond,
  Field,
  FixedSizeBinary,
  FixedSizeList,
  Float16,
  Float32,
  Float64,
  Int16,
  Int32,
  Int64,
  Int8,
  IntervalDayTime,
  IntervalMonthDayNano,
  IntervalUnit,
  IntervalYearMonth,
  LargeBinary,
  LargeList,
  LargeUtf8,
  List,
  Map_,
  Null,
  Precision,
  RecordBatch,
  Schema,
  SparseUnion,
  Struct,
  Table,
  TimeMicrosecond,
  TimeMillisecond,
  TimeNanosecond,
  TimeSecond,
  TimeUnit,
  TimestampMicrosecond,
  TimestampMillisecond,
  TimestampNanosecond,
  TimestampSecond,
  Type,
  Uint16,
  Uint32,
  Uint64,
  Uint8,
  UnionMode,
  Utf8,
  Utf8View,
  Vector,
} from "apache-arrow";

import { checkNative, nativePromise, nativeUsable } from "./runtime.js";

// Arrow values cross as `[meta, ...buffers]`: binary schema and node metadata
// paired with zero-copy column buffer views on either JavaScript backend.

const TAG_NULL = 0;
const TAG_BOOLEAN = 1;
const TAG_INT8 = 2;
const TAG_INT16 = 3;
const TAG_INT32 = 4;
const TAG_INT64 = 5;
const TAG_UINT8 = 6;
const TAG_UINT16 = 7;
const TAG_UINT32 = 8;
const TAG_UINT64 = 9;
const TAG_FLOAT16 = 10;
const TAG_FLOAT32 = 11;
const TAG_FLOAT64 = 12;
const TAG_UTF8 = 13;
const TAG_LARGE_UTF8 = 14;
const TAG_BINARY = 15;
const TAG_LARGE_BINARY = 16;
const TAG_FIXED_SIZE_BINARY = 17;
const TAG_UTF8_VIEW = 18;
const TAG_BINARY_VIEW = 19;
const TAG_DATE32 = 20;
const TAG_DATE64 = 21;
const TAG_TIME32 = 22;
const TAG_TIME64 = 23;
const TAG_TIMESTAMP = 24;
const TAG_DURATION = 25;
const TAG_INTERVAL = 26;
const TAG_DECIMAL = 27;
const TAG_LIST = 28;
const TAG_LARGE_LIST = 29;
const TAG_FIXED_SIZE_LIST = 30;
const TAG_STRUCT = 31;
const TAG_MAP = 32;
const TAG_DICTIONARY = 33;
const TAG_UNION = 34;

const DICT_EMPTY = 0;
const DICT_SINGLE = 1;
const DICT_CHUNKED = 2;
const DICT_CACHED = 3;

const EMPTY_BYTES = new Uint8Array(0);
const ZERO_I32_BYTES = new Uint8Array(4);
const ZERO_I64_BYTES = new Uint8Array(8);
const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder();
let metaScratch = new Uint8Array(512);

function ensureMeta(pos, extra) {
  const needed = pos + extra;
  if (needed <= metaScratch.length) return;
  let size = metaScratch.length;
  while (size < needed) size *= 2;
  const grown = new Uint8Array(size);
  grown.set(metaScratch.subarray(0, pos));
  metaScratch = grown;
}

function writeU8(w, value) {
  ensureMeta(w.pos, 1);
  metaScratch[w.pos++] = value & 0xff;
}

function writeI32(w, value) {
  ensureMeta(w.pos, 4);
  const p = w.pos;
  metaScratch[p] = value & 0xff;
  metaScratch[p + 1] = (value >>> 8) & 0xff;
  metaScratch[p + 2] = (value >>> 16) & 0xff;
  metaScratch[p + 3] = (value >>> 24) & 0xff;
  w.pos = p + 4;
}

function writeU32(w, value) {
  ensureMeta(w.pos, 5);
  let v = value >>> 0;
  let p = w.pos;
  while (v >= 0x80) {
    metaScratch[p++] = (v & 0x7f) | 0x80;
    v >>>= 7;
  }
  metaScratch[p++] = v;
  w.pos = p;
}

function writeStr(w, text) {
  const len = text.length;
  if (len === 0) {
    writeU8(w, 0);
    return;
  }
  let ascii = true;
  for (let i = 0; i < len; i++) {
    if (text.charCodeAt(i) > 0x7f) {
      ascii = false;
      break;
    }
  }
  if (ascii) {
    writeU32(w, len);
    ensureMeta(w.pos, len);
    const p = w.pos;
    for (let i = 0; i < len; i++) metaScratch[p + i] = text.charCodeAt(i);
    w.pos = p + len;
    return;
  }
  const encoded = textEncoder.encode(text);
  writeU32(w, encoded.byteLength);
  ensureMeta(w.pos, encoded.byteLength);
  metaScratch.set(encoded, w.pos);
  w.pos += encoded.byteLength;
}

function writeMetadata(w, metadata) {
  if (!metadata || metadata.size === 0) {
    writeU8(w, 0);
    return;
  }
  writeU32(w, metadata.size);
  for (const [key, value] of metadata) {
    writeStr(w, key);
    writeStr(w, value);
  }
}

function writeSchema(w, schema) {
  const fields = schema.fields;
  writeU32(w, fields.length);
  for (let i = 0; i < fields.length; i++) writeField(w, fields[i]);
  writeMetadata(w, schema.metadata);
}

function writeField(w, field) {
  writeStr(w, field.name);
  writeU8(w, field.nullable ? 1 : 0);
  writeDataType(w, field.type);
  writeMetadata(w, field.metadata);
}

function writeDataType(w, type) {
  switch (type.typeId) {
    case Type.Null:
      writeU8(w, TAG_NULL);
      return;
    case Type.Bool:
      writeU8(w, TAG_BOOLEAN);
      return;
    case Type.Int:
      if (type.isSigned) {
        if (type.bitWidth === 8) writeU8(w, TAG_INT8);
        else if (type.bitWidth === 16) writeU8(w, TAG_INT16);
        else if (type.bitWidth === 32) writeU8(w, TAG_INT32);
        else writeU8(w, TAG_INT64);
      } else {
        if (type.bitWidth === 8) writeU8(w, TAG_UINT8);
        else if (type.bitWidth === 16) writeU8(w, TAG_UINT16);
        else if (type.bitWidth === 32) writeU8(w, TAG_UINT32);
        else writeU8(w, TAG_UINT64);
      }
      return;
    case Type.Float:
      if (type.precision === Precision.HALF) writeU8(w, TAG_FLOAT16);
      else if (type.precision === Precision.SINGLE) writeU8(w, TAG_FLOAT32);
      else writeU8(w, TAG_FLOAT64);
      return;
    case Type.Utf8:
      writeU8(w, TAG_UTF8);
      return;
    case Type.LargeUtf8:
      writeU8(w, TAG_LARGE_UTF8);
      return;
    case Type.Binary:
      writeU8(w, TAG_BINARY);
      return;
    case Type.LargeBinary:
      writeU8(w, TAG_LARGE_BINARY);
      return;
    case Type.FixedSizeBinary:
      writeU8(w, TAG_FIXED_SIZE_BINARY);
      writeI32(w, type.byteWidth);
      return;
    case Type.Utf8View:
      writeU8(w, TAG_UTF8_VIEW);
      return;
    case Type.BinaryView:
      writeU8(w, TAG_BINARY_VIEW);
      return;
    case Type.Date:
      writeU8(w, type.unit === DateUnit.DAY ? TAG_DATE32 : TAG_DATE64);
      return;
    case Type.Time:
      writeU8(w, type.bitWidth === 32 ? TAG_TIME32 : TAG_TIME64);
      writeU8(w, type.unit);
      return;
    case Type.Timestamp:
      writeU8(w, TAG_TIMESTAMP);
      writeU8(w, type.unit);
      if (type.timezone != null) {
        writeU8(w, 1);
        writeStr(w, type.timezone);
      } else {
        writeU8(w, 0);
      }
      return;
    case Type.Duration:
      writeU8(w, TAG_DURATION);
      writeU8(w, type.unit);
      return;
    case Type.Interval:
      writeU8(w, TAG_INTERVAL);
      writeU8(w, type.unit);
      return;
    case Type.Decimal:
      writeU8(w, TAG_DECIMAL);
      writeU8(w, type.bitWidth >>> 3);
      writeU8(w, type.precision);
      writeU8(w, type.scale & 0xff);
      return;
    case Type.List:
      writeU8(w, TAG_LIST);
      writeField(w, type.children[0]);
      return;
    case Type.LargeList:
      writeU8(w, TAG_LARGE_LIST);
      writeField(w, type.children[0]);
      return;
    case Type.FixedSizeList:
      writeU8(w, TAG_FIXED_SIZE_LIST);
      writeI32(w, type.listSize);
      writeField(w, type.children[0]);
      return;
    case Type.Struct: {
      writeU8(w, TAG_STRUCT);
      const children = type.children;
      writeU32(w, children.length);
      for (let i = 0; i < children.length; i++) writeField(w, children[i]);
      return;
    }
    case Type.Map:
      writeU8(w, TAG_MAP);
      writeU8(w, type.keysSorted ? 1 : 0);
      writeField(w, type.children[0]);
      return;
    case Type.Dictionary:
      writeU8(w, TAG_DICTIONARY);
      writeU8(w, type.isOrdered ? 1 : 0);
      writeDataType(w, type.indices);
      writeDataType(w, type.dictionary);
      return;
    case Type.Union: {
      writeU8(w, TAG_UNION);
      writeU8(w, type.mode === UnionMode.Dense ? 1 : 0);
      const children = type.children;
      const typeIds = type.typeIds;
      writeU32(w, children.length);
      for (let i = 0; i < children.length; i++) {
        writeU8(w, typeIds[i] & 0xff);
        writeField(w, children[i]);
      }
      return;
    }
    default:
      throw new TypeError(`Unsupported Arrow data type: ${type}`);
  }
}

function fixedByteWidth(type) {
  switch (type.typeId) {
    case Type.Int:
      return type.bitWidth >>> 3;
    case Type.Float:
      return type.precision === Precision.HALF ? 2 : type.precision === Precision.SINGLE ? 4 : 8;
    case Type.Date:
      return type.unit === DateUnit.DAY ? 4 : 8;
    case Type.Time:
      return type.bitWidth >>> 3;
    case Type.Timestamp:
    case Type.Duration:
      return 8;
    case Type.Interval:
      return type.unit === IntervalUnit.YEAR_MONTH ? 4 : type.unit === IntervalUnit.DAY_TIME ? 8 : 16;
    case Type.Decimal:
      return type.bitWidth >>> 3;
    case Type.FixedSizeBinary:
      return type.byteWidth;
    default:
      return -1;
  }
}

function asBytes(view, byteLen) {
  if (byteLen === 0) return EMPTY_BYTES;
  if (view instanceof Uint8Array && view.byteLength === byteLen) return view;
  return new Uint8Array(view.buffer, view.byteOffset, byteLen);
}

// Normalize a bit-packed validity or Bool buffer to bit offset 0.
function sliceBitmap(bitmap, bitOffset, bitLen) {
  const byteLen = (bitLen + 7) >>> 3;
  if (byteLen === 0) return EMPTY_BYTES;
  if (bitOffset === 0) return bitmap.byteLength === byteLen ? bitmap : bitmap.subarray(0, byteLen);
  const byteOffset = bitOffset >>> 3;
  const shift = bitOffset & 7;
  if (shift === 0) return bitmap.subarray(byteOffset, byteOffset + byteLen);
  const out = new Uint8Array(byteLen);
  const inv = 8 - shift;
  for (let i = 0; i < byteLen; i++) {
    const low = bitmap[byteOffset + i] >>> shift;
    const next = byteOffset + i + 1 < bitmap.length ? bitmap[byteOffset + i + 1] << inv : 0;
    out[i] = (low | next) & 0xff;
  }
  return out;
}

function rebaseI32Offsets(offsets, len) {
  const base = offsets[0];
  const end = offsets[len];
  if (base === 0) return [asBytes(offsets, (len + 1) * 4), 0, end];
  const rebased = new Int32Array(len + 1);
  for (let i = 0; i <= len; i++) rebased[i] = offsets[i] - base;
  return [new Uint8Array(rebased.buffer), base, end];
}

function rebaseI64Offsets(offsets, len) {
  const base = offsets[0];
  const end = offsets[len];
  if (base === 0n) return [asBytes(offsets, (len + 1) * 8), 0, Number(end)];
  const rebased = new BigInt64Array(len + 1);
  for (let i = 0; i <= len; i++) rebased[i] = offsets[i] - base;
  return [new Uint8Array(rebased.buffer), Number(base), Number(end)];
}

function writeData(w, buffers, data, type) {
  const len = data.length;
  const typeId = type.typeId;
  writeU32(w, len);

  if (typeId === Type.Null) {
    writeU32(w, len);
    writeU8(w, 0);
    return;
  }
  if (typeId === Type.Union) {
    writeU32(w, 0);
    writeU8(w, 0);
  } else {
    const bitmap = data.nullBitmap;
    const nullCount = !bitmap || bitmap.byteLength === 0 ? 0 : data.nullCount;
    writeU32(w, nullCount);
    if (nullCount > 0) {
      writeU8(w, 1);
      buffers.push(sliceBitmap(bitmap, data.offset, len));
    } else {
      writeU8(w, 0);
    }
  }

  if (typeId === Type.Bool) {
    buffers.push(sliceBitmap(data.values, data.offset, len));
    return;
  }
  const width = fixedByteWidth(type);
  if (width >= 0) {
    buffers.push(asBytes(data.values, len * width));
    return;
  }

  switch (typeId) {
    case Type.Utf8:
    case Type.Binary: {
      if (len === 0) {
        buffers.push(ZERO_I32_BYTES, EMPTY_BYTES);
        return;
      }
      const [offBytes, start, end] = rebaseI32Offsets(data.valueOffsets, len);
      buffers.push(offBytes);
      if (end === start) {
        buffers.push(EMPTY_BYTES);
      } else {
        const vals = data.values;
        buffers.push(new Uint8Array(vals.buffer, vals.byteOffset + start, end - start));
      }
      return;
    }
    case Type.LargeUtf8:
    case Type.LargeBinary: {
      if (len === 0) {
        buffers.push(ZERO_I64_BYTES, EMPTY_BYTES);
        return;
      }
      const [offBytes, start, end] = rebaseI64Offsets(data.valueOffsets, len);
      buffers.push(offBytes);
      if (end === start) {
        buffers.push(EMPTY_BYTES);
      } else {
        const vals = data.values;
        buffers.push(new Uint8Array(vals.buffer, vals.byteOffset + start, end - start));
      }
      return;
    }
    case Type.Utf8View:
    case Type.BinaryView: {
      buffers.push(asBytes(data.values, len * 16));
      const variadic = data.variadicBuffers;
      writeU32(w, variadic.length);
      for (let i = 0; i < variadic.length; i++) {
        buffers.push(asBytes(variadic[i], variadic[i].byteLength));
      }
      return;
    }
    case Type.List:
    case Type.Map: {
      const child = data.children[0];
      const childType = type.children[0].type;
      if (len === 0) {
        buffers.push(ZERO_I32_BYTES);
        writeData(w, buffers, child.length === 0 ? child : child.slice(0, 0), childType);
        return;
      }
      const [offBytes, start, end] = rebaseI32Offsets(data.valueOffsets, len);
      buffers.push(offBytes);
      const sliced = start === 0 && end === child.length ? child : child.slice(start, end - start);
      writeData(w, buffers, sliced, childType);
      return;
    }
    case Type.LargeList: {
      const child = data.children[0];
      const childType = type.children[0].type;
      if (len === 0) {
        buffers.push(ZERO_I64_BYTES);
        writeData(w, buffers, child.length === 0 ? child : child.slice(0, 0), childType);
        return;
      }
      const [offBytes, start, end] = rebaseI64Offsets(data.valueOffsets, len);
      buffers.push(offBytes);
      const sliced = start === 0 && end === child.length ? child : child.slice(start, end - start);
      writeData(w, buffers, sliced, childType);
      return;
    }
    case Type.FixedSizeList:
      writeData(w, buffers, data.children[0], type.children[0].type);
      return;
    case Type.Struct: {
      const children = type.children;
      for (let i = 0; i < children.length; i++) {
        writeData(w, buffers, data.children[i], children[i].type);
      }
      return;
    }
    case Type.Dictionary: {
      const keyWidth = fixedByteWidth(type.indices);
      buffers.push(asBytes(data.values, len * keyWidth));
      const dict = data.dictionary;
      const chunks = dict?.data ?? [];
      if (chunks.length === 0) {
        writeU8(w, DICT_EMPTY);
        return;
      }
      if (w.dicts === null) w.dicts = new Map();
      const cached = w.dicts.get(dict);
      if (cached !== undefined) {
        writeU8(w, DICT_CACHED);
        writeU32(w, cached);
        return;
      }
      w.dicts.set(dict, w.dicts.size);
      if (chunks.length === 1) {
        writeU8(w, DICT_SINGLE);
        writeData(w, buffers, chunks[0], type.dictionary);
      } else {
        writeU8(w, DICT_CHUNKED);
        writeU32(w, chunks.length);
        for (let i = 0; i < chunks.length; i++) {
          writeData(w, buffers, chunks[i], type.dictionary);
        }
      }
      return;
    }
    case Type.Union: {
      buffers.push(asBytes(data.typeIds, len));
      if (type.mode === UnionMode.Dense) {
        buffers.push(asBytes(data.valueOffsets, len * 4));
      }
      const children = type.children;
      for (let i = 0; i < children.length; i++) {
        writeData(w, buffers, data.children[i], children[i].type);
      }
      return;
    }
    default:
      throw new TypeError(`Unsupported Arrow data type: ${type}`);
  }
}

function writeBatch(w, buffers, schema, batch) {
  writeU32(w, batch.numRows);
  const fields = schema.fields;
  const children = batch.data.children;
  for (let i = 0; i < fields.length; i++) {
    writeData(w, buffers, children[i], fields[i].type);
  }
}

function encodeSchema(schema) {
  const w = { pos: 0, dicts: null };
  writeSchema(w, schema);
  return [metaScratch.slice(0, w.pos)];
}

function encodeBatch(schema, batch) {
  const w = { pos: 0, dicts: null };
  const buffers = [null];
  writeBatch(w, buffers, schema, batch);
  buffers[0] = metaScratch.slice(0, w.pos);
  return buffers;
}

export function arrowToHost(value, kind) {
  const w = { pos: 0, dicts: null };
  const buffers = [null];
  if (kind === "array") {
    const vector = arrowValue(value, Vector, "Vector");
    const schema = new Schema([new Field("values", vector.type, true)]);
    writeSchema(w, schema);
    const chunks = vector.data;
    writeU32(w, chunks.length);
    for (let i = 0; i < chunks.length; i++) {
      const chunk = chunks[i];
      writeU32(w, chunk.length);
      writeData(w, buffers, chunk, vector.type);
    }
  } else if (kind === "table") {
    const table = arrowValue(value, Table, "Table");
    writeSchema(w, table.schema);
    const batches = table.batches;
    writeU32(w, batches.length);
    for (let i = 0; i < batches.length; i++) {
      writeBatch(w, buffers, table.schema, batches[i]);
    }
  } else if (kind === "recordBatch") {
    const batch = arrowValue(value, RecordBatch, "RecordBatch");
    writeSchema(w, batch.schema);
    writeU32(w, 1);
    writeBatch(w, buffers, batch.schema, batch);
  } else {
    const schema = arrowValue(value, Schema, "Schema");
    writeSchema(w, schema);
    writeU32(w, 0);
  }
  buffers[0] = metaScratch.slice(0, w.pos);
  return buffers;
}

// Only values of the apache-arrow copy that this package imports encode
// correctly. That copy's `instanceof` also accepts values of other copies, so
// check the prototype chain.
function arrowValue(value, ArrowType, name) {
  if (ArrowType.prototype.isPrototypeOf(value)) return value;
  if (value instanceof ArrowType || value?.constructor?.name === name) {
    throw new TypeError(
      `This ${name} comes from a different copy of apache-arrow than the one this package imports, which cannot encode it. Load one copy: keep apache-arrow a peer dependency, and deduplicate it (\`npm dedupe\`, or \`resolve.dedupe\` in Vite). A package linked with a \`file:\` dependency loads apache-arrow from its own node_modules; remove that copy, or install the package from a tarball.`,
    );
  }
  throw new TypeError(`Expected an apache-arrow ${name}`);
}

function readU8(r) {
  return r.meta[r.pos++];
}

function readI8(r) {
  const v = r.meta[r.pos++];
  return v > 127 ? v - 256 : v;
}

function readI32(r) {
  const m = r.meta;
  const p = r.pos;
  r.pos = p + 4;
  return m[p] | (m[p + 1] << 8) | (m[p + 2] << 16) | (m[p + 3] << 24);
}

function readU32(r) {
  const m = r.meta;
  let b = m[r.pos++];
  if (b < 0x80) return b;
  let value = b & 0x7f;
  let shift = 7;
  while (true) {
    b = m[r.pos++];
    value |= (b & 0x7f) << shift;
    if (b < 0x80) return value >>> 0;
    shift += 7;
  }
}

function readStr(r) {
  const len = readU32(r);
  if (len === 0) return "";
  const m = r.meta;
  const start = r.pos;
  const end = start + len;
  r.pos = end;
  if (len <= 32) {
    let ascii = true;
    for (let i = start; i < end; i++) {
      if (m[i] > 0x7f) {
        ascii = false;
        break;
      }
    }
    if (ascii) {
      let out = "";
      for (let i = start; i < end; i++) out += String.fromCharCode(m[i]);
      return out;
    }
  }
  return textDecoder.decode(m.subarray(start, end));
}

function readMetadata(r) {
  const count = readU32(r);
  if (count === 0) return undefined;
  const map = new Map();
  for (let i = 0; i < count; i++) {
    map.set(readStr(r), readStr(r));
  }
  return map;
}

function readSchema(r) {
  const count = readU32(r);
  const fields = new Array(count);
  for (let i = 0; i < count; i++) fields[i] = readField(r);
  return new Schema(fields, readMetadata(r));
}

function readField(r) {
  const name = readStr(r);
  const nullable = readU8(r) !== 0;
  const type = readDataType(r);
  return new Field(name, type, nullable, readMetadata(r));
}

function readDataType(r) {
  switch (readU8(r)) {
    case TAG_NULL:
      return new Null();
    case TAG_BOOLEAN:
      return new Bool();
    case TAG_INT8:
      return new Int8();
    case TAG_INT16:
      return new Int16();
    case TAG_INT32:
      return new Int32();
    case TAG_INT64:
      return new Int64();
    case TAG_UINT8:
      return new Uint8();
    case TAG_UINT16:
      return new Uint16();
    case TAG_UINT32:
      return new Uint32();
    case TAG_UINT64:
      return new Uint64();
    case TAG_FLOAT16:
      return new Float16();
    case TAG_FLOAT32:
      return new Float32();
    case TAG_FLOAT64:
      return new Float64();
    case TAG_UTF8:
      return new Utf8();
    case TAG_LARGE_UTF8:
      return new LargeUtf8();
    case TAG_BINARY:
      return new Binary();
    case TAG_LARGE_BINARY:
      return new LargeBinary();
    case TAG_FIXED_SIZE_BINARY:
      return new FixedSizeBinary(readI32(r));
    case TAG_UTF8_VIEW:
      return new Utf8View();
    case TAG_BINARY_VIEW:
      return new BinaryView();
    case TAG_DATE32:
      return new DateDay();
    case TAG_DATE64:
      return new DateMillisecond();
    case TAG_TIME32:
      return readU8(r) === TimeUnit.SECOND ? new TimeSecond() : new TimeMillisecond();
    case TAG_TIME64:
      return readU8(r) === TimeUnit.MICROSECOND ? new TimeMicrosecond() : new TimeNanosecond();
    case TAG_TIMESTAMP: {
      const unit = readU8(r);
      const tz = readU8(r) !== 0 ? readStr(r) : null;
      if (unit === TimeUnit.SECOND) return new TimestampSecond(tz);
      if (unit === TimeUnit.MILLISECOND) return new TimestampMillisecond(tz);
      if (unit === TimeUnit.MICROSECOND) return new TimestampMicrosecond(tz);
      return new TimestampNanosecond(tz);
    }
    case TAG_DURATION: {
      const unit = readU8(r);
      if (unit === TimeUnit.SECOND) return new DurationSecond();
      if (unit === TimeUnit.MILLISECOND) return new DurationMillisecond();
      if (unit === TimeUnit.MICROSECOND) return new DurationMicrosecond();
      return new DurationNanosecond();
    }
    case TAG_INTERVAL: {
      const unit = readU8(r);
      if (unit === IntervalUnit.YEAR_MONTH) return new IntervalYearMonth();
      if (unit === IntervalUnit.DAY_TIME) return new IntervalDayTime();
      return new IntervalMonthDayNano();
    }
    case TAG_DECIMAL: {
      const byteWidth = readU8(r);
      const precision = readU8(r);
      const scale = readI8(r);
      return new Decimal(scale, precision, byteWidth << 3);
    }
    case TAG_LIST:
      return new List(readField(r));
    case TAG_LARGE_LIST:
      return new LargeList(readField(r));
    case TAG_FIXED_SIZE_LIST: {
      const size = readI32(r);
      return new FixedSizeList(size, readField(r));
    }
    case TAG_STRUCT: {
      const count = readU32(r);
      const fields = new Array(count);
      for (let i = 0; i < count; i++) fields[i] = readField(r);
      return new Struct(fields);
    }
    case TAG_MAP: {
      const keysSorted = readU8(r) !== 0;
      return new Map_(readField(r), keysSorted);
    }
    case TAG_DICTIONARY: {
      const isOrdered = readU8(r) !== 0;
      const indices = readDataType(r);
      const dictionary = readDataType(r);
      return new Dictionary(dictionary, indices, null, isOrdered);
    }
    case TAG_UNION: {
      const dense = readU8(r) !== 0;
      const count = readU32(r);
      const typeIds = new Int32Array(count);
      const fields = new Array(count);
      for (let i = 0; i < count; i++) {
        typeIds[i] = readI8(r);
        fields[i] = readField(r);
      }
      return dense ? new DenseUnion(typeIds, fields) : new SparseUnion(typeIds, fields);
    }
    default:
      throw new Error("Unknown Arrow wire type tag");
  }
}

function viewAs(TypedArray, bytes) {
  if (TypedArray === Uint8Array) return bytes;
  return new TypedArray(bytes.buffer, bytes.byteOffset, bytes.byteLength / TypedArray.BYTES_PER_ELEMENT);
}

function readData(r, buffers, type) {
  const len = readU32(r);
  const nullCount = readU32(r);
  const nullBitmap = readU8(r) !== 0 ? buffers[r.buf++] : undefined;
  const typeId = type.typeId;

  if (typeId === Type.Null) {
    return new Data(type, 0, len, len);
  }
  if (typeId === Type.Bool) {
    return new Data(type, 0, len, nullCount, [undefined, buffers[r.buf++], nullBitmap]);
  }
  if (fixedByteWidth(type) >= 0) {
    const values = viewAs(type.ArrayType, buffers[r.buf++]);
    return new Data(type, 0, len, nullCount, [undefined, values, nullBitmap]);
  }

  switch (typeId) {
    case Type.Utf8:
    case Type.Binary: {
      const offsets = viewAs(Int32Array, buffers[r.buf++]);
      const values = buffers[r.buf++];
      return new Data(type, 0, len, nullCount, [offsets, values, nullBitmap]);
    }
    case Type.LargeUtf8:
    case Type.LargeBinary: {
      const offsets = viewAs(BigInt64Array, buffers[r.buf++]);
      const values = buffers[r.buf++];
      return new Data(type, 0, len, nullCount, [offsets, values, nullBitmap]);
    }
    case Type.Utf8View:
    case Type.BinaryView: {
      const views = buffers[r.buf++];
      const count = readU32(r);
      const variadic = new Array(count);
      for (let i = 0; i < count; i++) variadic[i] = buffers[r.buf++];
      return new Data(type, 0, len, nullCount, [undefined, views, nullBitmap], [], undefined, variadic);
    }
    case Type.List:
    case Type.Map: {
      const offsets = viewAs(Int32Array, buffers[r.buf++]);
      const child = readData(r, buffers, type.children[0].type);
      return new Data(type, 0, len, nullCount, [offsets, undefined, nullBitmap], [child]);
    }
    case Type.LargeList: {
      const offsets = viewAs(BigInt64Array, buffers[r.buf++]);
      const child = readData(r, buffers, type.children[0].type);
      return new Data(type, 0, len, nullCount, [offsets, undefined, nullBitmap], [child]);
    }
    case Type.FixedSizeList: {
      const child = readData(r, buffers, type.children[0].type);
      return new Data(type, 0, len, nullCount, [undefined, undefined, nullBitmap], [child]);
    }
    case Type.Struct: {
      const fields = type.children;
      const children = new Array(fields.length);
      for (let i = 0; i < fields.length; i++) children[i] = readData(r, buffers, fields[i].type);
      return new Data(type, 0, len, nullCount, [undefined, undefined, nullBitmap], children);
    }
    case Type.Dictionary: {
      const keys = viewAs(type.indices.ArrayType, buffers[r.buf++]);
      const mode = readU8(r);
      let dictVec;
      if (mode === DICT_EMPTY) {
        dictVec = new Vector([]);
      } else if (mode === DICT_SINGLE) {
        const dict = readData(r, buffers, type.dictionary);
        dictVec = new Vector([dict]);
        if (r.dicts === null) r.dicts = [];
        r.dicts.push(dictVec);
      } else if (mode === DICT_CHUNKED) {
        const count = readU32(r);
        const chunks = new Array(count);
        for (let i = 0; i < count; i++) chunks[i] = readData(r, buffers, type.dictionary);
        dictVec = new Vector(chunks);
        if (r.dicts === null) r.dicts = [];
        r.dicts.push(dictVec);
      } else if (mode === DICT_CACHED) {
        dictVec = r.dicts[readU32(r)];
      } else {
        throw new Error(`Unknown Arrow dictionary mode: ${mode}`);
      }
      return new Data(type, 0, len, nullCount, [undefined, keys, nullBitmap], [], dictVec);
    }
    case Type.Union: {
      const typeIds = viewAs(Int8Array, buffers[r.buf++]);
      const offsets = type.mode === UnionMode.Dense ? viewAs(Int32Array, buffers[r.buf++]) : undefined;
      const fields = type.children;
      const children = new Array(fields.length);
      for (let i = 0; i < fields.length; i++) children[i] = readData(r, buffers, fields[i].type);
      return new Data(type, 0, len, 0, [offsets, undefined, undefined, typeIds], children);
    }
    default:
      throw new Error(`Unsupported Arrow data type: ${type}`);
  }
}

function readBatch(r, buffers, schema, structType) {
  const numRows = readU32(r);
  const fields = schema.fields;
  const children = new Array(fields.length);
  for (let i = 0; i < fields.length; i++) {
    children[i] = readData(r, buffers, fields[i].type);
  }
  return new RecordBatch(schema, new Data(structType, 0, numRows, 0, undefined, children));
}

function decodeSchema(payload) {
  return readSchema({ meta: payload[0], pos: 0, buf: 1, dicts: null });
}

function decodeBatch(payload, schema, structType) {
  return readBatch({ meta: payload[0], pos: 0, buf: 1, dicts: null }, payload, schema, structType);
}

export function arrowFromHost(payload, kind) {
  const r = { meta: payload[0], pos: 0, buf: 1, dicts: null };
  const schema = readSchema(r);
  if (kind === "schema") return schema;
  const batchCount = readU32(r);
  if (kind === "array") {
    const type = schema.fields[0].type;
    const chunks = new Array(batchCount);
    for (let i = 0; i < batchCount; i++) {
      readU32(r);
      chunks[i] = readData(r, payload, type);
    }
    return new Vector(chunks);
  }
  const structType = new Struct(schema.fields);
  if (kind === "recordBatch") {
    return readBatch(r, payload, schema, structType);
  }
  const batches = new Array(batchCount);
  for (let i = 0; i < batchCount; i++) {
    batches[i] = readBatch(r, payload, schema, structType);
  }
  return new Table(schema, batches);
}

// A returned stream crosses as its schema once, `next()` returning each batch's
// buffers against that schema or null at the end, and `close()`.
export class RecordBatchStream {
  #native;
  #structType;
  #closed = false;

  constructor(native) {
    this.#native = native;
    this.schema = decodeSchema(native.schema);
    this.#structType = new Struct(this.schema.fields);
  }

  async next() {
    if (this.#closed) return { done: true, value: undefined };
    checkNative();
    const batch = await nativePromise(this.#native.next());
    if (batch === null) {
      this.close();
      return { done: true, value: undefined };
    }
    return { done: false, value: decodeBatch(batch, this.schema, this.#structType) };
  }

  async return() {
    this.close();
    return { done: true, value: undefined };
  }

  close() {
    if (this.#closed) return;
    this.#closed = true;
    if (!nativeUsable()) return;
    this.#native.close();
  }

  [Symbol.asyncIterator]() {
    return this;
  }
}
if (globalThis.Symbol.asyncDispose) {
  RecordBatchStream.prototype[globalThis.Symbol.asyncDispose] = async function () {
    this.close();
  };
}

export function arrowStreamFromHost(native) {
  return new RecordBatchStream(native);
}

// A stream argument crosses as its schema once and a `start` that Rust calls
// with a feed. The source writes each batch when Rust asks and closes once
// Rust drops the stream.
export async function arrowStreamToHost(source, sources) {
  const { schema, batches, first } = await openSource(source);
  let started = false;
  sources.push(() => {
    if (!started) void closeSource(batches);
  });
  return {
    schema: encodeSchema(schema),
    start(feed) {
      started = true;
      void writeBatches(feed, schema, batches, first);
    },
  };
}

export function closeSources(sources) {
  for (const close of sources) close();
}

// Find a source's schema and its batches. A table has both, an apache-arrow
// reader has a schema once it is open, and otherwise the first batch has one.
async function openSource(source) {
  if (Array.isArray(source?.batches) && source.schema != null) {
    return { schema: source.schema, batches: source.batches[Symbol.iterator]() };
  }
  if (typeof source?.open === "function") await source.open();
  const batches = source?.[Symbol.asyncIterator]?.() ?? source?.[Symbol.iterator]?.();
  if (batches === undefined) {
    throw new TypeError("Expected a Table, or an iterable or async iterable of RecordBatch");
  }
  if (source.schema != null) return { schema: source.schema, batches };
  const first = await batches.next();
  if (first.done) {
    throw new TypeError("An empty source has no schema: pass a Table, or an apache-arrow RecordBatchReader");
  }
  return { schema: first.value.schema, batches, first: first.value };
}

async function writeBatches(feed, schema, batches, first) {
  let pending = first;
  try {
    while (true) {
      checkNative();
      if (!(await nativePromise(feed.asked()))) break;
      let batch = pending;
      pending = undefined;
      if (batch === undefined) {
        const next = await batches.next();
        if (next.done) {
          feed.finish();
          return;
        }
        batch = next.value;
      }
      feed.write(encodeBatch(schema, inSchema(batch, schema)));
    }
  } catch (error) {
    if (nativeUsable()) feed.fail(error instanceof Error ? error.message : String(error));
  }
  // Rust stopped reading, or the source failed.
  await closeSource(batches);
}

// A batch crosses with the stream's schema: a table's batches lack its
// metadata, and the chunks of one source can differ in nullability.
function inSchema(batch, schema) {
  const checked = arrowValue(batch, RecordBatch, "RecordBatch");
  return checked.schema === schema ? checked : new RecordBatch(schema, checked.data);
}

async function closeSource(batches) {
  try {
    await batches.return?.();
  } catch {
    // The source had already failed, and Rust has its error.
  }
}
