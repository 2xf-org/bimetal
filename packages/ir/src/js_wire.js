// Shared binary wire codec for JavaScript hosts (WebAssembly and Node.js).
//
// Outbound (Rust -> JS) layout:
//   [u32 LE shapesOffset][u32 LE stringsOffset][main stream][shapes table][utf-8 strings]
// Inbound (JS -> Rust) layout:
//   [main stream] with inline shape interning and depth/cycle sentinels.
function createWireCodec(getBuffer, commitIn) {
  const OUT_NULL = 0;
  const OUT_FALSE = 1;
  const OUT_TRUE = 2;
  const OUT_I32 = 3;
  const OUT_U32 = 4;
  const OUT_F32 = 5;
  const OUT_F64 = 6;
  const OUT_I64 = 7;
  const OUT_U64 = 8;
  const OUT_I128 = 9;
  const OUT_U128 = 10;
  const OUT_STR = 11;
  const OUT_BYTES = 12;
  const OUT_ARRAY = 13;
  const OUT_MAP = 14;
  const OUT_STRUCT = 15;
  const OUT_ARRAY_STREAM = 16;
  const OUT_MAP_STREAM = 17;

  const IN_NULL = 0;
  const IN_UNDEFINED = 1;
  const IN_FALSE = 2;
  const IN_TRUE = 3;
  const IN_I32 = 4;
  const IN_F64 = 5;
  const IN_BIGINT_I64 = 6;
  const IN_BIGINT_U64 = 7;
  const IN_BIGINT_WIDE = 8;
  const IN_STR = 9;
  const IN_BYTES = 10;
  const IN_ARRAY = 11;
  const IN_OBJ_DEF = 12;
  const IN_OBJ_REF = 13;
  const IN_OBJ_RAW = 14;
  const IN_MAP_ENTRIES = 15;
  const IN_ITERABLE = 16;
  const IN_CYCLE_ARRAY = 17;
  const IN_CYCLE_OBJ = 18;
  const IN_TOO_DEEP = 19;
  const IN_OTHER = 20;
  const IN_LONE_SURROGATE = 21;
  const IN_THROWN = 22;
  const IN_OBJ_MIXED = 23;
  const IN_ARRAY_BUFFER = 24;

  const I64_MIN = -(1n << 63n);
  const I64_MAX = (1n << 63n) - 1n;
  const U64_MAX = (1n << 64n) - 1n;
  const MAX_DEPTH = 128;
  const MAX_CACHE = 512;
  const SCRATCH_CAPACITY = 65536;
  const THROWN_SENTINEL = Symbol();

  const propIsEnum = Object.prototype.propertyIsEnumerable;
  const textDecoder = new TextDecoder("utf-8", { ignoreBOM: true });
  const textEncoder = new TextEncoder();
  const factoryCache = new Map();
  const encoderCache = new Map();
  const emptyObject = Object.freeze({});
  const makeEmpty = () => emptyObject;

  // Small ring cache of recently decoded outbound shape tables, keyed by exact
  // raw wire bytes so repeated calls skip key decoding and factory lookups.
  const SHAPE_RING_SIZE = 8;
  const shapeRingBytes = new Array(SHAPE_RING_SIZE);
  const shapeRingValues = new Array(SHAPE_RING_SIZE);
  let shapeRingCount = 0;
  let shapeRingNext = 0;

  // JS-side scratch buffer used when encoding into WebAssembly so Wasm linear
  // memory is never touched until object traversal completes.
  const scratchBuf = commitIn !== null ? new ArrayBuffer(SCRATCH_CAPACITY) : null;
  const scratchU8 = scratchBuf !== null ? new Uint8Array(scratchBuf) : null;
  const scratchDv = scratchBuf !== null ? new DataView(scratchBuf) : null;

  // Thrown property-getter exceptions deferred until Rust reads or skips the
  // field, grouped in per-encode frames so re-entrant calls isolate cleanup.
  const thrownErrors = new Map();
  const thrownFrames = [];
  let nextThrownId = 0;

  const isWasm = commitIn !== null;
  let cachedBuf = isWasm ? null : getBuffer();
  let cachedU8 = cachedBuf !== null ? new Uint8Array(cachedBuf) : null;
  let cachedDv = cachedBuf !== null ? new DataView(cachedBuf) : null;
  let wasmFixedPtr = -1;

  function refreshViews() {
    if (!isWasm) return;
    const buf = getBuffer();
    if (buf !== cachedBuf) {
      cachedBuf = buf;
      cachedU8 = new Uint8Array(buf);
      cachedDv = new DataView(buf);
    }
  }

  function cacheSet(map, key, value) {
    if (map.size >= MAX_CACHE) {
      map.delete(map.keys().next().value);
    }
    map.set(key, value);
  }

  function defineEntry(target, key, item) {
    if (key === "__proto__") {
      Object.defineProperty(target, key, {
        value: item,
        writable: true,
        enumerable: true,
        configurable: true,
      });
    } else {
      target[key] = item;
    }
  }

  function compileFactory(keys) {
    const n = keys.length;
    if (n === 0) return makeEmpty;
    const params = new Array(n);
    const props = new Array(n);
    for (let i = 0; i < n; i++) {
      params[i] = `v${i}`;
      const k = keys[i];
      const lit = JSON.stringify(k);
      props[i] = k === "__proto__" ? `[${lit}]:v${i}` : `${lit}:v${i}`;
    }
    try {
      return new Function(...params, `return Object.freeze({${props.join(",")}});`);
    } catch {
      const captured = keys.slice();
      return function (...values) {
        const obj = {};
        for (let i = 0; i < n; i++) defineEntry(obj, captured[i], values[i]);
        return Object.freeze(obj);
      };
    }
  }

  const noopEncoder = () => {};

  function compileFieldEncoder(keys) {
    const n = keys.length;
    if (n === 0) return noopEncoder;
    let cacheKey = "";
    for (let i = 0; i < n; i++) cacheKey += `${keys[i].length}:${keys[i]}`;
    let fn = encoderCache.get(cacheKey);
    if (fn !== undefined) return fn;
    let body = "let _v;";
    for (let i = 0; i < n; i++) {
      const lit = JSON.stringify(keys[i]);
      body += `try{_v=v[${lit}];}catch(_e){t(_e);_v=s;}if(_v!==s)w(_v,d);`;
    }
    try {
      fn = new Function("v", "w", "t", "s", "d", body);
    } catch {
      const captured = keys.slice();
      fn = (v, w, t, s, d) => {
        for (let i = 0; i < captured.length; i++) {
          let val;
          try {
            val = v[captured[i]];
          } catch (err) {
            t(err);
            continue;
          }
          w(val, d);
        }
      };
    }
    cacheSet(encoderCache, cacheKey, fn);
    return fn;
  }

  function readAsciiOrUtf8(u8, start, len) {
    if (len === 0) return "";
    if (len <= 32) {
      let out = "";
      for (let i = 0; i < len; i++) {
        const c = u8[start + i];
        if (c > 0x7f) return textDecoder.decode(u8.subarray(start, start + len));
        out += String.fromCharCode(c);
      }
      return out;
    }
    return textDecoder.decode(u8.subarray(start, start + len));
  }

  function parseShapes(u8, shapesOffset, stringsOffset) {
    const byteLen = stringsOffset - shapesOffset;
    for (let r = 0; r < shapeRingCount; r++) {
      const cached = shapeRingBytes[r];
      if (cached.length !== byteLen) continue;
      let match = true;
      for (let i = 0; i < byteLen; i++) {
        if (cached[i] !== u8[shapesOffset + i]) {
          match = false;
          break;
        }
      }
      if (match) return shapeRingValues[r];
    }

    let sp = shapesOffset;
    let shapeCount = u8[sp++];
    if (shapeCount >= 0x80) {
      shapeCount &= 0x7f;
      let shift = 7;
      for (;;) {
        const b = u8[sp++];
        shapeCount |= (b & 0x7f) << shift;
        if (b < 0x80) break;
        shift += 7;
      }
    }
    const shapes = new Array(shapeCount);
    for (let s = 0; s < shapeCount; s++) {
      let fieldCount = u8[sp++];
      if (fieldCount >= 0x80) {
        fieldCount &= 0x7f;
        let shift = 7;
        for (;;) {
          const b = u8[sp++];
          fieldCount |= (b & 0x7f) << shift;
          if (b < 0x80) break;
          shift += 7;
        }
      }
      let fn;
      if (fieldCount === 0) {
        fn = makeEmpty;
      } else {
        const keys = new Array(fieldCount);
        let cacheKey = "";
        for (let f = 0; f < fieldCount; f++) {
          let klen = u8[sp++];
          if (klen >= 0x80) {
            klen &= 0x7f;
            let shift = 7;
            for (;;) {
              const b = u8[sp++];
              klen |= (b & 0x7f) << shift;
              if (b < 0x80) break;
              shift += 7;
            }
          }
          const k = readAsciiOrUtf8(u8, sp, klen);
          sp += klen;
          keys[f] = k;
          cacheKey += `${k.length}:${k}`;
        }
        fn = factoryCache.get(cacheKey);
        if (fn === undefined) {
          fn = compileFactory(keys);
          cacheSet(factoryCache, cacheKey, fn);
        }
      }
      shapes[s] = { len: fieldCount, fn };
    }

    if (byteLen <= 4096) {
      shapeRingBytes[shapeRingNext] = u8.slice(shapesOffset, stringsOffset);
      shapeRingValues[shapeRingNext] = shapes;
      shapeRingNext = (shapeRingNext + 1) % SHAPE_RING_SIZE;
      if (shapeRingCount < SHAPE_RING_SIZE) shapeRingCount++;
    }
    return shapes;
  }

  // Hoisted decoder cursor state to avoid per-call closure allocations.
  let dU8 = null;
  let dDv = null;
  let dPos = 0;
  let dStrPos = 0;
  let dStrings = "";
  let dShapes = null;
  let decoding = false;

  function readU32() {
    let b = dU8[dPos++];
    if (b < 0x80) return b;
    let value = b & 0x7f;
    let shift = 7;
    for (;;) {
      b = dU8[dPos++];
      value |= (b & 0x7f) << shift;
      if (b < 0x80) return value >>> 0;
      shift += 7;
    }
  }

  function readVal() {
    const tag = dU8[dPos++];
    switch (tag) {
      case OUT_NULL:
        return null;
      case OUT_FALSE:
        return false;
      case OUT_TRUE:
        return true;
      case OUT_I32: {
        const v = dDv.getInt32(dPos, true);
        dPos += 4;
        return v;
      }
      case OUT_U32: {
        const v = dDv.getUint32(dPos, true);
        dPos += 4;
        return v;
      }
      case OUT_F32: {
        const v = dDv.getFloat32(dPos, true);
        dPos += 4;
        return v;
      }
      case OUT_F64: {
        const v = dDv.getFloat64(dPos, true);
        dPos += 8;
        return v;
      }
      case OUT_I64: {
        const v = dDv.getBigInt64(dPos, true);
        dPos += 8;
        return v;
      }
      case OUT_U64: {
        const v = dDv.getBigUint64(dPos, true);
        dPos += 8;
        return v;
      }
      case OUT_I128: {
        const lo = dDv.getBigUint64(dPos, true);
        const hi = dDv.getBigInt64(dPos + 8, true);
        dPos += 16;
        return (hi << 64n) | lo;
      }
      case OUT_U128: {
        const lo = dDv.getBigUint64(dPos, true);
        const hi = dDv.getBigUint64(dPos + 8, true);
        dPos += 16;
        return (hi << 64n) | lo;
      }
      case OUT_STR: {
        const n = readU32();
        if (n === 0) return "";
        const s = dStrings.slice(dStrPos, dStrPos + n);
        dStrPos += n;
        return s;
      }
      case OUT_BYTES: {
        const n = readU32();
        const b = dU8.slice(dPos, dPos + n);
        dPos += n;
        return b;
      }
      case OUT_ARRAY: {
        const n = readU32();
        const arr = new Array(n);
        if (n > 0) {
          const first = dU8[dPos];
          if (first === OUT_I64) {
            let p = dPos;
            let i = 0;
            for (; i < n && dU8[p] === OUT_I64; i++) {
              arr[i] = dDv.getBigInt64(p + 1, true);
              p += 9;
            }
            dPos = p;
            for (; i < n; i++) arr[i] = readVal();
            return Object.freeze(arr);
          }
          if (first === OUT_U64) {
            let p = dPos;
            let i = 0;
            for (; i < n && dU8[p] === OUT_U64; i++) {
              arr[i] = dDv.getBigUint64(p + 1, true);
              p += 9;
            }
            dPos = p;
            for (; i < n; i++) arr[i] = readVal();
            return Object.freeze(arr);
          }
          if (first === OUT_F64) {
            let p = dPos;
            let i = 0;
            for (; i < n && dU8[p] === OUT_F64; i++) {
              arr[i] = dDv.getFloat64(p + 1, true);
              p += 9;
            }
            dPos = p;
            for (; i < n; i++) arr[i] = readVal();
            return Object.freeze(arr);
          }
          if (first === OUT_I32) {
            let p = dPos;
            let i = 0;
            for (; i < n && dU8[p] === OUT_I32; i++) {
              arr[i] = dDv.getInt32(p + 1, true);
              p += 5;
            }
            dPos = p;
            for (; i < n; i++) arr[i] = readVal();
            return Object.freeze(arr);
          }
          if (first === OUT_U32) {
            let p = dPos;
            let i = 0;
            for (; i < n && dU8[p] === OUT_U32; i++) {
              arr[i] = dDv.getUint32(p + 1, true);
              p += 5;
            }
            dPos = p;
            for (; i < n; i++) arr[i] = readVal();
            return Object.freeze(arr);
          }
          if (first === OUT_STR) {
            let p = dPos;
            let sp = dStrPos;
            let i = 0;
            for (; i < n && dU8[p] === OUT_STR; i++) {
              const slen = dU8[p + 1];
              if (slen >= 0x80) break;
              p += 2;
              if (slen === 0) {
                arr[i] = "";
              } else {
                arr[i] = dStrings.slice(sp, sp + slen);
                sp += slen;
              }
            }
            dPos = p;
            dStrPos = sp;
            for (; i < n; i++) arr[i] = readVal();
            return Object.freeze(arr);
          }
        }
        for (let i = 0; i < n; i++) arr[i] = readVal();
        return Object.freeze(arr);
      }
      case OUT_MAP: {
        const n = readU32();
        const obj = {};
        for (let i = 0; i < n; i++) {
          const k = readVal();
          const v = readVal();
          defineEntry(obj, k, v);
        }
        return Object.freeze(obj);
      }
      case OUT_STRUCT: {
        const shapeId = dU8[dPos] | (dU8[dPos + 1] << 8);
        dPos += 2;
        const shape = dShapes[shapeId];
        const fn = shape.fn;
        switch (shape.len) {
          case 0:
            return fn();
          case 1:
            return fn(readVal());
          case 2:
            return fn(readVal(), readVal());
          case 3:
            return fn(readVal(), readVal(), readVal());
          case 4:
            return fn(readVal(), readVal(), readVal(), readVal());
          case 5:
            return fn(readVal(), readVal(), readVal(), readVal(), readVal());
          case 6:
            return fn(readVal(), readVal(), readVal(), readVal(), readVal(), readVal());
          case 7:
            return fn(readVal(), readVal(), readVal(), readVal(), readVal(), readVal(), readVal());
          case 8:
            return fn(
              readVal(),
              readVal(),
              readVal(),
              readVal(),
              readVal(),
              readVal(),
              readVal(),
              readVal(),
            );
          default: {
            const args = new Array(shape.len);
            for (let i = 0; i < shape.len; i++) args[i] = readVal();
            return fn.apply(null, args);
          }
        }
      }
      case OUT_ARRAY_STREAM: {
        const arr = [];
        while (dU8[dPos++] !== 0) arr.push(readVal());
        return Object.freeze(arr);
      }
      case OUT_MAP_STREAM: {
        const obj = {};
        while (dU8[dPos++] !== 0) {
          const k = readVal();
          const v = readVal();
          defineEntry(obj, k, v);
        }
        return Object.freeze(obj);
      }
      default:
        throw new Error(`Unknown wire tag: ${tag}`);
    }
  }

  function decode(basePtrOrBytes, byteLen) {
    let u8;
    let dv;
    let basePtr;
    let end;
    if (typeof basePtrOrBytes === "number") {
      refreshViews();
      u8 = cachedU8;
      dv = cachedDv;
      basePtr = basePtrOrBytes;
      end = basePtr + byteLen;
    } else {
      u8 = basePtrOrBytes;
      dv = new DataView(u8.buffer, u8.byteOffset, u8.byteLength);
      basePtr = 0;
      end = u8.byteLength;
    }

    const shapesOffset = basePtr + dv.getUint32(basePtr, true);
    const stringsOffset = basePtr + dv.getUint32(basePtr + 4, true);

    const allStrings =
      stringsOffset < end ? textDecoder.decode(u8.subarray(stringsOffset, end)) : "";
    const shapes = shapesOffset < stringsOffset ? parseShapes(u8, shapesOffset, stringsOffset) : null;

    if (!decoding) {
      decoding = true;
      dU8 = u8;
      dDv = dv;
      dPos = basePtr + 8;
      dStrPos = 0;
      dStrings = allStrings;
      dShapes = shapes;
      try {
        return readVal();
      } finally {
        dU8 = null;
        dDv = null;
        dStrings = "";
        dShapes = null;
        decoding = false;
      }
    }

    const prevU8 = dU8;
    const prevDv = dDv;
    const prevPos = dPos;
    const prevStrPos = dStrPos;
    const prevStrings = dStrings;
    const prevShapes = dShapes;
    dU8 = u8;
    dDv = dv;
    dPos = basePtr + 8;
    dStrPos = 0;
    dStrings = allStrings;
    dShapes = shapes;
    try {
      return readVal();
    } finally {
      dU8 = prevU8;
      dDv = prevDv;
      dPos = prevPos;
      dStrPos = prevStrPos;
      dStrings = prevStrings;
      dShapes = prevShapes;
    }
  }

  // Hoisted encoder state for the non-reentrant fast path; `eU8` always starts
  // at offset 0 (either the fixed 64 KiB scratch/shared buffer or a temporary
  // buffer allocated on overflow or re-entrancy).
  let encoding = false;
  const sharedStack = new Array(MAX_DEPTH + 2);
  let eU8 = null;
  let eDv = null;
  let eCap = 0;
  let ePos = 0;
  let eShared = true;
  let eStack = sharedStack;
  let eShapeKeys = [];
  let eShapeFns = [];
  let eShapeCount = 0;
  let eThrownIds = null;

  function discardThrown(ids) {
    if (ids === null) return;
    for (let i = 0; i < ids.length; i++) thrownErrors.delete(ids[i]);
    if (thrownErrors.size === 0) nextThrownId = 0;
  }

  function finishThrown(rethrowId) {
    const ids = thrownFrames.pop();
    const err = rethrowId >= 0 ? thrownErrors.get(rethrowId) : undefined;
    if (ids !== undefined) discardThrown(ids);
    return err;
  }

  function recordThrown(err) {
    const id = nextThrownId++;
    thrownErrors.set(id, err);
    if (eThrownIds === null) eThrownIds = [id];
    else eThrownIds.push(id);
    if (ePos + 6 > eCap) grow(ePos + 6);
    eU8[ePos++] = IN_THROWN;
    writeU32(id);
  }

  function writeProp(obj, key, depth) {
    let val;
    try {
      val = obj[key];
    } catch (err) {
      recordThrown(err);
      return;
    }
    writeValue(val, depth);
  }

  function describeOther(value) {
    const t = typeof value;
    if (t === "symbol") {
      const desc = value.description;
      return desc == null ? "Symbol" : `Symbol(${desc})`;
    }
    if (t === "function") {
      return value.name ? `Function(${value.name})` : "Function";
    }
    if (value instanceof Error) {
      return `${value.name}: ${value.message}\n${value.stack}`;
    }
    const described = Object.prototype.toString.call(value);
    const match = /^\[object ([^\]]+)\]$/.exec(described);
    return match && match[1] ? match[1] : described;
  }

  function grow(needed) {
    let nextCap = eCap;
    while (nextCap < needed) nextCap *= 2;
    const next = new ArrayBuffer(nextCap);
    const nextU8 = new Uint8Array(next);
    nextU8.set(eU8.subarray(0, ePos));
    eU8 = nextU8;
    eDv = new DataView(next);
    eCap = nextCap;
    eShared = false;
  }

  function ensure(extra) {
    const needed = ePos + extra;
    if (needed > eCap) grow(needed);
  }

  function writeU32(v) {
    if (ePos + 5 > eCap) grow(ePos + 5);
    let p = ePos;
    while (v >= 0x80) {
      eU8[p++] = (v & 0x7f) | 0x80;
      v >>>= 7;
    }
    eU8[p++] = v;
    ePos = p;
  }

  function writeRawStr(str) {
    const slen = str.length;
    if (slen === 0) {
      if (ePos + 1 > eCap) grow(ePos + 1);
      eU8[ePos++] = 0;
      return;
    }
    const worst = 5 + slen * 3;
    if (ePos + worst > eCap) grow(ePos + worst);
    if (slen < 128) {
      const start = ePos + 1;
      let i = 0;
      for (; i < slen; i++) {
        const c = str.charCodeAt(i);
        if (c > 0x7f) break;
        eU8[start + i] = c;
      }
      if (i === slen) {
        eU8[ePos] = slen;
        ePos += 1 + slen;
        return;
      }
    }
    // Encode after a 5-byte varint reservation, then shift left to fit the exact varint width.
    const encodedStart = ePos + 5;
    const { written } = textEncoder.encodeInto(str, eU8.subarray(encodedStart));
    let v = written;
    let p = ePos;
    while (v >= 0x80) {
      eU8[p++] = (v & 0x7f) | 0x80;
      v >>>= 7;
    }
    eU8[p++] = v;
    if (p !== encodedStart) {
      eU8.copyWithin(p, encodedStart, encodedStart + written);
    }
    ePos = p + written;
  }

  function writeTaggedStr(tag, str) {
    const slen = str.length;
    if (slen === 0) {
      if (ePos + 2 > eCap) grow(ePos + 2);
      const p = ePos;
      eU8[p] = tag;
      eU8[p + 1] = 0;
      ePos = p + 2;
      return;
    }
    const worst = 6 + slen * 3;
    if (ePos + worst > eCap) grow(ePos + worst);
    if (slen < 128) {
      const start = ePos + 2;
      let i = 0;
      for (; i < slen; i++) {
        const c = str.charCodeAt(i);
        if (c > 0x7f) {
          if (tag === IN_STR && slen === 1 && c >= 0xd800 && c <= 0xdfff) {
            eU8[ePos++] = IN_LONE_SURROGATE;
            return;
          }
          break;
        }
        eU8[start + i] = c;
      }
      if (i === slen) {
        const p = ePos;
        eU8[p] = tag;
        eU8[p + 1] = slen;
        ePos = p + 2 + slen;
        return;
      }
    }
    eU8[ePos++] = tag;
    writeRawStr(str);
  }

  function matchShape(keys) {
    const klen = keys.length;
    const limit = eShapeCount < 8 ? eShapeCount : 8;
    outer: for (let s = 0; s < limit; s++) {
      const shape = eShapeKeys[s];
      if (shape.length !== klen) continue;
      for (let i = 0; i < klen; i++) {
        if (shape[i] !== keys[i]) continue outer;
      }
      return s;
    }
    return -1;
  }

  function writeValue(v, depth) {
    if (v === null) {
      if (ePos + 1 > eCap) grow(ePos + 1);
      eU8[ePos++] = IN_NULL;
      return;
    }
    if (v === undefined) {
      if (ePos + 1 > eCap) grow(ePos + 1);
      eU8[ePos++] = IN_UNDEFINED;
      return;
    }
    const t = typeof v;
    if (t === "string") {
      writeTaggedStr(IN_STR, v);
      return;
    }
    if (t === "number") {
      if ((v | 0) === v && (v !== 0 || 1 / v > 0)) {
        if (ePos + 5 > eCap) grow(ePos + 5);
        const p = ePos;
        eU8[p] = IN_I32;
        eDv.setInt32(p + 1, v, true);
        ePos = p + 5;
      } else {
        if (ePos + 9 > eCap) grow(ePos + 9);
        const p = ePos;
        eU8[p] = IN_F64;
        eDv.setFloat64(p + 1, v, true);
        ePos = p + 9;
      }
      return;
    }
    if (t === "boolean") {
      if (ePos + 1 > eCap) grow(ePos + 1);
      eU8[ePos++] = v ? IN_TRUE : IN_FALSE;
      return;
    }
    if (t === "bigint") {
      if (v >= I64_MIN && v <= I64_MAX) {
        if (ePos + 9 > eCap) grow(ePos + 9);
        const p = ePos;
        eU8[p] = IN_BIGINT_I64;
        eDv.setBigInt64(p + 1, v, true);
        ePos = p + 9;
      } else if (v >= 0n && v <= U64_MAX) {
        if (ePos + 9 > eCap) grow(ePos + 9);
        const p = ePos;
        eU8[p] = IN_BIGINT_U64;
        eDv.setBigUint64(p + 1, v, true);
        ePos = p + 9;
      } else {
        const neg = v < 0n ? 1 : 0;
        let mag = neg ? -v : v;
        const bytes = [];
        while (mag > 0n) {
          bytes.push(Number(mag & 0xffn));
          mag >>= 8n;
        }
        ensure(2 + 5 + bytes.length);
        eU8[ePos++] = IN_BIGINT_WIDE;
        eU8[ePos++] = neg;
        writeU32(bytes.length);
        for (let i = 0; i < bytes.length; i++) eU8[ePos++] = bytes[i];
      }
      return;
    }
    if (t !== "object") {
      writeTaggedStr(IN_OTHER, describeOther(v));
      return;
    }

    if (depth > 0) {
      for (let d = depth - 1; d >= 0; d--) {
        if (eStack[d] === v) {
          if (ePos + 1 > eCap) grow(ePos + 1);
          eU8[ePos++] = Array.isArray(v) ? IN_CYCLE_ARRAY : IN_CYCLE_OBJ;
          return;
        }
      }
      if (depth >= MAX_DEPTH) {
        if (ePos + 1 > eCap) grow(ePos + 1);
        eU8[ePos++] = IN_TOO_DEEP;
        return;
      }
    }

    if (Array.isArray(v)) {
      eStack[depth] = v;
      const len = v.length;
      if (ePos + 6 > eCap) grow(ePos + 6);
      eU8[ePos++] = IN_ARRAY;
      writeU32(len);
      if (len > 0) {
        const firstType = typeof v[0];
        if (firstType === "bigint") {
          ensure(len * 9);
          for (let i = 0; i < len; i++) {
            const item = v[i];
            if (typeof item === "bigint") {
              if (item >= I64_MIN && item <= I64_MAX) {
                if (ePos + 9 > eCap) grow(ePos + 9);
                const p = ePos;
                eU8[p] = IN_BIGINT_I64;
                eDv.setBigInt64(p + 1, item, true);
                ePos = p + 9;
                continue;
              }
              if (item >= 0n && item <= U64_MAX) {
                if (ePos + 9 > eCap) grow(ePos + 9);
                const p = ePos;
                eU8[p] = IN_BIGINT_U64;
                eDv.setBigUint64(p + 1, item, true);
                ePos = p + 9;
                continue;
              }
            }
            writeValue(item, depth + 1);
          }
          eStack[depth] = null;
          return;
        }
        if (firstType === "number") {
          ensure(len * 9);
          for (let i = 0; i < len; i++) {
            const item = v[i];
            if (typeof item === "number") {
              if ((item | 0) === item && (item !== 0 || 1 / item > 0)) {
                if (ePos + 5 > eCap) grow(ePos + 5);
                const p = ePos;
                eU8[p] = IN_I32;
                eDv.setInt32(p + 1, item, true);
                ePos = p + 5;
              } else {
                if (ePos + 9 > eCap) grow(ePos + 9);
                const p = ePos;
                eU8[p] = IN_F64;
                eDv.setFloat64(p + 1, item, true);
                ePos = p + 9;
              }
              continue;
            }
            writeValue(item, depth + 1);
          }
          eStack[depth] = null;
          return;
        }
        if (firstType === "string") {
          for (let i = 0; i < len; i++) {
            const item = v[i];
            if (typeof item === "string") {
              writeTaggedStr(IN_STR, item);
            } else {
              writeValue(item, depth + 1);
            }
          }
          eStack[depth] = null;
          return;
        }
      }
      const nextDepth = depth + 1;
      for (let i = 0; i < len; i++) writeValue(v[i], nextDepth);
      eStack[depth] = null;
      return;
    }

    const proto = Object.getPrototypeOf(v);
    const isPlain = proto === Object.prototype || proto === null;
    if (!isPlain) {
      if (v instanceof Uint8Array) {
        ensure(6 + v.byteLength);
        eU8[ePos++] = IN_BYTES;
        writeU32(v.byteLength);
        eU8.set(v, ePos);
        ePos += v.byteLength;
        return;
      }
      if (v instanceof ArrayBuffer) {
        const view = new Uint8Array(v);
        ensure(6 + view.byteLength);
        eU8[ePos++] = IN_ARRAY_BUFFER;
        writeU32(view.byteLength);
        eU8.set(view, ePos);
        ePos += view.byteLength;
        return;
      }
      if (v instanceof Map) {
        eStack[depth] = v;
        ensure(6);
        eU8[ePos++] = IN_MAP_ENTRIES;
        writeU32(v.size);
        const nextDepth = depth + 1;
        for (const [mk, mv] of v) {
          writeValue(mk, nextDepth);
          writeValue(mv, nextDepth);
        }
        eStack[depth] = null;
        return;
      }
      if (typeof v[Symbol.iterator] === "function") {
        eStack[depth] = v;
        const items = Array.from(v);
        ensure(6);
        eU8[ePos++] = IN_ITERABLE;
        writeU32(items.length);
        const nextDepth = depth + 1;
        for (let i = 0; i < items.length; i++) writeValue(items[i], nextDepth);
        eStack[depth] = null;
        return;
      }
    }

    eStack[depth] = v;
    const keys = Object.keys(v);
    const klen = keys.length;
    if (!isPlain && klen === 0) {
      const desc = describeOther(v);
      if (desc !== "Object") {
        eStack[depth] = null;
        writeTaggedStr(IN_OTHER, desc);
        return;
      }
    }
    const allKeys = Object.getOwnPropertyNames(v);
    if (allKeys.length > klen) {
      const hiddenKeys = [];
      for (let i = 0; i < allKeys.length; i++) {
        const k = allKeys[i];
        if (!propIsEnum.call(v, k)) hiddenKeys.push(k);
      }
      if (hiddenKeys.length > 0) {
        ensure(11);
        eU8[ePos++] = IN_OBJ_MIXED;
        writeU32(klen);
        writeU32(hiddenKeys.length);
        const nextDepth = depth + 1;
        for (let i = 0; i < klen; i++) {
          const k = keys[i];
          writeRawStr(k);
          writeProp(v, k, nextDepth);
        }
        for (let i = 0; i < hiddenKeys.length; i++) {
          const k = hiddenKeys[i];
          writeRawStr(k);
          writeProp(v, k, nextDepth);
        }
        eStack[depth] = null;
        return;
      }
    }
    const hit = matchShape(keys);
    if (hit >= 0) {
      if (ePos + 3 > eCap) grow(ePos + 3);
      const p = ePos;
      eU8[p] = IN_OBJ_REF;
      eU8[p + 1] = hit & 0xff;
      eU8[p + 2] = (hit >>> 8) & 0xff;
      ePos = p + 3;
      let fieldFn = eShapeFns[hit];
      if (fieldFn === null) {
        fieldFn = compileFieldEncoder(eShapeKeys[hit]);
        eShapeFns[hit] = fieldFn;
      }
      fieldFn(v, writeValue, recordThrown, THROWN_SENTINEL, depth + 1);
    } else if (eShapeCount < 65535) {
      const id = eShapeCount++;
      eShapeKeys[id] = keys;
      eShapeFns[id] = null;
      if (ePos + 8 > eCap) grow(ePos + 8);
      const p = ePos;
      eU8[p] = IN_OBJ_DEF;
      eU8[p + 1] = id & 0xff;
      eU8[p + 2] = (id >>> 8) & 0xff;
      ePos = p + 3;
      writeU32(klen);
      for (let i = 0; i < klen; i++) writeRawStr(keys[i]);
      const nextDepth = depth + 1;
      for (let i = 0; i < klen; i++) writeProp(v, keys[i], nextDepth);
    } else {
      ensure(6);
      eU8[ePos++] = IN_OBJ_RAW;
      writeU32(klen);
      const nextDepth = depth + 1;
      for (let i = 0; i < klen; i++) {
        const k = keys[i];
        writeRawStr(k);
        writeProp(v, k, nextDepth);
      }
    }
    eStack[depth] = null;
  }

  function commitWasm(src, len, hasThrown) {
    let ptr;
    let flags = hasThrown ? 0x80000000 : 0;
    if (len <= SCRATCH_CAPACITY) {
      if (wasmFixedPtr < 0) wasmFixedPtr = commitIn(SCRATCH_CAPACITY);
      ptr = wasmFixedPtr;
    } else {
      ptr = commitIn(len);
      flags |= 0x40000000;
    }
    refreshViews();
    if (len <= 64) {
      for (let i = 0; i < len; i++) cachedU8[ptr + i] = src[i];
    } else {
      cachedU8.set(src.subarray(0, len), ptr);
    }
    return (len | flags) >>> 0;
  }

  function deferWasmError(error) {
    const id = nextThrownId++;
    thrownErrors.set(id, error);
    thrownFrames.push([id]);
    const errBytes = new Uint8Array(6);
    errBytes[0] = IN_THROWN;
    let p = 1;
    let v = id >>> 0;
    while (v >= 0x80) {
      errBytes[p++] = (v & 0x7f) | 0x80;
      v >>>= 7;
    }
    errBytes[p++] = v;
    return commitWasm(errBytes, p, true);
  }

  function encodeReentrant(value) {
    const prevU8 = eU8;
    const prevDv = eDv;
    const prevCap = eCap;
    const prevPos = ePos;
    const prevShared = eShared;
    const prevStack = eStack;
    const prevShapeKeys = eShapeKeys;
    const prevShapeFns = eShapeFns;
    const prevShapeCount = eShapeCount;
    const prevThrownIds = eThrownIds;

    const tmpCap = 4096;
    const tmp = new ArrayBuffer(tmpCap);
    eU8 = new Uint8Array(tmp);
    eDv = new DataView(tmp);
    eCap = tmpCap;
    ePos = 0;
    eShared = false;
    eStack = new Array(MAX_DEPTH + 2);
    eShapeKeys = [];
    eShapeFns = [];
    eShapeCount = 0;
    eThrownIds = null;

    try {
      writeValue(value, 0);
      const len = ePos;
      if (isWasm) {
        const hasThrown = eThrownIds !== null;
        if (hasThrown) thrownFrames.push(eThrownIds);
        return commitWasm(eU8, len, hasThrown);
      }
      const payload = eU8.subarray(0, len);
      if (eThrownIds !== null) {
        thrownFrames.push(eThrownIds);
        return [payload, true];
      }
      return payload;
    } catch (error) {
      discardThrown(eThrownIds);
      if (isWasm) return deferWasmError(error);
      throw error;
    } finally {
      eU8 = prevU8;
      eDv = prevDv;
      eCap = prevCap;
      ePos = prevPos;
      eShared = prevShared;
      eStack = prevStack;
      eShapeKeys = prevShapeKeys;
      eShapeFns = prevShapeFns;
      eShapeCount = prevShapeCount;
      eThrownIds = prevThrownIds;
    }
  }

  function encode(value) {
    if (encoding) return encodeReentrant(value);
    encoding = true;
    if (isWasm) {
      eU8 = scratchU8;
      eDv = scratchDv;
      eCap = SCRATCH_CAPACITY;
    } else {
      eU8 = cachedU8;
      eDv = cachedDv;
      eCap = cachedBuf.byteLength;
    }
    ePos = 0;
    eShared = true;
    eStack = sharedStack;
    eShapeCount = 0;
    eThrownIds = null;
    try {
      writeValue(value, 0);
      const len = ePos;
      if (isWasm) {
        const hasThrown = eThrownIds !== null;
        if (hasThrown) thrownFrames.push(eThrownIds);
        return commitWasm(eU8, len, hasThrown);
      }
      const payload = eShared ? len : eU8.subarray(0, len);
      if (eThrownIds !== null) {
        thrownFrames.push(eThrownIds);
        return [payload, true];
      }
      return payload;
    } catch (error) {
      for (let i = 0; i < MAX_DEPTH + 2; i++) sharedStack[i] = null;
      discardThrown(eThrownIds);
      if (isWasm) return deferWasmError(error);
      throw error;
    } finally {
      for (let i = 0; i < eShapeCount; i++) {
        eShapeKeys[i] = null;
        eShapeFns[i] = null;
      }
      eShapeCount = 0;
      eThrownIds = null;
      eU8 = null;
      eDv = null;
      encoding = false;
    }
  }

  return { encode, decode, finishThrown };
}
