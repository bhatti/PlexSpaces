"use strict";
(() => {
  var __defProp = Object.defineProperty;
  var __export = (target, all) => {
    for (var name in all)
      __defProp(target, name, { get: all[name], enumerable: true });
  };

  // wit-stub:plexspaces:actor/host-logging@0.1.0
  var log = () => void 0;
  var nowMs = () => void 0;

  // node_modules/@plexspaces/sdk/dist/wit-payload.js
  function decodeWitPayloadUtf8(input) {
    if (typeof input === "string") {
      return input;
    }
    if (input instanceof ArrayBuffer) {
      return new TextDecoder("utf-8", { fatal: false }).decode(new Uint8Array(input));
    }
    if (ArrayBuffer.isView(input)) {
      const v = input;
      return new TextDecoder("utf-8", { fatal: false }).decode(new Uint8Array(v.buffer, v.byteOffset, v.byteLength));
    }
    return "";
  }
  function encodeWitPayloadUtf8(text3) {
    return new TextEncoder().encode(text3);
  }

  // node_modules/@plexspaces/sdk/dist/actor.js
  var CHAR_QUOTE = 34;
  var CHAR_BACKSLASH = 92;
  var CHAR_NEWLINE = 10;
  var CHAR_CR = 13;
  var CHAR_TAB = 9;
  var CHAR_SPACE = 32;
  var ESCAPE_TABLE = [];
  for (let i = 0; i < 128; i++) {
    if (i === CHAR_QUOTE)
      ESCAPE_TABLE[i] = '\\"';
    else if (i === CHAR_BACKSLASH)
      ESCAPE_TABLE[i] = "\\\\";
    else if (i === CHAR_NEWLINE)
      ESCAPE_TABLE[i] = "\\n";
    else if (i === CHAR_CR)
      ESCAPE_TABLE[i] = "\\r";
    else if (i === CHAR_TAB)
      ESCAPE_TABLE[i] = "\\t";
    else if (i < CHAR_SPACE) {
      const h1 = i >> 4 & 15;
      const h0 = i & 15;
      ESCAPE_TABLE[i] = "\\u00" + String.fromCharCode(h1 < 10 ? 48 + h1 : 87 + h1) + String.fromCharCode(h0 < 10 ? 48 + h0 : 87 + h0);
    } else {
      ESCAPE_TABLE[i] = "";
    }
  }

  // node_modules/@plexspaces/sdk/dist/wire/proto-wire-common.js
  function appendVarint(buf, xIn) {
    if (!Number.isFinite(xIn) || xIn < 0 || xIn > Number.MAX_SAFE_INTEGER) {
      throw new Error("appendVarint expects a non-negative safe integer");
    }
    let n = BigInt(Math.floor(xIn));
    const parts = [];
    while (n >= 0x80n) {
      parts.push(Number(n & 0xffn) | 128);
      n >>= 7n;
    }
    parts.push(Number(n));
    return concatBytes(buf, new Uint8Array(parts));
  }
  function appendLengthDelimited(buf, fieldNum, inner) {
    const tag = BigInt(fieldNum << 3 | 2);
    let b = appendVarint(buf, Number(tag));
    b = appendVarint(b, inner.length);
    return concatBytes(b, inner);
  }
  function concatBytes(a, b) {
    const out = new Uint8Array(a.length + b.length);
    out.set(a, 0);
    out.set(b, a.length);
    return out;
  }
  var WireFormatError = class extends Error {
  };
  function readVarint(data, pos) {
    let x = 0n;
    let s = 0n;
    const orig = pos;
    for (let i = 0; i < 10; i++) {
      if (pos >= data.length)
        throw new WireFormatError("varint buffer underflow");
      const b = data[pos];
      pos++;
      if (b < 128) {
        return { value: x | BigInt(b) << s, n: pos - orig };
      }
      x |= BigInt(b & 127) << s;
      s += 7n;
    }
    throw new WireFormatError("varint too long");
  }
  function skipField(data, pos, wireType) {
    switch (wireType) {
      case 0: {
        const { n } = readVarint(data, pos);
        return pos + n;
      }
      case 1:
        if (pos + 8 > data.length)
          throw new WireFormatError("fixed64 underflow");
        return pos + 8;
      case 2: {
        return readLengthDelimited(data, pos).nextPos;
      }
      case 5:
        if (pos + 4 > data.length)
          throw new WireFormatError("fixed32 underflow");
        return pos + 4;
      default:
        throw new WireFormatError(`unknown wire type ${wireType}`);
    }
  }
  function readLengthDelimited(data, pos) {
    const { value: ln, n } = readVarint(data, pos);
    const start = pos + n;
    if (ln > BigInt(data.length - start))
      throw new WireFormatError("length-delimited field truncated");
    const end = start + Number(ln);
    const copy = new Uint8Array(end - start);
    copy.set(data.subarray(start, end));
    return { slice: copy, nextPos: end };
  }

  // node_modules/@plexspaces/sdk/dist/wire/tuplespace-proto-wire.js
  var MIN_INT64 = -9223372036854775808n;
  var MAX_INT64 = 9223372036854775807n;
  function encodeTupleField(v, allowWildcardStar) {
    if (v === null || v === void 0) {
      return appendVarint(new Uint8Array([56]), 1);
    }
    if (typeof v === "string") {
      if (allowWildcardStar && v === "*") {
        return appendVarint(new Uint8Array([56]), 1);
      }
      const enc3 = new TextEncoder();
      const bytes2 = new Uint8Array(enc3.encode(v));
      let inner = new Uint8Array([26]);
      inner = appendVarint(inner, bytes2.length);
      inner = concatBytes(inner, bytes2);
      return inner;
    }
    if (typeof v === "boolean") {
      const inner = new Uint8Array([32]);
      return appendVarint(inner, v ? 1 : 0);
    }
    if (typeof v === "number" && Number.isFinite(v)) {
      const t = Math.trunc(v);
      if (t === v && t >= Number(MIN_INT64) && t <= Number(MAX_INT64)) {
        let inner2 = new Uint8Array([8]);
        inner2 = appendVarintSigned(inner2, t);
        return inner2;
      }
      let inner = new Uint8Array([17]);
      const tmp = new Uint8Array(8);
      new DataView(tmp.buffer).setFloat64(0, v, true);
      inner = concatBytes(inner, tmp);
      return inner;
    }
    throw new Error(`unsupported tuple field type ${typeof v}`);
  }
  function appendVarintSigned(buf, xIn) {
    let x = BigInt(xIn);
    if (x < 0n)
      x = BigInt.asUintN(64, x);
    const parts = [];
    let n = x;
    while (n >= 0x80n) {
      parts.push(Number(n & 0xffn) | 128);
      n >>= 7n;
    }
    parts.push(Number(n));
    return concatBytes(buf, new Uint8Array(parts));
  }
  function encodeTupleFields(tuple, allowWildcardStar) {
    let out = new Uint8Array(0);
    for (const el of tuple) {
      const tf = encodeTupleField(el, allowWildcardStar);
      out = appendLengthDelimited(out, 2, tf);
    }
    return out;
  }
  function encodeWriteRequest(tuple) {
    const tupleBody = encodeTupleFields(tuple, false);
    return appendLengthDelimited(new Uint8Array(0), 2, tupleBody);
  }
  function encodeReadRequest(pattern, take, maxResults) {
    const templateBody = encodeTupleFields(pattern, true);
    let out = appendLengthDelimited(new Uint8Array(0), 2, templateBody);
    if (take) {
      out = concatBytes(out, new Uint8Array([40, 1]));
    }
    out = concatBytes(out, new Uint8Array([48]));
    out = appendVarint(out, maxResults >>> 0);
    return out;
  }
  function parseTupleFieldMsg(msg) {
    let pos = 0;
    let last = void 0;
    while (pos < msg.length) {
      const { value: tag, n: tn } = readVarint(msg, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (wt === 0) {
        const { value: v, n: m } = readVarint(msg, pos);
        pos += m;
        if (fn === 1)
          last = Number(v);
        else if (fn === 4)
          last = v !== 0n;
        else if (fn === 6 || fn === 7)
          last = null;
      } else if (wt === 1) {
        if (pos + 8 > msg.length)
          throw new Error("double underflow");
        const view = new DataView(msg.buffer, msg.byteOffset + pos, 8);
        const d = view.getFloat64(0, true);
        pos += 8;
        if (fn === 2)
          last = d;
      } else if (wt === 2) {
        const { slice: chunk, nextPos } = readLengthDelimited(msg, pos);
        pos = nextPos;
        if (fn === 3 || fn === 5) {
          last = new TextDecoder("utf-8", { fatal: false }).decode(chunk);
        }
      } else {
        pos = skipField(msg, pos, wt);
      }
    }
    return last;
  }
  function parseTupleMsg(msg) {
    const fields = [];
    let pos = 0;
    while (pos < msg.length) {
      const { value: tag, n: tn } = readVarint(msg, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 2 && wt === 2) {
        const { slice: sub, nextPos } = readLengthDelimited(msg, pos);
        pos = nextPos;
        fields.push(parseTupleFieldMsg(sub));
      } else {
        pos = skipField(msg, pos, wt);
      }
    }
    return fields;
  }
  function parseReadResponseTuples(data) {
    const tuples = [];
    let pos = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 2 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        tuples.push(parseTupleMsg(slice));
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return tuples;
  }
  function decodeReadResponseFirstTuple(raw) {
    if (raw.length === 0)
      return null;
    try {
      const tuples = parseReadResponseTuples(raw);
      if (tuples.length === 0)
        return null;
      return tuples[0] ?? null;
    } catch {
      return null;
    }
  }
  function decodeReadResponseAllTuples(raw) {
    if (raw.length === 0)
      return [];
    try {
      return parseReadResponseTuples(raw);
    } catch {
      return [];
    }
  }

  // node_modules/@plexspaces/sdk/dist/wire/http-fetch-proto-wire.js
  function utf8Valid(bytes2) {
    try {
      new TextDecoder("utf-8", { fatal: true }).decode(bytes2);
      return true;
    } catch {
      return false;
    }
  }
  function bytesToBase64Sync(bytes2) {
    let bin = "";
    for (let i = 0; i < bytes2.length; i++)
      bin += String.fromCharCode(bytes2[i]);
    if (typeof btoa !== "undefined")
      return btoa(bin);
    const Buf = globalThis.Buffer;
    if (Buf)
      return Buf.from(bytes2).toString("base64");
    throw new Error("base64 encode unavailable");
  }
  function encodeHttpFetchRequestWire(headers, body) {
    let buf = new Uint8Array(0);
    const enc3 = new TextEncoder();
    for (const [k, v] of Object.entries(headers)) {
      const kb = new Uint8Array(enc3.encode(k));
      const vb = new Uint8Array(enc3.encode(v));
      let entry = appendLengthDelimited(new Uint8Array(0), 1, kb);
      entry = appendLengthDelimited(entry, 2, vb);
      buf = appendLengthDelimited(buf, 1, entry);
    }
    const bodyUse = body && body.length > 0 ? new Uint8Array(body) : new Uint8Array(0);
    buf = appendLengthDelimited(buf, 2, bodyUse);
    return buf;
  }
  function parseStringStringMapEntry(entry) {
    let pos = 0;
    let key = "";
    let val = "";
    while (pos < entry.length) {
      const { value: tag, n: tn } = readVarint(entry, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 1 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(entry, pos);
        pos = nextPos;
        key = new TextDecoder("utf-8", { fatal: false }).decode(slice);
      } else if (fn === 2 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(entry, pos);
        pos = nextPos;
        val = new TextDecoder("utf-8", { fatal: false }).decode(slice);
      } else {
        pos = skipField(entry, pos, wt);
      }
    }
    return { key, val };
  }
  function decodeHttpFetchResponseWire(data) {
    const out = {
      status: 0,
      headers: {},
      body: ""
    };
    let pos = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 1 && wt === 0) {
        const { value: v, n: m } = readVarint(data, pos);
        pos += m;
        out.status = Number(v);
      } else if (fn === 2 && wt === 2) {
        const { slice: sl, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        const { key, val } = parseStringStringMapEntry(sl);
        if (key)
          out.headers[key] = val;
      } else if (fn === 3 && wt === 2) {
        const { slice: sl, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        out.body = utf8Valid(sl) ? new TextDecoder("utf-8", { fatal: false }).decode(sl) : bytesToBase64Sync(sl);
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return out;
  }

  // node_modules/@plexspaces/sdk/dist/wire/shard-group-proto-wire.js
  var enc = new TextDecoder("utf-8", { fatal: false });
  var encW = new TextEncoder();
  function appendString(buf, fieldNum, s) {
    if (!s)
      return buf;
    return appendLengthDelimited(buf, fieldNum, new Uint8Array(encW.encode(s)));
  }
  function appendUint32(buf, fieldNum, v) {
    if (v === 0)
      return buf;
    const tag = fieldNum << 3 | 0;
    let b = appendVarint(buf, tag);
    b = appendVarint(b, v >>> 0);
    return b;
  }
  function appendBytes(buf, fieldNum, data) {
    if (data.length === 0)
      return buf;
    return appendLengthDelimited(buf, fieldNum, data);
  }
  function readString(data, pos) {
    const { slice, nextPos } = readLengthDelimited(data, pos);
    return { value: enc.decode(slice), nextPos };
  }
  function readUint32(data, pos) {
    const { value, n } = readVarint(data, pos);
    return { value: Number(value) & 4294967295, nextPos: pos + n };
  }
  function partitionStrategyEnum(s) {
    switch ((s ?? "").toLowerCase()) {
      case "hash":
        return 1;
      case "range":
        return 2;
      case "consistent_hash":
        return 3;
      case "custom":
        return 99;
      default:
        return 0;
    }
  }
  function rebalancePolicyEnum(s) {
    switch ((s ?? "").toLowerCase()) {
      case "none":
        return 1;
      case "on_scale":
        return 2;
      case "load_based":
        return 3;
      default:
        return 0;
    }
  }
  function nodePlacementStrategyEnum(s) {
    switch ((s ?? "").toLowerCase()) {
      case "same_node":
        return 1;
      case "from_registry":
        return 2;
      case "node_ids":
        return 3;
      default:
        return 0;
    }
  }
  function aggregationStrategyEnum(s) {
    switch ((s ?? "").toLowerCase()) {
      case "concat":
        return 1;
      case "merge":
        return 2;
      case "first":
        return 3;
      case "majority":
        return 4;
      default:
        return 0;
    }
  }
  function encodeNodePlacement(placement) {
    let buf = new Uint8Array(0);
    const strategy = nodePlacementStrategyEnum(placement.strategy);
    if (strategy !== 0) {
      buf = appendUint32(buf, 1, strategy);
    }
    const cluster = placement.cluster ?? "";
    buf = appendString(buf, 2, cluster);
    const nodeIds = placement.node_ids;
    if (Array.isArray(nodeIds)) {
      for (const n of nodeIds) {
        buf = appendString(buf, 3, n);
      }
    }
    return buf;
  }
  function encodeDataParallelConfig(cfg) {
    let buf = new Uint8Array(0);
    buf = appendString(buf, 1, cfg.group_id ?? "");
    const shardCount = Number(cfg.shard_count ?? 0) >>> 0;
    if (shardCount > 0)
      buf = appendUint32(buf, 2, shardCount);
    const ps = partitionStrategyEnum(cfg.partition_strategy);
    if (ps !== 0)
      buf = appendUint32(buf, 3, ps);
    const rp = rebalancePolicyEnum(cfg.rebalance_policy);
    if (rp !== 0)
      buf = appendUint32(buf, 4, rp);
    const placement = cfg.placement;
    if (placement && typeof placement === "object") {
      const placementBytes = encodeNodePlacement(placement);
      if (placementBytes.length > 0) {
        buf = appendLengthDelimited(buf, 5, placementBytes);
      }
    }
    return buf;
  }
  function ulid() {
    const t = Date.now();
    const chars = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let id = "";
    let ts = t;
    for (let i = 9; i >= 0; i--) {
      id = chars[ts % 32] + id;
      ts = Math.floor(ts / 32);
    }
    for (let i = 0; i < 16; i++)
      id += chars[Math.floor(Math.random() * 32)];
    return id;
  }
  function encodeMessage(query) {
    const op = query["op"] || query["message_type"] || "call";
    let buf = new Uint8Array(0);
    buf = appendString(buf, 1, ulid());
    buf = appendString(buf, 5, op);
    const payloadObj = { ...query, message_type: op };
    const payloadBytes = new Uint8Array(encW.encode(JSON.stringify(payloadObj)));
    buf = appendBytes(buf, 6, payloadBytes);
    return buf;
  }
  function encodeCreateShardGroupRequest(req) {
    let buf = new Uint8Array(0);
    buf = appendString(buf, 1, ulid());
    const cfgFields = {
      group_id: req.group_id,
      shard_count: req.shard_count,
      partition_strategy: req.partition_strategy,
      rebalance_policy: req.rebalance_policy,
      placement: req.placement
    };
    const cfgBytes = encodeDataParallelConfig(cfgFields);
    buf = appendLengthDelimited(buf, 2, cfgBytes);
    buf = appendString(buf, 3, req.actor_type ?? "");
    const initialState = req.initial_state;
    if (initialState !== void 0 && initialState !== null) {
      const stateBytes = new Uint8Array(encW.encode(JSON.stringify(initialState)));
      if (stateBytes.length > 0) {
        buf = appendBytes(buf, 5, stateBytes);
      }
    }
    const metadata = req.metadata;
    if (metadata && typeof metadata === "object") {
      for (const [k, v] of Object.entries(metadata)) {
        let entry = new Uint8Array(0);
        entry = appendString(entry, 1, k);
        entry = appendString(entry, 2, String(v));
        buf = appendLengthDelimited(buf, 6, entry);
      }
    }
    return buf;
  }
  function encodeDurationMs(ms) {
    const seconds = Math.floor(ms / 1e3);
    const nanos = ms % 1e3 * 1e6;
    let buf = new Uint8Array(0);
    if (seconds > 0) {
      buf = appendVarint(buf, 1 << 3 | 0);
      buf = appendVarint(buf, seconds);
    }
    if (nanos > 0) {
      buf = appendVarint(buf, 2 << 3 | 0);
      buf = appendVarint(buf, nanos);
    }
    return buf;
  }
  function encodeScatterGatherRequest(req) {
    let buf = new Uint8Array(0);
    buf = appendString(buf, 1, ulid());
    buf = appendString(buf, 2, req.group_id ?? "");
    const query = req.query;
    if (query && typeof query === "object") {
      const msgBytes = encodeMessage(query);
      buf = appendLengthDelimited(buf, 3, msgBytes);
    }
    const timeoutMs = Number(req.timeout_ms ?? 3e4);
    if (timeoutMs > 0) {
      const durBytes = encodeDurationMs(timeoutMs);
      if (durBytes.length > 0)
        buf = appendLengthDelimited(buf, 4, durBytes);
    }
    const agg = aggregationStrategyEnum(req.aggregation);
    if (agg !== 0)
      buf = appendUint32(buf, 5, agg);
    const minResponses = Number(req.min_responses ?? 0) >>> 0;
    if (minResponses > 0)
      buf = appendUint32(buf, 6, minResponses);
    return buf;
  }
  function decodeShardGroup(data) {
    const result = {
      config: {},
      actor_type: "",
      shard_actor_ids: [],
      state: 0
    };
    let pos = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 1 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        result.config = decodeDataParallelConfig(slice);
      } else if (fn === 2 && wt === 2) {
        const { value, nextPos } = readString(data, pos);
        pos = nextPos;
        result.actor_type = value;
      } else if (fn === 3 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        result.shard_actor_ids.push(enc.decode(slice));
      } else if (fn === 4 && wt === 0) {
        const { value, nextPos } = readUint32(data, pos);
        pos = nextPos;
        result.state = value;
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return result;
  }
  function decodeDataParallelConfig(data) {
    const result = {
      group_id: "",
      shard_count: 0,
      partition_strategy: 0,
      rebalance_policy: 0
    };
    let pos = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 1 && wt === 2) {
        const { value, nextPos } = readString(data, pos);
        pos = nextPos;
        result.group_id = value;
      } else if (fn === 2 && wt === 0) {
        const { value, nextPos } = readUint32(data, pos);
        pos = nextPos;
        result.shard_count = value;
      } else if (fn === 3 && wt === 0) {
        const { value, nextPos } = readUint32(data, pos);
        pos = nextPos;
        result.partition_strategy = value;
      } else if (fn === 4 && wt === 0) {
        const { value, nextPos } = readUint32(data, pos);
        pos = nextPos;
        result.rebalance_policy = value;
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return result;
  }
  function decodeCreateShardGroupResponse(data) {
    let pos = 0;
    let group = { shard_actor_ids: [] };
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 2 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        group = decodeShardGroup(slice);
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return { group };
  }
  function decodeMessagePayload(data) {
    let pos = 0;
    let payloadBytes = null;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 6 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        payloadBytes = slice;
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    if (!payloadBytes || payloadBytes.length === 0)
      return {};
    const text3 = enc.decode(payloadBytes);
    try {
      return JSON.parse(text3);
    } catch {
      return text3;
    }
  }
  function decodeScatterGatherStats(data) {
    const result = {
      shards_queried: 0,
      shards_responded: 0,
      shards_failed: 0,
      max_latency_ms: 0
    };
    let pos = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 1 && wt === 0) {
        const { value, nextPos } = readUint32(data, pos);
        result.shards_queried = value;
        pos = nextPos;
      } else if (fn === 2 && wt === 0) {
        const { value, nextPos } = readUint32(data, pos);
        result.shards_responded = value;
        pos = nextPos;
      } else if (fn === 3 && wt === 0) {
        const { value, nextPos } = readUint32(data, pos);
        result.shards_failed = value;
        pos = nextPos;
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return result;
  }
  function decodeShardQueryResponse(data) {
    const result = {
      shard_id: 0,
      shard_actor_id: "",
      payload: {},
      success: false,
      error: ""
    };
    let pos = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 2 && wt === 0) {
        const { value, nextPos } = readUint32(data, pos);
        pos = nextPos;
        result.shard_id = value;
      } else if (fn === 3 && wt === 2) {
        const { value, nextPos } = readString(data, pos);
        pos = nextPos;
        result.shard_actor_id = value;
      } else if (fn === 4 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        result.payload = decodeMessagePayload(slice);
      } else if (fn === 6 && wt === 0) {
        const { value, nextPos } = readUint32(data, pos);
        pos = nextPos;
        result.success = value !== 0;
      } else if (fn === 7 && wt === 2) {
        const { value, nextPos } = readString(data, pos);
        pos = nextPos;
        result.error = value;
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return result;
  }
  function decodeScatterGatherResponse(data) {
    const shardResponses = [];
    let stats = null;
    let pos = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 3 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        shardResponses.push(decodeShardQueryResponse(slice));
      } else if (fn === 4 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        stats = decodeScatterGatherStats(slice);
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return { shard_responses: shardResponses, stats: stats ?? {} };
  }
  function decodeBroadcastLikeResponse(data) {
    const shardResponses = [];
    let stats = null;
    let pos = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 2 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        shardResponses.push(decodeShardQueryResponse(slice));
      } else if (fn === 3 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        stats = decodeScatterGatherStats(slice);
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return { shard_responses: shardResponses, stats: stats ?? {} };
  }
  function decodeUint64MapEntry(data) {
    let pos = 0;
    let key = "";
    let value = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 1 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        key = enc.decode(slice);
      } else if (fn === 2 && wt === 0) {
        const { value: v, n: m } = readVarint(data, pos);
        pos += m;
        value = Number(v);
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return { key, value };
  }
  function decodeUint64Map(entries) {
    const result = {};
    for (const entry of entries) {
      const { key, value } = decodeUint64MapEntry(entry);
      if (key)
        result[key] = value;
    }
    return result;
  }
  function keepPrefixOnTruncation(loop) {
    try {
      loop();
    } catch (error) {
      if (!(error instanceof WireFormatError))
        throw error;
    }
  }
  function decodeApplicationMetrics(data) {
    const actorCountEntries = [];
    const counterMetricEntries = [];
    const latencyTotalsEntries = [];
    const latencyMaxEntries = [];
    const latencySamplesEntries = [];
    let pos = 0;
    let supervisorCount = 0;
    let messageCount = 0;
    let errorCount = 0;
    let uptimeSeconds = 0;
    keepPrefixOnTruncation(() => {
      while (pos < data.length) {
        const { value: tag, n: tn } = readVarint(data, pos);
        pos += tn;
        const fn = Number(tag >> 3n);
        const wt = Number(tag & 7n);
        if (fn === 1 && wt === 2) {
          const { slice, nextPos } = readLengthDelimited(data, pos);
          pos = nextPos;
          actorCountEntries.push(slice);
        } else if (fn === 2 && wt === 0) {
          const { value, nextPos } = readUint32(data, pos);
          pos = nextPos;
          supervisorCount = value;
        } else if (fn === 3 && wt === 0) {
          const { value, nextPos } = readUint32(data, pos);
          pos = nextPos;
          uptimeSeconds = value;
        } else if (fn === 4 && wt === 0) {
          const { value: v, n: m } = readVarint(data, pos);
          pos += m;
          messageCount = Number(v);
        } else if (fn === 5 && wt === 0) {
          const { value: v, n: m } = readVarint(data, pos);
          pos += m;
          errorCount = Number(v);
        } else if (fn === 6 && wt === 2) {
          const { slice, nextPos } = readLengthDelimited(data, pos);
          pos = nextPos;
          counterMetricEntries.push(slice);
        } else if (fn === 7 && wt === 2) {
          const { slice, nextPos } = readLengthDelimited(data, pos);
          pos = nextPos;
          latencyTotalsEntries.push(slice);
        } else if (fn === 8 && wt === 2) {
          const { slice, nextPos } = readLengthDelimited(data, pos);
          pos = nextPos;
          latencyMaxEntries.push(slice);
        } else if (fn === 9 && wt === 2) {
          const { slice, nextPos } = readLengthDelimited(data, pos);
          pos = nextPos;
          latencySamplesEntries.push(slice);
        } else {
          pos = skipField(data, pos, wt);
        }
      }
    });
    return {
      actor_counts: decodeUint64Map(actorCountEntries),
      supervisor_count: supervisorCount,
      uptime_seconds: uptimeSeconds,
      message_count: messageCount,
      error_count: errorCount,
      counter_metrics: decodeUint64Map(counterMetricEntries),
      latency_totals_ms: decodeUint64Map(latencyTotalsEntries),
      latency_max_ms: decodeUint64Map(latencyMaxEntries),
      latency_samples: decodeUint64Map(latencySamplesEntries)
    };
  }
  var APPLICATION_STATUS_NAMES = [
    "APPLICATION_STATUS_UNSPECIFIED",
    "APPLICATION_STATUS_LOADING",
    "APPLICATION_STATUS_STARTING",
    "APPLICATION_STATUS_RUNNING",
    "APPLICATION_STATUS_STOPPING",
    "APPLICATION_STATUS_STOPPED",
    "APPLICATION_STATUS_FAILED"
  ];
  function applicationStatusName(value) {
    return APPLICATION_STATUS_NAMES[value] ?? `APPLICATION_STATUS_${value}`;
  }
  function decodeApplicationInfo(data) {
    const result = {
      application_id: "",
      name: "",
      tenant_id: "",
      version: "",
      status: applicationStatusName(0),
      namespace: "",
      metrics: null
    };
    let pos = 0;
    keepPrefixOnTruncation(() => {
      while (pos < data.length) {
        const { value: tag, n: tn } = readVarint(data, pos);
        pos += tn;
        const fn = Number(tag >> 3n);
        const wt = Number(tag & 7n);
        if (fn === 1 && wt === 2) {
          const { value, nextPos } = readString(data, pos);
          pos = nextPos;
          result.application_id = value;
        } else if (fn === 2 && wt === 2) {
          const { value, nextPos } = readString(data, pos);
          pos = nextPos;
          result.name = value;
        } else if (fn === 3 && wt === 2) {
          const { value, nextPos } = readString(data, pos);
          pos = nextPos;
          result.tenant_id = value;
        } else if (fn === 4 && wt === 2) {
          const { value, nextPos } = readString(data, pos);
          pos = nextPos;
          result.version = value;
        } else if (fn === 5 && wt === 0) {
          const { value, nextPos } = readUint32(data, pos);
          pos = nextPos;
          result.status = applicationStatusName(value);
        } else if (fn === 8 && wt === 2) {
          const { value, nextPos } = readString(data, pos);
          pos = nextPos;
          result.namespace = value;
        } else if (fn === 7 && wt === 2) {
          const { slice, nextPos } = readLengthDelimited(data, pos);
          pos = nextPos;
          result.metrics = decodeApplicationMetrics(slice);
        } else {
          pos = skipField(data, pos, wt);
        }
      }
    });
    return result;
  }
  function decodeGetApplicationStatusResponse(data) {
    const result = {
      application: null,
      node_id: "",
      node_address: "",
      error: null
    };
    let pos = 0;
    keepPrefixOnTruncation(() => {
      while (pos < data.length) {
        const { value: tag, n: tn } = readVarint(data, pos);
        pos += tn;
        const fn = Number(tag >> 3n);
        const wt = Number(tag & 7n);
        if (fn === 2 && wt === 2) {
          const { slice, nextPos } = readLengthDelimited(data, pos);
          pos = nextPos;
          result.application = decodeApplicationInfo(slice);
        } else if (fn === 4 && wt === 2) {
          const { value, nextPos } = readString(data, pos);
          pos = nextPos;
          result.error = value;
        } else if (fn === 5 && wt === 2) {
          const { value, nextPos } = readString(data, pos);
          pos = nextPos;
          result.node_id = value;
        } else if (fn === 6 && wt === 2) {
          const { value, nextPos } = readString(data, pos);
          pos = nextPos;
          result.node_address = value;
        } else {
          pos = skipField(data, pos, wt);
        }
      }
    });
    return result;
  }
  function appendUint64(buf, fieldNum, v) {
    if (v === 0)
      return buf;
    const tag = fieldNum << 3 | 0;
    let b = appendVarint(buf, tag);
    b = appendVarint(b, v);
    return b;
  }
  function encodeUint64MapEntry(key, value) {
    let entry = new Uint8Array(0);
    entry = appendString(entry, 1, key);
    entry = appendUint64(entry, 2, value);
    return entry;
  }
  function encodeBulkUpdateShardGroupRequest(req) {
    let buf = new Uint8Array(0);
    buf = appendString(buf, 1, req.request_id ?? "");
    buf = appendString(buf, 2, req.group_id ?? "");
    const rawUpdates = req.updates;
    let items;
    if (Array.isArray(rawUpdates)) {
      items = rawUpdates;
    } else if (rawUpdates && typeof rawUpdates === "object") {
      items = Object.entries(rawUpdates).map(([k, v]) => ({
        key: k,
        payload: v
      }));
    } else {
      items = [];
    }
    for (const entry of items) {
      const partitionKey = String(entry.key ?? "");
      const payload = entry.payload && typeof entry.payload === "object" ? entry.payload : {};
      const msgBytes = encodeMessage(payload);
      let mapEntry = new Uint8Array(0);
      mapEntry = appendString(mapEntry, 1, partitionKey);
      mapEntry = appendLengthDelimited(mapEntry, 2, msgBytes);
      buf = appendLengthDelimited(buf, 3, mapEntry);
    }
    const consistencyLevel = Number(req.consistency_level ?? 0) >>> 0;
    if (consistencyLevel !== 0)
      buf = appendUint32(buf, 4, consistencyLevel);
    const timeoutMs = Number(req.timeout_ms ?? 5e3);
    if (timeoutMs > 0) {
      const durBytes = encodeDurationMs(timeoutMs);
      if (durBytes.length > 0)
        buf = appendLengthDelimited(buf, 5, durBytes);
    }
    const waitForResponses = req.wait_for_responses !== false;
    if (waitForResponses) {
      buf = appendUint32(buf, 6, 1);
    }
    return buf;
  }
  function decodeBulkUpdateShardGroupResponse(data) {
    const result = {
      request_id: "",
      updates_sent: 0,
      updates_succeeded: 0,
      updates_failed: 0,
      shard_stats: [],
      errors: []
    };
    if (!data || data.length === 0)
      return result;
    let pos = 0;
    while (pos < data.length) {
      const { value: tagVal, n: tagN } = readVarint(data, pos);
      pos += tagN;
      const fieldNum = Number(tagVal >> BigInt(3));
      const wireType = Number(tagVal & BigInt(7));
      if (fieldNum === 1 && wireType === 2) {
        const { value, nextPos } = readString(data, pos);
        result.request_id = value;
        pos = nextPos;
      } else if (fieldNum === 2 && wireType === 0) {
        const { value, nextPos } = readUint32(data, pos);
        result.updates_sent = value;
        pos = nextPos;
      } else if (fieldNum === 3 && wireType === 0) {
        const { value, nextPos } = readUint32(data, pos);
        result.updates_succeeded = value;
        pos = nextPos;
      } else if (fieldNum === 4 && wireType === 0) {
        const { value, nextPos } = readUint32(data, pos);
        result.updates_failed = value;
        pos = nextPos;
      } else if (fieldNum === 5 && wireType === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        result.shard_stats.push(decodeShardUpdateStats(slice));
        pos = nextPos;
      } else if (fieldNum === 6 && wireType === 2) {
        const { value, nextPos } = readString(data, pos);
        result.errors.push(value);
        pos = nextPos;
      } else {
        pos = skipField(data, pos, wireType);
      }
    }
    return result;
  }
  function decodeShardUpdateStats(data) {
    const result = {
      shard_id: 0,
      shard_actor_id: "",
      updates_sent: 0,
      updates_succeeded: 0,
      updates_failed: 0
    };
    if (!data || data.length === 0)
      return result;
    let pos = 0;
    while (pos < data.length) {
      const { value: tagVal, n: tagN } = readVarint(data, pos);
      pos += tagN;
      const fieldNum = Number(tagVal >> BigInt(3));
      const wireType = Number(tagVal & BigInt(7));
      if (fieldNum === 1 && wireType === 0) {
        const { value, nextPos } = readUint32(data, pos);
        result.shard_id = value;
        pos = nextPos;
      } else if (fieldNum === 2 && wireType === 2) {
        const { value, nextPos } = readString(data, pos);
        result.shard_actor_id = value;
        pos = nextPos;
      } else if (fieldNum === 3 && wireType === 0) {
        const { value, nextPos } = readUint32(data, pos);
        result.updates_sent = value;
        pos = nextPos;
      } else if (fieldNum === 4 && wireType === 0) {
        const { value, nextPos } = readUint32(data, pos);
        result.updates_succeeded = value;
        pos = nextPos;
      } else if (fieldNum === 5 && wireType === 0) {
        const { value, nextPos } = readUint32(data, pos);
        result.updates_failed = value;
        pos = nextPos;
      } else {
        pos = skipField(data, pos, wireType);
      }
    }
    return result;
  }
  function collectiveReductionEnum(s) {
    switch ((s ?? "").toLowerCase()) {
      case "sum":
        return 1;
      case "min":
        return 2;
      case "max":
        return 3;
      case "product":
        return 4;
      case "concat":
        return 5;
      case "bool_and":
        return 6;
      case "bool_or":
        return 7;
      default:
        return 0;
    }
  }
  function encodeBroadcastShardGroupRequest(req) {
    let buf = new Uint8Array(0);
    buf = appendString(buf, 1, ulid());
    buf = appendString(buf, 2, req.group_id ?? "");
    const message = req.message;
    if (message && typeof message === "object") {
      buf = appendLengthDelimited(buf, 3, encodeMessage(message));
    }
    const timeoutMs = Number(req.timeout_ms ?? 3e4);
    if (timeoutMs > 0) {
      const durBytes = encodeDurationMs(timeoutMs);
      if (durBytes.length > 0)
        buf = appendLengthDelimited(buf, 4, durBytes);
    }
    const minAcks = Number(req.min_acks ?? 0) >>> 0;
    if (minAcks > 0)
      buf = appendUint32(buf, 5, minAcks);
    return buf;
  }
  function encodeReduceShardGroupRequest(req) {
    let buf = new Uint8Array(0);
    buf = appendString(buf, 1, ulid());
    buf = appendString(buf, 2, req.group_id ?? "");
    const mapFn = req.map_function;
    if (mapFn && typeof mapFn === "object") {
      buf = appendLengthDelimited(buf, 3, encodeMessage(mapFn));
    }
    const timeoutMs = Number(req.timeout_ms ?? 3e4);
    if (timeoutMs > 0) {
      const durBytes = encodeDurationMs(timeoutMs);
      if (durBytes.length > 0)
        buf = appendLengthDelimited(buf, 4, durBytes);
    }
    const minResponses = Number(req.min_responses ?? 0) >>> 0;
    if (minResponses > 0)
      buf = appendUint32(buf, 5, minResponses);
    const reduction = collectiveReductionEnum(req.reduction);
    if (reduction !== 0)
      buf = appendUint32(buf, 6, reduction);
    const target = req.target;
    if (target) {
      let targetField = new Uint8Array(0);
      targetField = appendString(targetField, 1, target);
      buf = appendLengthDelimited(buf, 7, targetField);
    }
    return buf;
  }
  function encodeAllReduceShardGroupRequest(req) {
    return encodeReduceShardGroupRequest(req);
  }
  function encodeBarrierShardGroupRequest(req) {
    let buf = new Uint8Array(0);
    buf = appendString(buf, 1, ulid());
    buf = appendString(buf, 2, req.group_id ?? "");
    buf = appendString(buf, 3, req.barrier_id ?? "");
    const round = Number(req.round ?? 0);
    if (round > 0) {
      buf = appendVarint(buf, 4 << 3 | 0);
      buf = appendVarint(buf, round);
    }
    const timeoutMs = Number(req.timeout_ms ?? 3e4);
    if (timeoutMs > 0) {
      const durBytes = encodeDurationMs(timeoutMs);
      if (durBytes.length > 0)
        buf = appendLengthDelimited(buf, 5, durBytes);
    }
    const minAcks = Number(req.min_acks ?? 0) >>> 0;
    if (minAcks > 0)
      buf = appendUint32(buf, 6, minAcks);
    return buf;
  }
  function encodeMapShardGroupRequest(req) {
    let buf = new Uint8Array(0);
    buf = appendString(buf, 1, ulid());
    buf = appendString(buf, 2, req.group_id ?? "");
    const mapFn = req.map_function;
    if (mapFn && typeof mapFn === "object") {
      buf = appendLengthDelimited(buf, 3, encodeMessage(mapFn));
    }
    const timeoutMs = Number(req.timeout_ms ?? 3e4);
    if (timeoutMs > 0) {
      const durBytes = encodeDurationMs(timeoutMs);
      if (durBytes.length > 0)
        buf = appendLengthDelimited(buf, 4, durBytes);
    }
    const minResponses = Number(req.min_responses ?? 0) >>> 0;
    if (minResponses > 0)
      buf = appendUint32(buf, 5, minResponses);
    return buf;
  }
  function decodeBroadcastShardGroupResponse(data) {
    return decodeBroadcastLikeResponse(data);
  }
  function decodeReduceShardGroupResponse(data) {
    const shardResponses = [];
    let result = {};
    let pos = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 2 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        result = decodeMessagePayload(slice);
      } else if (fn === 3 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        shardResponses.push(decodeShardQueryResponse(slice));
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return { result, shard_responses: shardResponses };
  }
  function decodeAllReduceShardGroupResponse(data) {
    return decodeReduceShardGroupResponse(data);
  }
  function decodeBarrierShardGroupResponse(data) {
    const out = decodeBroadcastLikeResponse(data);
    let round = 0;
    let arrivedShards = 0;
    const missingShardIds = [];
    let pos = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if ((fn === 4 || fn === 5) && wt === 0) {
        const { value, n } = readVarint(data, pos);
        pos += n;
        if (fn === 4)
          round = Number(value);
        else
          arrivedShards = Number(value);
      } else if (fn === 6 && wt === 2) {
        const { value, nextPos } = readString(data, pos);
        pos = nextPos;
        missingShardIds.push(value);
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return { ...out, round, arrived_shards: arrivedShards, missing_shard_ids: missingShardIds };
  }
  function decodeMapShardGroupResponse(data) {
    const shardResults = [];
    let pos = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (fn === 2 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        shardResults.push(decodeShardQueryResponse(slice));
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return { shard_results: shardResults };
  }
  function encodeApplicationMetrics(metrics) {
    let buf = new Uint8Array(0);
    const counterMetrics = metrics.counter_metrics;
    if (counterMetrics && typeof counterMetrics === "object") {
      for (const [key, value] of Object.entries(counterMetrics)) {
        const entry = encodeUint64MapEntry(key, Number(value));
        buf = appendLengthDelimited(buf, 6, entry);
      }
    }
    const latencyTotals = metrics.latency_totals_ms;
    if (latencyTotals && typeof latencyTotals === "object") {
      for (const [key, value] of Object.entries(latencyTotals)) {
        const entry = encodeUint64MapEntry(key, Number(value));
        buf = appendLengthDelimited(buf, 7, entry);
      }
    }
    const latencyMax = metrics.latency_max_ms;
    if (latencyMax && typeof latencyMax === "object") {
      for (const [key, value] of Object.entries(latencyMax)) {
        const entry = encodeUint64MapEntry(key, Number(value));
        buf = appendLengthDelimited(buf, 8, entry);
      }
    }
    const latencySamples = metrics.latency_samples;
    if (latencySamples && typeof latencySamples === "object") {
      for (const [key, value] of Object.entries(latencySamples)) {
        const entry = encodeUint64MapEntry(key, Number(value));
        buf = appendLengthDelimited(buf, 9, entry);
      }
    }
    return buf;
  }

  // node_modules/@plexspaces/sdk/dist/wire/registry-proto-wire.js
  var enc2 = new TextEncoder();
  var dec = new TextDecoder();
  function appendStringField(buf, fieldNum, s) {
    if (!s)
      return buf;
    const encoded = enc2.encode(s);
    const bytes2 = new Uint8Array(encoded.length);
    bytes2.set(encoded);
    const tag = fieldNum << 3 | 2;
    let b = appendVarint(buf, tag);
    b = appendVarint(b, bytes2.length);
    return concatBytes(b, bytes2);
  }
  function appendVarintField(buf, fieldNum, v) {
    const tag = fieldNum << 3;
    let b = appendVarint(buf, tag);
    return appendVarint(b, v);
  }
  function objectTypeToString(n) {
    switch (n) {
      case 1:
        return "actor";
      case 2:
        return "tuplespace";
      case 3:
        return "service";
      case 4:
        return "vm";
      case 5:
        return "application";
      case 6:
        return "workflow";
      case 7:
        return "node";
      case 8:
        return "process_group";
      default:
        return "";
    }
  }
  function objectTypeFromString(s) {
    switch (s) {
      case "actor":
      case "OBJECT_TYPE_ACTOR":
        return 1;
      case "tuplespace":
      case "OBJECT_TYPE_TUPLESPACE":
        return 2;
      case "service":
      case "OBJECT_TYPE_SERVICE":
        return 3;
      case "vm":
      case "OBJECT_TYPE_VM":
        return 4;
      case "application":
      case "OBJECT_TYPE_APPLICATION":
        return 5;
      case "workflow":
      case "OBJECT_TYPE_WORKFLOW":
        return 6;
      case "node":
      case "OBJECT_TYPE_NODE":
        return 7;
      case "process_group":
      case "OBJECT_TYPE_PROCESS_GROUP":
        return 8;
      default:
        throw new Error(s ? `registry: unknown object_type "${s}"` : "registry: object_type is required");
    }
  }
  function healthStatusToString(n) {
    switch (n) {
      case 0:
        return "unknown";
      case 1:
        return "healthy";
      case 2:
        return "degraded";
      case 3:
        return "dead";
      case 4:
        return "starting";
      case 5:
        return "stopping";
      default:
        return "";
    }
  }
  function requireObjectType(n) {
    if (n === 0)
      throw new Error("registry: object_type is required");
    if (!Number.isInteger(n) || n < 1 || n > 8)
      throw new Error(`registry: unknown object_type ${n}`);
    return n;
  }
  function healthStatusFromString(s) {
    switch (s) {
      case "unknown":
      case "HEALTH_STATUS_UNKNOWN":
        return 0;
      case "healthy":
      case "HEALTH_STATUS_HEALTHY":
        return 1;
      case "degraded":
      case "HEALTH_STATUS_DEGRADED":
        return 2;
      case "dead":
      case "HEALTH_STATUS_DEAD":
        return 3;
      case "starting":
      case "HEALTH_STATUS_STARTING":
        return 4;
      case "stopping":
      case "HEALTH_STATUS_STOPPING":
        return 5;
      default:
        throw new Error(`registry: unknown health_status "${s}"`);
    }
  }
  function encodeObjectRegistration(reg) {
    let b = new Uint8Array(0);
    b = appendStringField(b, 1, reg.objectId);
    b = appendVarintField(b, 3, objectTypeFromString(reg.objectType));
    if (reg.tenantId)
      b = appendStringField(b, 5, reg.tenantId);
    if (reg.namespace)
      b = appendStringField(b, 6, reg.namespace);
    if (reg.grpcAddress)
      b = appendStringField(b, 8, reg.grpcAddress);
    if (reg.objectCategory)
      b = appendStringField(b, 9, reg.objectCategory);
    for (const cap of reg.capabilities ?? [])
      b = appendStringField(b, 10, cap);
    for (const lbl of reg.labels ?? [])
      b = appendStringField(b, 13, lbl);
    if (reg.alias)
      b = appendStringField(b, 18, reg.alias);
    return b;
  }
  function encodeRegisterRequest(reg) {
    const inner = encodeObjectRegistration(reg);
    return appendLengthDelimited(new Uint8Array(0), 2, inner);
  }
  function encodeUnregisterRequest(objectId, objectType, tenantId, namespace) {
    requireObjectType(objectType);
    let b = new Uint8Array(0);
    b = appendStringField(b, 2, objectId);
    b = appendVarintField(b, 3, objectType);
    if (tenantId)
      b = appendStringField(b, 4, tenantId);
    if (namespace)
      b = appendStringField(b, 5, namespace);
    return b;
  }
  function encodeLookupRequest(objectId, objectType, tenantId, namespace, alias) {
    if (!alias || objectType !== 0)
      requireObjectType(objectType);
    let b = new Uint8Array(0);
    if (objectId)
      b = appendStringField(b, 2, objectId);
    if (objectType !== 0)
      b = appendVarintField(b, 3, objectType);
    if (tenantId)
      b = appendStringField(b, 4, tenantId);
    if (namespace)
      b = appendStringField(b, 5, namespace);
    if (alias)
      b = appendStringField(b, 6, alias);
    return b;
  }
  function encodeDiscoverRequest(opts) {
    const statuses = (opts.healthStatuses ?? []).map(healthStatusFromString);
    const single = opts.healthStatus ? healthStatusFromString(opts.healthStatus) : 0;
    if (opts.healthStatus && single === 0)
      statuses.push(0);
    let b = new Uint8Array(0);
    if (opts.objectType)
      b = appendVarintField(b, 2, requireObjectType(opts.objectType));
    if (opts.objectCategory)
      b = appendStringField(b, 3, opts.objectCategory);
    if (opts.tenantId)
      b = appendStringField(b, 5, opts.tenantId);
    if (opts.namespace)
      b = appendStringField(b, 6, opts.namespace);
    for (const cap of opts.capabilities ?? [])
      b = appendStringField(b, 7, cap);
    for (const lbl of opts.labels ?? [])
      b = appendStringField(b, 8, lbl);
    if (single !== 0)
      b = appendVarintField(b, 9, single);
    if (opts.pageSize && opts.pageSize > 0)
      b = appendVarintField(b, 11, opts.pageSize);
    if (opts.pageToken)
      b = appendStringField(b, 12, opts.pageToken);
    if (statuses.length > 0) {
      let packed = new Uint8Array(0);
      for (const s of statuses)
        packed = appendVarint(packed, s);
      b = appendLengthDelimited(b, 15, packed);
    }
    return b;
  }
  function collectDiscoverPages(fetchPage, options, maxPages) {
    if (options.pageToken)
      throw new Error("registry: discoverAll manages pageToken itself");
    const all = [];
    let pageToken = "";
    for (let i = 0; i < maxPages; i++) {
      const page = fetchPage({ ...options, pageToken });
      all.push(...page.registrations);
      if (!page.nextPageToken) {
        if (page.hasMore)
          throw new Error("registry: has_more set without a next_page_token");
        return all;
      }
      pageToken = page.nextPageToken;
    }
    throw new Error(`registry: discoverAll exceeded ${maxPages} pages; narrow the filters`);
  }
  function encodeHeartbeatRequest(objectId, objectType, tenantId, namespace) {
    requireObjectType(objectType);
    let b = new Uint8Array(0);
    b = appendStringField(b, 2, objectId);
    b = appendVarintField(b, 3, objectType);
    if (tenantId)
      b = appendStringField(b, 4, tenantId);
    if (namespace)
      b = appendStringField(b, 5, namespace);
    return b;
  }
  function decodeTimestampMs(data) {
    let seconds = 0n;
    let nanos = 0n;
    let pos = 0;
    while (pos < data.length) {
      const { value: tagVal, n } = readVarint(data, pos);
      pos += n;
      const fn_ = Number(tagVal >> 3n);
      const wt = Number(tagVal & 7n);
      if (wt === 0) {
        const { value: v, n: m } = readVarint(data, pos);
        pos += m;
        if (fn_ === 1)
          seconds = BigInt.asIntN(64, v);
        else if (fn_ === 2)
          nanos = BigInt.asIntN(32, v);
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return Number(seconds * 1000n + nanos / 1000000n);
  }
  function decodeObjectRegistration(data) {
    const reg = { objectId: "", objectType: "" };
    let pos = 0;
    while (pos < data.length) {
      const { value: tagVal, n } = readVarint(data, pos);
      pos += n;
      const fn_ = Number(tagVal >> 3n);
      const wt = Number(tagVal & 7n);
      if (wt === 2) {
        const { slice: chunk, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        const str2 = dec.decode(chunk);
        switch (fn_) {
          case 1:
            reg.objectId = str2;
            break;
          case 5:
            reg.tenantId = str2;
            break;
          case 6:
            reg.namespace = str2;
            break;
          case 8:
            reg.grpcAddress = str2;
            break;
          case 9:
            reg.objectCategory = str2;
            break;
          case 10:
            (reg.capabilities ?? (reg.capabilities = [])).push(str2);
            break;
          case 13:
            (reg.labels ?? (reg.labels = [])).push(str2);
            break;
          case 15:
            reg.lastHeartbeatMs = decodeTimestampMs(chunk);
            break;
          case 16:
            reg.createdAtMs = decodeTimestampMs(chunk);
            break;
          case 17:
            reg.updatedAtMs = decodeTimestampMs(chunk);
            break;
          case 18:
            reg.alias = str2;
            break;
        }
      } else if (wt === 0) {
        const { value: v, n: m } = readVarint(data, pos);
        pos += m;
        if (fn_ === 3)
          reg.objectType = objectTypeToString(Number(v));
        else if (fn_ === 12)
          reg.healthStatus = healthStatusToString(Number(v));
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return reg;
  }
  function decodeLookupResponse(data) {
    let pos = 0;
    let regBytes = null;
    let found = false;
    while (pos < data.length) {
      const { value: tagVal, n } = readVarint(data, pos);
      pos += n;
      const fn_ = Number(tagVal >> 3n);
      const wt = Number(tagVal & 7n);
      if (fn_ === 2 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        regBytes = slice;
        pos = nextPos;
      } else if (fn_ === 3 && wt === 0) {
        const { value: v, n: m } = readVarint(data, pos);
        pos += m;
        found = v !== 0n;
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    if (!found || !regBytes)
      return null;
    return decodeObjectRegistration(regBytes);
  }
  function decodeDiscoverResponse(data) {
    const page = { registrations: [], nextPageToken: "", hasMore: false, totalCount: 0 };
    let pos = 0;
    while (pos < data.length) {
      const { value: tagVal, n } = readVarint(data, pos);
      pos += n;
      const fn_ = Number(tagVal >> 3n);
      const wt = Number(tagVal & 7n);
      if (fn_ === 2 && wt === 2) {
        const { slice: regBytes, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        page.registrations.push(decodeObjectRegistration(regBytes));
      } else if (fn_ === 3 && wt === 0) {
        const { value: v, n: m } = readVarint(data, pos);
        pos += m;
        page.totalCount = Number(v);
      } else if (fn_ === 4 && wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        page.nextPageToken = dec.decode(slice);
      } else if (fn_ === 5 && wt === 0) {
        const { value: v, n: m } = readVarint(data, pos);
        pos += m;
        page.hasMore = v !== 0n;
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return page;
  }

  // node_modules/@plexspaces/sdk/dist/process_groups.js
  function firstGroupMember(members) {
    return members.length > 0 ? members[0] : null;
  }
  function firstGroupMemberOrThrow(group, members) {
    const first = firstGroupMember(members);
    if (first === null) {
      throw new Error(`no members in process group '${group}'`);
    }
    return first;
  }

  // wit-stub:plexspaces:actor/host-actor@0.1.0
  var send = () => void 0;
  var ask = () => void 0;
  var selfId = () => void 0;
  var spawn = () => void 0;
  var stop = () => void 0;
  var link = () => void 0;
  var unlink = () => void 0;
  var monitor = () => void 0;
  var demonitor = () => void 0;
  var sendAfter = () => void 0;
  var pgJoin = () => void 0;
  var pgLeave = () => void 0;
  var pgMembers = () => void 0;
  var pgBroadcast = () => void 0;

  // wit-stub:plexspaces:actor/host-kv@0.1.0
  var kvGet = () => void 0;
  var kvPut = () => void 0;
  var kvDelete = () => void 0;
  var kvList = () => void 0;
  var kvPutWithTtl = () => void 0;
  var kvGetTtl = () => void 0;
  var kvCas = () => void 0;
  var kvIncrement = () => void 0;
  var kvMultiGet = () => void 0;
  var kvMultiPut = () => void 0;
  var alarmSet = () => void 0;
  var alarmGet = () => void 0;
  var alarmDelete = () => void 0;

  // wit-stub:plexspaces:actor/host-ts@0.1.0
  var tsWrite = () => void 0;
  var tsRead = () => void 0;
  var tsTake = () => void 0;
  var tsReadAll = () => void 0;

  // wit-stub:plexspaces:actor/host-locks@0.1.0
  var lockAcquire = () => void 0;
  var lockRelease = () => void 0;
  var lockRenew = () => void 0;

  // wit-stub:plexspaces:actor/host-blob@0.1.0
  var blobUpload = () => void 0;
  var blobDownload = () => void 0;
  var blobDelete = () => void 0;
  var blobList = () => void 0;

  // wit-stub:plexspaces:actor/host-pool@0.1.0
  var poolCheckout = () => void 0;
  var poolCheckin = () => void 0;
  var poolGetMetrics = () => void 0;

  // wit-stub:plexspaces:actor/host-shard@0.1.0
  var createShardGroup = () => void 0;
  var bulkUpdateShardGroup = () => void 0;
  var mapShardGroup = () => void 0;
  var broadcastShardGroup = () => void 0;
  var reduceShardGroup = () => void 0;
  var allReduceShardGroup = () => void 0;
  var barrierShardGroup = () => void 0;
  var scatterGather = () => void 0;
  var spawnActors = () => void 0;
  var applicationMetricsAdd = () => void 0;
  var applicationGetMetrics = () => void 0;
  var applicationGetStatus = () => void 0;

  // wit-stub:plexspaces:actor/host-http@0.1.0
  var httpFetch = () => void 0;

  // wit-stub:plexspaces:actor/host-durability@0.1.0
  var host_durability_0_1_exports = {};
  __export(host_durability_0_1_exports, {
    isReplaying: () => isReplaying,
    journalAppend: () => journalAppend,
    journalAppendBatch: () => journalAppendBatch,
    journalCompact: () => journalCompact,
    journalLastSequence: () => journalLastSequence,
    journalRead: () => journalRead,
    markChanged: () => markChanged,
    sideEffectLookup: () => sideEffectLookup,
    sideEffectRecord: () => sideEffectRecord,
    sideEffectRecordFailure: () => sideEffectRecordFailure
  });
  var journalAppend = () => void 0;
  var journalAppendBatch = () => void 0;
  var journalRead = () => void 0;
  var journalLastSequence = () => void 0;
  var journalCompact = () => void 0;
  var isReplaying = () => void 0;
  var sideEffectLookup = () => void 0;
  var sideEffectRecord = () => void 0;
  var sideEffectRecordFailure = () => void 0;
  var markChanged = () => void 0;

  // node_modules/@plexspaces/sdk/dist/wire/journal-proto-wire.js
  var text = new TextDecoder("utf-8", { fatal: false });
  function safeSequence(v) {
    if (v > BigInt(Number.MAX_SAFE_INTEGER)) {
      throw new WireFormatError("sequence exceeds the safe integer range");
    }
    return Number(v);
  }
  function readTag(data, pos) {
    const { value, n } = readVarint(data, pos);
    return { field: Number(value >> 3n), wireType: Number(value & 7n), next: pos + n };
  }
  function decodeTimestamp(data) {
    let seconds = 0n;
    let nanos = 0n;
    let pos = 0;
    while (pos < data.length) {
      const { field, wireType, next } = readTag(data, pos);
      pos = next;
      if (wireType === 0 && (field === 1 || field === 2)) {
        const { value, n } = readVarint(data, pos);
        pos += n;
        if (field === 1)
          seconds = BigInt.asIntN(64, value);
        else
          nanos = BigInt.asIntN(32, value);
      } else {
        pos = skipField(data, pos, wireType);
      }
    }
    return new Date(Number(seconds) * 1e3 + Number(nanos) / 1e6);
  }
  function decodeMetadataEntry(data) {
    let key = "";
    let val = "";
    let pos = 0;
    while (pos < data.length) {
      const { field, wireType, next } = readTag(data, pos);
      pos = next;
      if (wireType === 2 && (field === 1 || field === 2)) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        if (field === 1)
          key = text.decode(slice);
        else
          val = text.decode(slice);
      } else {
        pos = skipField(data, pos, wireType);
      }
    }
    return [key, val];
  }
  function decodeActorEvent(data) {
    const ev = {
      id: "",
      actorId: "",
      sequence: 0,
      eventType: "",
      eventData: new Uint8Array(0),
      timestamp: void 0,
      causedBy: "",
      metadata: {}
    };
    let pos = 0;
    while (pos < data.length) {
      const { field, wireType, next } = readTag(data, pos);
      pos = next;
      if (field === 3 && wireType === 0) {
        const { value, n } = readVarint(data, pos);
        pos += n;
        ev.sequence = safeSequence(value);
      } else if (wireType === 2 && field >= 1 && field <= 8) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        if (field === 1)
          ev.id = text.decode(slice);
        else if (field === 2)
          ev.actorId = text.decode(slice);
        else if (field === 4)
          ev.eventType = text.decode(slice);
        else if (field === 5)
          ev.eventData = slice;
        else if (field === 6)
          ev.timestamp = decodeTimestamp(slice);
        else if (field === 7)
          ev.causedBy = text.decode(slice);
        else if (field === 8) {
          const [k, v] = decodeMetadataEntry(slice);
          ev.metadata[k] = v;
        }
      } else {
        pos = skipField(data, pos, wireType);
      }
    }
    return ev;
  }
  function decodeJournalReadResponse(data) {
    const out = { events: [], nextSequence: 0 };
    let pos = 0;
    while (pos < data.length) {
      const { field, wireType, next } = readTag(data, pos);
      pos = next;
      if (field === 1 && wireType === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        out.events.push(decodeActorEvent(slice));
      } else if (field === 2 && wireType === 0) {
        const { value, n } = readVarint(data, pos);
        pos += n;
        out.nextSequence = safeSequence(value);
      } else {
        pos = skipField(data, pos, wireType);
      }
    }
    return out;
  }

  // node_modules/@plexspaces/sdk/dist/durability.js
  function hostError(e) {
    if (typeof e === "string")
      return new Error(e);
    const payload = e?.payload;
    if (typeof payload === "string")
      return new Error(payload);
    return e instanceof Error ? e : new Error(String(e));
  }
  function call(fn) {
    try {
      return fn();
    } catch (e) {
      throw hostError(e);
    }
  }
  var Durability = class {
    constructor(imports) {
      this.imports = imports;
    }
    /** Journal an event; returns its sequence (a no-op while replaying). */
    append(eventType, data) {
      return safeSequence(call(() => this.imports.journalAppend(eventType, data)));
    }
    /** Journal up to 100 events atomically; returns the last sequence. */
    appendBatch(events) {
      return safeSequence(call(() => this.imports.journalAppendBatch(events)));
    }
    /** Events with sequence >= fromSequence, at most `limit` (capped by the host). */
    read(fromSequence, limit) {
      return decodeJournalReadResponse(call(() => this.imports.journalRead(BigInt(fromSequence), limit)));
    }
    /** Sequence of the newest event, 0 when the log is empty. */
    lastSequence() {
      return safeSequence(call(() => this.imports.journalLastSequence()));
    }
    /** Delete events through `throughSequence` (the newest stays); returns how many went. */
    compact(throughSequence) {
      return safeSequence(call(() => this.imports.journalCompact(BigInt(throughSequence))));
    }
    /** True after a crash replay or while the instance is re-created (appends are suppressed). */
    isReplaying() {
      return this.imports.isReplaying();
    }
    /** The journaled outcome of effect `name`, or undefined when it must run and be recorded. */
    sideEffectLookup(name) {
      return call(() => this.imports.sideEffectLookup(name)) ?? void 0;
    }
    /** Journal the outcome of the effect the last lookup asked to run. */
    sideEffectRecord(name, outcome) {
      call(() => this.imports.sideEffectRecord(name, outcome));
    }
    /** Journal that the effect failed; a replay reports the same failure. */
    sideEffectRecordFailure(name, message) {
      call(() => this.imports.sideEffectRecordFailure(name, message));
    }
    /** Mark the message being handled as one that changed state (kept by `journal: "on_change"`). */
    markChanged() {
      this.imports.markChanged();
    }
    /**
     * Run `fn` at most once across replays: a journaled outcome or failure is returned or thrown
     * instead. A lookup error (including a replayed "side-effect-failed: ...") is thrown unrun.
     */
    runSideEffect(name, fn) {
      const journaled = this.sideEffectLookup(name);
      if (journaled !== void 0)
        return journaled;
      let outcome;
      try {
        outcome = fn();
      } catch (e) {
        this.sideEffectRecordFailure(name, e instanceof Error ? e.message : String(e));
        throw e;
      }
      this.sideEffectRecord(name, outcome);
      return outcome;
    }
  };

  // wit-stub:plexspaces:actor/host-tasks@0.1.0
  var host_tasks_0_1_exports = {};
  __export(host_tasks_0_1_exports, {
    taskCancel: () => taskCancel,
    taskGet: () => taskGet,
    taskSubmit: () => taskSubmit
  });
  var taskSubmit = () => void 0;
  var taskGet = () => void 0;
  var taskCancel = () => void 0;

  // node_modules/@plexspaces/sdk/dist/generated/proto/plexspaces/v1/tasks/tasks.js
  var TaskStatus;
  (function(TaskStatus2) {
    TaskStatus2[TaskStatus2["TASK_STATUS_UNSPECIFIED"] = 0] = "TASK_STATUS_UNSPECIFIED";
    TaskStatus2[TaskStatus2["TASK_STATUS_PENDING"] = 1] = "TASK_STATUS_PENDING";
    TaskStatus2[TaskStatus2["TASK_STATUS_RUNNING"] = 2] = "TASK_STATUS_RUNNING";
    TaskStatus2[TaskStatus2["TASK_STATUS_SUCCEEDED"] = 3] = "TASK_STATUS_SUCCEEDED";
    TaskStatus2[TaskStatus2["TASK_STATUS_FAILED"] = 4] = "TASK_STATUS_FAILED";
    TaskStatus2[TaskStatus2["TASK_STATUS_CANCELLED"] = 5] = "TASK_STATUS_CANCELLED";
    TaskStatus2[TaskStatus2["UNRECOGNIZED"] = -1] = "UNRECOGNIZED";
  })(TaskStatus || (TaskStatus = {}));
  var TaskServiceErrorCode;
  (function(TaskServiceErrorCode2) {
    TaskServiceErrorCode2[TaskServiceErrorCode2["TASK_SERVICE_ERROR_CODE_UNSPECIFIED"] = 0] = "TASK_SERVICE_ERROR_CODE_UNSPECIFIED";
    TaskServiceErrorCode2[TaskServiceErrorCode2["TASK_SERVICE_ERROR_CODE_NOT_FOUND"] = 1] = "TASK_SERVICE_ERROR_CODE_NOT_FOUND";
    TaskServiceErrorCode2[TaskServiceErrorCode2["TASK_SERVICE_ERROR_CODE_QUEUE_NOT_FOUND"] = 2] = "TASK_SERVICE_ERROR_CODE_QUEUE_NOT_FOUND";
    TaskServiceErrorCode2[TaskServiceErrorCode2["TASK_SERVICE_ERROR_CODE_QUEUE_FULL"] = 3] = "TASK_SERVICE_ERROR_CODE_QUEUE_FULL";
    TaskServiceErrorCode2[TaskServiceErrorCode2["TASK_SERVICE_ERROR_CODE_INVALID_SPEC"] = 4] = "TASK_SERVICE_ERROR_CODE_INVALID_SPEC";
    TaskServiceErrorCode2[TaskServiceErrorCode2["TASK_SERVICE_ERROR_CODE_ALREADY_FINISHED"] = 5] = "TASK_SERVICE_ERROR_CODE_ALREADY_FINISHED";
    TaskServiceErrorCode2[TaskServiceErrorCode2["TASK_SERVICE_ERROR_CODE_QUOTA_EXCEEDED"] = 6] = "TASK_SERVICE_ERROR_CODE_QUOTA_EXCEEDED";
    TaskServiceErrorCode2[TaskServiceErrorCode2["TASK_SERVICE_ERROR_CODE_STORE_UNAVAILABLE"] = 7] = "TASK_SERVICE_ERROR_CODE_STORE_UNAVAILABLE";
    TaskServiceErrorCode2[TaskServiceErrorCode2["TASK_SERVICE_ERROR_CODE_BACKEND"] = 8] = "TASK_SERVICE_ERROR_CODE_BACKEND";
    TaskServiceErrorCode2[TaskServiceErrorCode2["UNRECOGNIZED"] = -1] = "UNRECOGNIZED";
  })(TaskServiceErrorCode || (TaskServiceErrorCode = {}));

  // node_modules/@plexspaces/sdk/dist/wire/task-proto-wire.js
  var text2 = new TextDecoder("utf-8", { fatal: false });
  function readTag2(data, pos) {
    const { value, n } = readVarint(data, pos);
    return { field: Number(value >> 3n), wireType: Number(value & 7n), next: pos + n };
  }
  function decodeTimestamp2(data) {
    let seconds = 0n;
    let nanos = 0n;
    let pos = 0;
    while (pos < data.length) {
      const { field, wireType, next } = readTag2(data, pos);
      pos = next;
      if (wireType === 0 && (field === 1 || field === 2)) {
        const { value, n } = readVarint(data, pos);
        pos += n;
        if (field === 1)
          seconds = BigInt.asIntN(64, value);
        else
          nanos = BigInt.asIntN(32, value);
      } else {
        pos = skipField(data, pos, wireType);
      }
    }
    return new Date(Number(seconds) * 1e3 + Number(nanos) / 1e6);
  }
  function decodeResult(data) {
    const out = { success: false, payload: new Uint8Array(0), errorMessage: "" };
    let pos = 0;
    while (pos < data.length) {
      const { field, wireType, next } = readTag2(data, pos);
      pos = next;
      if (field === 1 && wireType === 0) {
        const { value, n } = readVarint(data, pos);
        pos += n;
        out.success = value !== 0n;
      } else if (wireType === 2 && (field === 2 || field === 3)) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        if (field === 2)
          out.payload = slice;
        else
          out.errorMessage = text2.decode(slice);
      } else {
        pos = skipField(data, pos, wireType);
      }
    }
    return out;
  }
  function decodeTaskRecord(data) {
    const out = {
      taskId: "",
      status: TaskStatus.TASK_STATUS_UNSPECIFIED,
      attempts: 0,
      tenantId: "",
      namespace: ""
    };
    let pos = 0;
    while (pos < data.length) {
      const { field, wireType, next } = readTag2(data, pos);
      pos = next;
      if ((field === 3 || field === 4) && wireType === 0) {
        const { value, n } = readVarint(data, pos);
        pos += n;
        if (field === 3)
          out.status = Number(BigInt.asIntN(32, value));
        else
          out.attempts = Number(BigInt.asUintN(32, value));
      } else if (wireType === 2 && field >= 1 && field <= 10) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        if (field === 1)
          out.taskId = text2.decode(slice);
        else if (field === 5)
          out.result = decodeResult(slice);
        else if (field === 6)
          out.tenantId = text2.decode(slice);
        else if (field === 7)
          out.namespace = text2.decode(slice);
        else if (field === 8)
          out.submittedAt = decodeTimestamp2(slice);
        else if (field === 9)
          out.startedAt = decodeTimestamp2(slice);
        else if (field === 10)
          out.finishedAt = decodeTimestamp2(slice);
      } else {
        pos = skipField(data, pos, wireType);
      }
    }
    return out;
  }

  // node_modules/@plexspaces/sdk/dist/tasks.js
  function hostError2(e) {
    if (typeof e === "string")
      return new Error(e);
    const payload = e?.payload;
    if (typeof payload === "string")
      return new Error(payload);
    return e instanceof Error ? e : new Error(String(e));
  }
  function call2(fn) {
    try {
      return fn();
    } catch (e) {
      throw hostError2(e);
    }
  }
  var Tasks = class {
    constructor(imports) {
      this.imports = imports;
    }
    /** Queue `method` with `payload` on `queue`; returns the task id. */
    submit(queue, method, payload, options = {}) {
      const delay = options.delayMs ?? 0;
      if (!Number.isSafeInteger(delay) || delay < 0) {
        throw new Error("delayMs must be a non-negative integer");
      }
      return call2(() => this.imports.taskSubmit(queue, method, payload, options.idempotencyKey ?? "", BigInt(delay)));
    }
    /** The task's record: status, attempts and, once finished, its result. */
    get(taskId) {
      return decodeTaskRecord(call2(() => this.imports.taskGet(taskId)));
    }
    /** Cancel a task that has not started; a running or finished one is an error. */
    cancel(taskId) {
      call2(() => this.imports.taskCancel(taskId));
    }
  };

  // wit-stub:plexspaces:actor/channels@0.1.0
  var channelSend = () => void 0;
  var channelSendWithOptions = () => void 0;
  var channelReceive = () => void 0;
  var channelPublish = () => void 0;
  var channelSubscribe = () => void 0;
  var channelUnsubscribe = () => void 0;
  var channelAck = () => void 0;
  var channelNack = () => void 0;
  var channelCreate = () => void 0;
  var channelDelete = () => void 0;
  var channelDepth = () => void 0;

  // wit-stub:plexspaces:actor/outbox@0.1.0
  var outboxDispatch = () => void 0;
  var outboxStatus = () => void 0;

  // wit-stub:plexspaces:actor/registry@0.1.0
  var register = () => void 0;
  var unregister = () => void 0;
  var lookup = () => void 0;
  var discover = () => void 0;
  var heartbeat = () => void 0;
  var lookupByAlias = () => void 0;

  // node_modules/@plexspaces/sdk/dist/host.js
  function safeCall(fn, ...args) {
    if (typeof fn === "function") {
      return fn(...args);
    }
    return "";
  }
  function hostPayloadToBytes(result) {
    if (result instanceof Uint8Array)
      return result;
    if (ArrayBuffer.isView(result)) {
      const v = result;
      return new Uint8Array(v.buffer, v.byteOffset, v.byteLength);
    }
    if (result instanceof ArrayBuffer) {
      return new Uint8Array(result);
    }
    if (typeof result === "string") {
      const out = new Uint8Array(result.length);
      for (let i = 0; i < result.length; i++)
        out[i] = result.charCodeAt(i) & 255;
      return out;
    }
    return new Uint8Array(0);
  }
  function hostErrorPrefixBytes(raw) {
    const prefix = "ERROR:";
    if (raw.length < prefix.length)
      return false;
    for (let i = 0; i < prefix.length; i++) {
      if (raw[i] !== prefix.charCodeAt(i))
        return false;
    }
    return true;
  }
  function bytesToBase64(bytes2) {
    const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let result = "";
    const len = bytes2.length;
    for (let i = 0; i < len; i += 3) {
      const b0 = bytes2[i];
      const b1 = i + 1 < len ? bytes2[i + 1] : 0;
      const b2 = i + 2 < len ? bytes2[i + 2] : 0;
      result += chars[b0 >> 2] + chars[(b0 & 3) << 4 | b1 >> 4] + (i + 1 < len ? chars[(b1 & 15) << 2 | b2 >> 6] : "=") + (i + 2 < len ? chars[b2 & 63] : "=");
    }
    return result;
  }
  function base64ToBytes(b64) {
    const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const clean = b64.replace(/=+$/, "");
    const len = clean.length;
    const bytes2 = new Uint8Array(Math.floor(len * 3 / 4));
    let pos = 0;
    for (let i = 0; i < len; i += 4) {
      const c0 = chars.indexOf(clean[i]);
      const c1 = chars.indexOf(clean[i + 1]);
      const c2 = i + 2 < len ? chars.indexOf(clean[i + 2]) : 0;
      const c3 = i + 3 < len ? chars.indexOf(clean[i + 3]) : 0;
      bytes2[pos++] = c0 << 2 | c1 >> 4;
      if (i + 2 < len)
        bytes2[pos++] = (c1 & 15) << 4 | c2 >> 2;
      if (i + 3 < len)
        bytes2[pos++] = (c2 & 3) << 6 | c3;
    }
    return bytes2.subarray(0, pos);
  }
  var TupleSpace = class {
    constructor(host2) {
      this.host = host2;
    }
    /**
     * Write a tuple. Values are encoded as plexspaces.tuplespace.v1 WriteRequest protobuf wire
     * (same as Go `TupleSpace.Write` / Rust simple_component_host).
     */
    write(tuple) {
      try {
        const wire = encodeWriteRequest(tuple);
        return this.host.tsWritePayload(wire);
      } catch (e) {
        return `ERROR: ${e instanceof Error ? e.message : String(e)}`;
      }
    }
    /** Take one matching tuple (destructive). */
    take(pattern) {
      try {
        const wire = encodeReadRequest(pattern, true, 1);
        const raw = this.host.tsTakePayload(wire);
        if (raw.length === 0 || hostErrorPrefixBytes(raw))
          return null;
        return decodeReadResponseFirstTuple(raw);
      } catch {
        return null;
      }
    }
    /** Read one matching tuple (non-destructive). */
    read(pattern) {
      try {
        const wire = encodeReadRequest(pattern, false, 1);
        const raw = this.host.tsReadPayload(wire);
        if (raw.length === 0 || hostErrorPrefixBytes(raw))
          return null;
        return decodeReadResponseFirstTuple(raw);
      } catch {
        return null;
      }
    }
    /** Read all matching tuples (non-destructive). */
    readAll(pattern) {
      try {
        const wire = encodeReadRequest(pattern, false, 1024);
        const raw = this.host.tsReadAllPayload(wire);
        if (raw.length === 0 || hostErrorPrefixBytes(raw))
          return [];
        return decodeReadResponseAllTuples(raw);
      } catch {
        return [];
      }
    }
  };
  var ProcessGroups = class {
    /** Join a named process group */
    join(group) {
      const result = safeCall(pgJoin, group);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /** Leave a named process group */
    leave(group) {
      const result = safeCall(pgLeave, group);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /** Get members of a process group */
    members(group) {
      const raw = safeCall(pgMembers, group);
      const result = decodeWitPayloadUtf8(raw);
      if (result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      try {
        return JSON.parse(result);
      } catch {
        return [];
      }
    }
    /** Broadcast to all group members. msgType is used for routing so payload can be data-only. */
    broadcast(group, msgType, payload) {
      const payloadBytes = encodeWitPayloadUtf8(payload !== void 0 ? JSON.stringify(payload) : "{}");
      const result = safeCall(pgBroadcast, group, msgType, payloadBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /** Return the first member of a process group, or null if empty. */
    first(group) {
      return firstGroupMember(this.members(group));
    }
    /** Return the first member of a process group, throwing if empty. */
    firstOrThrow(group) {
      return firstGroupMemberOrThrow(group, this.members(group));
    }
  };
  var DEFAULT_MAX_DISCOVER_PAGES = 100;
  var Registry = class {
    /**
     * Register an object in the registry.
     */
    register(reg) {
      const reqBytes = encodeRegisterRequest(reg);
      const result = safeCall(register, reqBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /**
     * Unregister an object from the registry.
     */
    unregister(objectId, objectType, tenantId, namespace) {
      const reqBytes = encodeUnregisterRequest(objectId, objectType, tenantId, namespace);
      const result = safeCall(unregister, reqBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /**
     * Look up an object by ID. Returns null if not found, throws on storage errors.
     */
    lookup(objectId, objectType, tenantId, namespace) {
      const reqBytes = encodeLookupRequest(objectId, objectType, tenantId, namespace);
      const raw = safeCall(lookup, reqBytes);
      if (typeof raw === "string" && raw.startsWith("ERROR:")) {
        throw new Error(raw);
      }
      if (!raw)
        return null;
      const bytes2 = raw instanceof Uint8Array ? raw : new Uint8Array(0);
      if (bytes2.length === 0)
        return null;
      return decodeLookupResponse(bytes2);
    }
    /**
     * Look up an object by alias (Orleans grain directory pattern).
     * Alias format: "{actor_type}:{name}:{namespace}:{tenant_id}"
     * Returns null if not found, throws on storage errors.
     */
    lookupByAlias(alias) {
      const raw = safeCall(lookupByAlias, alias);
      if (typeof raw === "string" && raw.startsWith("ERROR:")) {
        throw new Error(raw);
      }
      if (!raw)
        return null;
      const bytes2 = raw instanceof Uint8Array ? raw : new Uint8Array(0);
      if (bytes2.length === 0)
        return null;
      return decodeLookupResponse(bytes2);
    }
    /**
     * Discover one page of objects with optional filtering. The host caps a page (100 by
     * default, 1000 at most), so a page with `hasMore` set is incomplete: pass its
     * `nextPageToken` as `pageToken` for the next page, or use `discoverAll`.
     */
    discover(options = {}) {
      const reqBytes = encodeDiscoverRequest(options);
      const raw = safeCall(discover, reqBytes);
      if (typeof raw === "string" && raw.startsWith("ERROR:")) {
        throw new Error(raw);
      }
      const bytes2 = raw instanceof Uint8Array ? raw : new Uint8Array(0);
      return decodeDiscoverResponse(bytes2);
    }
    /**
     * Collect every match by following `nextPageToken` until the host reports none.
     * `options.pageSize` is the size of each page and `options.pageToken` must be unset.
     * Throws rather than return a truncated list when more than `maxPages` pages remain,
     * which bounds a runaway or looping host.
     */
    discoverAll(options = {}, maxPages = DEFAULT_MAX_DISCOVER_PAGES) {
      return collectDiscoverPages((o) => this.discover(o), options, maxPages);
    }
    /**
     * Update the heartbeat for a registered object.
     */
    heartbeat(objectId, objectType, tenantId, namespace) {
      const reqBytes = encodeHeartbeatRequest(objectId, objectType, tenantId, namespace);
      const result = safeCall(heartbeat, reqBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
  };
  var KVStore = class {
    get(key) {
      if (typeof kvGet !== "function")
        return null;
      try {
        const v = decodeWitPayloadUtf8(kvGet(key));
        return v || null;
      } catch {
        return null;
      }
    }
    put(key, value) {
      if (typeof kvPut !== "function")
        return;
      try {
        kvPut(key, encodeWitPayloadUtf8(value));
      } catch {
      }
    }
    delete(key) {
      if (typeof kvDelete !== "function")
        return;
      try {
        kvDelete(key);
      } catch {
      }
    }
    list(prefix) {
      if (typeof kvList !== "function")
        return [];
      try {
        return kvList(prefix);
      } catch {
        return [];
      }
    }
    putWithTtl(key, value, ttlSeconds) {
      if (typeof kvPutWithTtl !== "function")
        return;
      kvPutWithTtl(key, encodeWitPayloadUtf8(value), BigInt(ttlSeconds));
    }
    getTtl(key) {
      if (typeof kvGetTtl !== "function")
        return 0;
      try {
        return Number(kvGetTtl(key));
      } catch {
        return 0;
      }
    }
    cas(key, expected, newValue) {
      if (typeof kvCas !== "function")
        return false;
      const expectedBytes = expected !== null ? encodeWitPayloadUtf8(expected) : new Uint8Array(0);
      return kvCas(key, expectedBytes, encodeWitPayloadUtf8(newValue));
    }
    increment(key, delta) {
      if (typeof kvIncrement !== "function")
        return 0;
      try {
        return Number(kvIncrement(key, BigInt(delta)));
      } catch {
        return 0;
      }
    }
    multiGet(keys) {
      if (typeof kvMultiGet !== "function")
        return keys.map(() => null);
      try {
        const keysJson = encodeWitPayloadUtf8(JSON.stringify(keys));
        const resultBytes = kvMultiGet(keysJson);
        const resultJson = decodeWitPayloadUtf8(resultBytes);
        const items = JSON.parse(resultJson);
        return items.map((v) => {
          if (v === null)
            return null;
          const b = base64ToBytes(v);
          return new TextDecoder().decode(b);
        });
      } catch {
        return keys.map(() => null);
      }
    }
    multiPut(entries) {
      if (typeof kvMultiPut !== "function")
        return;
      const encoded = {};
      for (const [k, v] of Object.entries(entries)) {
        encoded[k] = bytesToBase64(new TextEncoder().encode(v));
      }
      const entriesJson = encodeWitPayloadUtf8(JSON.stringify(encoded));
      kvMultiPut(entriesJson);
    }
    getJson(key) {
      const raw = this.get(key);
      if (!raw || raw.startsWith("ERROR:"))
        return null;
      try {
        return JSON.parse(raw);
      } catch {
        return null;
      }
    }
    putJson(key, value) {
      const serialized = JSON.stringify(value);
      this.put(key, serialized);
    }
  };
  var AlarmClient = class {
    set(timestampMs) {
      if (typeof alarmSet !== "function")
        return;
      alarmSet(BigInt(timestampMs));
    }
    setIn(delayMs) {
      if (typeof nowMs !== "function")
        return;
      const now = Number(nowMs());
      this.set(now + delayMs);
    }
    get() {
      if (typeof alarmGet !== "function")
        return 0;
      try {
        return Number(alarmGet());
      } catch {
        return 0;
      }
    }
    delete() {
      if (typeof alarmDelete !== "function")
        return;
      alarmDelete();
    }
  };
  var LockClient = class {
    acquire(holderId, lockName, leaseDurationSecs, timeoutMs) {
      const result = lockAcquire(holderId, lockName, leaseDurationSecs, timeoutMs);
      if (typeof result === "string")
        throw new Error(result);
      return result;
    }
    release(lockId, holderId, lockVersion) {
      const result = lockRelease(lockId, holderId, lockVersion);
      if (typeof result === "string")
        throw new Error(result);
    }
    renew(lockId, holderId, lockVersion, leaseDurationSecs) {
      const result = lockRenew(lockId, holderId, lockVersion, leaseDurationSecs);
      if (typeof result === "string")
        throw new Error(result);
      return result;
    }
  };
  var BlobClient = class {
    upload(name, data, contentType) {
      const result = blobUpload(name, data, contentType);
      if (typeof result !== "string" || result.startsWith("ERROR:"))
        throw new Error(String(result));
      return result;
    }
    download(blobId) {
      const result = blobDownload(blobId);
      if (typeof result === "string")
        throw new Error(result);
      return result;
    }
    delete(blobId) {
      const result = blobDelete(blobId);
      if (typeof result === "string")
        throw new Error(result);
    }
    list(prefix) {
      const result = blobList(prefix);
      if (Array.isArray(result))
        return result;
      return [];
    }
  };
  var Channel = class {
    /** Send a message to a channel (queue semantics). Returns message ID. */
    send(channelName, msgType, payload) {
      const payloadBytes = encodeWitPayloadUtf8(payload !== void 0 ? JSON.stringify(payload) : "{}");
      const result = safeCall(channelSend, "", channelName, msgType, payloadBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      return result;
    }
    /** Send with delay, TTL, and custom headers. Returns message ID. */
    sendWithOptions(channelName, msgType, payload, delayMs = 0, ttlMs = 0, headers) {
      const payloadBytes = encodeWitPayloadUtf8(payload !== void 0 ? JSON.stringify(payload) : "{}");
      const headersJson = JSON.stringify(headers ?? {});
      const result = safeCall(channelSendWithOptions, "", channelName, msgType, payloadBytes, BigInt(delayMs), BigInt(ttlMs), headersJson);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      return result;
    }
    /** Receive one message from a channel. Returns null on timeout/empty. */
    receive(channelName, timeoutMs = 0) {
      const raw = safeCall(channelReceive, "", channelName, BigInt(timeoutMs));
      if (!raw || raw === "" || raw === void 0)
        return null;
      if (typeof raw === "string") {
        if (raw.startsWith("ERROR:"))
          throw new Error(raw);
        try {
          return JSON.parse(raw);
        } catch {
          return null;
        }
      }
      const msg = raw;
      if (!msg || !msg.id)
        return null;
      let decodedPayload;
      try {
        const payloadStr = decodeWitPayloadUtf8(msg.payload);
        decodedPayload = JSON.parse(payloadStr);
      } catch {
        decodedPayload = msg.payload;
      }
      const hdrs = {};
      if (Array.isArray(msg.headers)) {
        for (const [k, v] of msg.headers) {
          hdrs[k] = v;
        }
      }
      return {
        id: msg.id,
        msgType: msg.msgType,
        payload: decodedPayload,
        timestamp: typeof msg.timestamp === "bigint" ? Number(msg.timestamp) : Number(msg.timestamp ?? 0),
        deliveryCount: msg.deliveryCount,
        headers: hdrs
      };
    }
    /** Publish a message to a channel (pub/sub — all subscribers receive). Returns message ID. */
    publish(channelName, msgType, payload) {
      const payloadBytes = encodeWitPayloadUtf8(payload !== void 0 ? JSON.stringify(payload) : "{}");
      const result = safeCall(channelPublish, "", channelName, msgType, payloadBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      return result;
    }
    /** Subscribe to a channel (pub/sub). Returns subscription ID. */
    subscribe(channelName, filter = "") {
      const result = safeCall(channelSubscribe, "", channelName, filter);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      return result;
    }
    /** Cancel a subscription by ID. */
    unsubscribe(subscriptionId) {
      const result = safeCall(channelUnsubscribe, subscriptionId);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /** Acknowledge successful processing (prevents redelivery). */
    ack(channelName, messageId) {
      const result = safeCall(channelAck, "", channelName, messageId);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /** Negative-acknowledge a message. requeue=true retries; false sends to dead-letter. */
    nack(channelName, messageId, requeue = true) {
      const result = safeCall(channelNack, "", channelName, messageId, requeue);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /** Create a channel if it does not exist. maxSize=0 means unbounded. */
    create(channelName, maxSize = 0, messageTtlMs = 0) {
      const result = safeCall(channelCreate, "", channelName, maxSize, BigInt(messageTtlMs));
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /** Delete a channel and all pending messages. */
    delete(channelName) {
      const result = safeCall(channelDelete, "", channelName);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /** Return the number of pending (unacked) messages in a channel. */
    depth(channelName) {
      const result = safeCall(channelDepth, "", channelName);
      if (typeof result === "bigint")
        return Number(result);
      if (typeof result === "number")
        return result;
      if (typeof result === "string") {
        if (result.startsWith("ERROR:"))
          throw new Error(result);
        const n = parseInt(result, 10);
        return isNaN(n) ? 0 : n;
      }
      return 0;
    }
  };
  var Outbox = class {
    /** Dispatch messages to target actors via the outbox relay. Returns [accepted, rejected]. */
    dispatch(ctx, dispatcherID, targetActorIDs, payload, messageType = "cast", idempotencyKey = "", conflictResolution = "") {
      const result = safeCall(outboxDispatch, ctx, dispatcherID, targetActorIDs, payload, messageType, idempotencyKey, conflictResolution);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      if (typeof result === "string" && result.length > 0) {
        try {
          const parsed = JSON.parse(result);
          return [parsed.accepted ?? 0, parsed.rejected ?? 0];
        } catch (_) {
          return [0, 0];
        }
      }
      return [0, 0];
    }
    /** Get current status of a dispatcher. Returns JSON-encoded status string. */
    status(ctx, dispatcherID) {
      const result = safeCall(outboxStatus, ctx, dispatcherID);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      return typeof result === "string" ? result : "";
    }
  };
  var Host = class {
    constructor() {
      this.processGroups = new ProcessGroups();
      this.ts = new TupleSpace(this);
      this.registry = new Registry();
      this.kv = new KVStore();
      this.alarm = new AlarmClient();
      this.locks = new LockClient();
      this.blob = new BlobClient();
      this.channel = new Channel();
      this.outbox = new Outbox();
      this.durability = new Durability(host_durability_0_1_exports);
      this.tasks = new Tasks(host_tasks_0_1_exports);
    }
    /**
     * Create an ergonomic HTTP client for a named service link.
     *
     * The link must be pre-configured in RuntimeConfig.service_links.
     * The host handles retries, circuit breaking, and auth injection.
     *
     * @param linkName - Service link name (e.g. "payments-api")
     * @returns A {@link ServiceHttpClient} bound to that link
     *
     * @example
     * ```typescript
     * const http = host.httpClient("payments-api");
     * const balance = http.get("/v1/balance?account=123");
     * const result = http.post("/v1/transfer", { amount: 100 });
     * ```
     */
    httpClient(linkName) {
      return new ServiceHttpClient(linkName);
    }
    // ========================================================================
    // Messaging
    // ========================================================================
    /** Send message to another actor (fire-and-forget) */
    send(to, msgType, payload) {
      const payloadBytes = encodeWitPayloadUtf8(payload !== void 0 ? JSON.stringify(payload) : "");
      const raw = safeCall(send, to, msgType, payloadBytes);
      if (typeof raw !== "string") {
        return "";
      }
      return raw;
    }
    /** Send request and wait for response (request-reply) */
    ask(to, msgType, payload, timeoutMs = 5e3) {
      const payloadBytes = encodeWitPayloadUtf8(payload !== void 0 ? JSON.stringify(payload) : "");
      const raw = safeCall(ask, to, msgType, payloadBytes, BigInt(timeoutMs));
      const result = decodeWitPayloadUtf8(raw);
      if (result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      try {
        return JSON.parse(result);
      } catch {
        return result;
      }
    }
    // ========================================================================
    // Actor Identity
    // ========================================================================
    /** Get own actor ID */
    selfId() {
      return safeCall(selfId);
    }
    // ========================================================================
    // Actor Lifecycle
    // ========================================================================
    /**
     * Spawn a new actor through the framework-owned actor spawn path exposed by the host.
     * Returns the canonical actor ID assigned by the framework — use this ID (not actorName)
     * for all subsequent ask/send/stop calls.
     *
     * @param moduleRef - Actor type/module reference (must be deployed)
     * @param actorName - Requested name for the new actor. The framework forms the full canonical
     *                    ID from this name, moduleRef, namespace and node. Pass empty string to
     *                    let the framework auto-generate a ULID name.
     * @param role - Disambiguation key used ONLY when multiple actors in the same supervisor share
     *               the same actor_type (moduleRef). Pass empty string when moduleRef is unique.
     * @param args - Key-value init arguments forwarded to the new actor's init()
     * @returns Canonical actor ID string assigned by the framework
     */
    spawn(moduleRef, actorName = "", role = "", args = {}) {
      const argsJson = Object.keys(args).length > 0 ? JSON.stringify(args) : "{}";
      const result = safeCall(spawn, moduleRef, actorName, role, argsJson);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      return result;
    }
    /** Stop an actor gracefully */
    stop(actorId) {
      const result = safeCall(stop, actorId);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    // ========================================================================
    // Actor Linking & Monitoring
    // ========================================================================
    /** Bidirectional link */
    link(actorId) {
      const result = safeCall(link, actorId);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /** Remove bidirectional link */
    unlink(actorId) {
      const result = safeCall(unlink, actorId);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /** Monitor an actor (returns monitor reference) */
    monitor(actorId) {
      const result = safeCall(monitor, actorId);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      return result;
    }
    /** Cancel a monitor */
    demonitor(monitorRef) {
      const result = safeCall(demonitor, monitorRef);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    // ========================================================================
    // Timers
    // ========================================================================
    /**
     * Send message to self after delay (returns timer ID for tracking).
     * Timer cancellation is managed by the framework's TimerFacet/ReminderFacet.
     * Stop the actor to cancel pending timers.
     *
     * WIT `payload` is opaque bytes; pass UTF-8 JSON bytes so the host matches Go/Rust guest JSON.
     */
    sendAfter(delayMs, msgType, payload) {
      const text3 = payload !== void 0 ? JSON.stringify(payload) : "{}";
      const payloadBytes = new TextEncoder().encode(text3);
      const raw = safeCall(sendAfter, BigInt(delayMs), msgType, payloadBytes);
      if (typeof raw === "string") {
        return raw;
      }
      if (raw && typeof raw === "object") {
        const o = raw;
        if (o.tag === "ok" || o.tag === 0) {
          return typeof o.val === "string" ? o.val : "";
        }
        if (o.tag === "err" || o.tag === 1) {
          return `ERROR:${String(o.val ?? "send-after failed")}`;
        }
      }
      return "";
    }
    // ========================================================================
    // Logging & Time
    // ========================================================================
    /** Log a message */
    log(level, message) {
      safeCall(log, level, message);
    }
    debug(message) {
      this.log("debug", message);
    }
    info(message) {
      this.log("info", message);
    }
    warn(message) {
      this.log("warn", message);
    }
    error(message) {
      this.log("error", message);
    }
    /** Get current timestamp in milliseconds */
    nowMs() {
      const result = safeCall(nowMs);
      return typeof result === "bigint" ? Number(result) : typeof result === "number" ? result : 0;
    }
    /** Increment a single named application metric counter by 1. Errors are swallowed. */
    incrCounter(applicationId, name) {
      this.incrCounters(applicationId, { [name]: 1 });
    }
    /** Increment one or more named application metric counters. Errors are swallowed. */
    incrCounters(applicationId, counters) {
      try {
        this.applicationMetricsAdd(applicationId, {
          message_count: Object.keys(counters).length,
          counter_metrics: counters
        });
      } catch (e) {
        this.warn(`incrCounters: metrics update failed: ${e}`);
      }
    }
    // ========================================================================
    // TupleSpace (protobuf WriteRequest / ReadRequest / ReadResponse wire bytes)
    // ========================================================================
    /** @internal TupleSpace — plexspaces.tuplespace.v1 wire bytes. */
    tsWritePayload(data) {
      const r = safeCall(tsWrite, data);
      return typeof r === "string" ? r : "";
    }
    /** @internal */
    tsReadPayload(data) {
      return hostPayloadToBytes(safeCall(tsRead, data));
    }
    /** @internal */
    tsTakePayload(data) {
      return hostPayloadToBytes(safeCall(tsTake, data));
    }
    /** @internal */
    tsReadAllPayload(data) {
      return hostPayloadToBytes(safeCall(tsReadAll, data));
    }
    // ========================================================================
    // Elastic pool (checkout/checkin)
    // ========================================================================
    /**
     * Checkout an actor from a named pool. Returns handle { actor_id, pool_name, checkout_id } or null on failure.
     */
    poolCheckout(poolName, timeoutMs = 5e3) {
      const result = safeCall(poolCheckout, poolName, BigInt(timeoutMs));
      if (typeof result !== "string" || result === "" || result.startsWith("ERROR:"))
        return null;
      try {
        return JSON.parse(result);
      } catch {
        return null;
      }
    }
    /**
     * Checkin an actor to the pool. Pass actor_id and checkout_id from the handle returned by poolCheckout.
     */
    poolCheckin(poolName, actorId, checkoutId, healthy) {
      const result = safeCall(poolCheckin, poolName, actorId, checkoutId, healthy);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
    }
    /**
     * Get pool metrics (total_actors, available_actors, busy_actors, current_load, etc.). Returns null if not available.
     */
    poolGetMetrics(poolName) {
      const result = safeCall(poolGetMetrics, poolName);
      if (typeof result !== "string" || result === "" || result.startsWith("ERROR:"))
        return null;
      try {
        return JSON.parse(result);
      } catch {
        return null;
      }
    }
    createShardGroup(request) {
      const wireReq = {
        group_id: request.groupId,
        actor_type: request.actorType,
        shard_count: request.shardCount,
        partition_strategy: request.partitionStrategy ?? "hash",
        rebalance_policy: request.rebalancePolicy ?? "manual",
        placement: request.placement ? {
          strategy: request.placement.strategy ?? "from_registry",
          node_ids: request.placement.nodeIds ?? [],
          cluster: request.placement.cluster ?? ""
        } : void 0,
        initial_state: request.initialState,
        metadata: request.metadata
      };
      const reqBytes = encodeCreateShardGroupRequest(wireReq);
      const result = safeCall(createShardGroup, reqBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      const bytes2 = hostPayloadToBytes(result);
      if (bytes2.length === 0)
        return { groupId: "", actorType: "", shardActorIds: [], shardCount: 0 };
      const decoded = decodeCreateShardGroupResponse(bytes2);
      const group = decoded.group ?? {};
      const config = group.config ?? {};
      return {
        groupId: config.group_id ?? "",
        actorType: group.actor_type ?? "",
        shardActorIds: group.shard_actor_ids ?? [],
        shardCount: config.shard_count ?? 0
      };
    }
    bulkUpdateShardGroup(request) {
      const wireReq = {
        group_id: request.groupId,
        updates: request.updates,
        consistency_level: request.consistencyLevel === "strong" ? 2 : request.consistencyLevel === "sequential" ? 3 : 1,
        timeout_ms: request.timeoutMs ?? 5e3,
        wait_for_responses: request.waitForResponses ?? false
      };
      const reqBytes = encodeBulkUpdateShardGroupRequest(wireReq);
      const result = safeCall(bulkUpdateShardGroup, reqBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      const bytes2 = hostPayloadToBytes(result);
      if (bytes2.length === 0)
        return { updates_sent: 0, updates_succeeded: 0, updates_failed: 0, errors: [] };
      return decodeBulkUpdateShardGroupResponse(bytes2);
    }
    mapShardGroup(request) {
      const wireReq = {
        group_id: request.groupId,
        map_function: request.mapFunction,
        timeout_ms: request.timeoutMs ?? 3e4,
        min_responses: request.minResponses ?? 0
      };
      const reqBytes = encodeMapShardGroupRequest(wireReq);
      const result = safeCall(mapShardGroup, reqBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      const bytes2 = hostPayloadToBytes(result);
      if (bytes2.length === 0)
        return { shard_results: [] };
      return decodeMapShardGroupResponse(bytes2);
    }
    scatterGather(request) {
      const wireReq = {
        group_id: request.groupId,
        query: request.query,
        aggregation: request.aggregation ?? "concat",
        timeout_ms: request.timeoutMs ?? 3e4,
        min_responses: request.minResponses ?? 0
      };
      const reqBytes = encodeScatterGatherRequest(wireReq);
      const result = safeCall(scatterGather, reqBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      const bytes2 = hostPayloadToBytes(result);
      if (bytes2.length === 0)
        return { shardResponses: [] };
      const decoded = decodeScatterGatherResponse(bytes2);
      return { shardResponses: decoded.shard_responses.map((r) => ({
        shardId: r.shard_id ?? 0,
        shardActorId: r.shard_actor_id ?? "",
        payload: r.payload ?? {},
        success: r.success ?? false,
        error: r.error ?? ""
      })) };
    }
    broadcastShardGroup(request) {
      const wireReq = {
        group_id: request.groupId,
        message: request.message,
        timeout_ms: request.timeoutMs ?? 3e4,
        min_acks: request.minAcks ?? 0
      };
      const reqBytes = encodeBroadcastShardGroupRequest(wireReq);
      const result = safeCall(broadcastShardGroup, reqBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      const bytes2 = hostPayloadToBytes(result);
      if (bytes2.length === 0)
        return { shard_responses: [] };
      return decodeBroadcastShardGroupResponse(bytes2);
    }
    reduceShardGroup(request) {
      const wireReq = {
        group_id: request.groupId,
        map_function: request.mapFunction,
        reduction: request.reduction,
        target: request.target,
        timeout_ms: request.timeoutMs ?? 3e4,
        min_responses: request.minResponses ?? 0
      };
      const reqBytes = encodeReduceShardGroupRequest(wireReq);
      const result = safeCall(reduceShardGroup, reqBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      const bytes2 = hostPayloadToBytes(result);
      if (bytes2.length === 0)
        return { shard_responses: [] };
      return decodeReduceShardGroupResponse(bytes2);
    }
    allReduceShardGroup(request) {
      const wireReq = {
        group_id: request.groupId,
        map_function: request.mapFunction,
        reduction: request.reduction,
        target: request.target,
        timeout_ms: request.timeoutMs ?? 3e4,
        min_responses: request.minResponses ?? 0
      };
      const reqBytes = encodeAllReduceShardGroupRequest(wireReq);
      const result = safeCall(allReduceShardGroup, reqBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      const bytes2 = hostPayloadToBytes(result);
      if (bytes2.length === 0)
        return { shard_responses: [] };
      return decodeAllReduceShardGroupResponse(bytes2);
    }
    barrierShardGroup(request) {
      const wireReq = {
        group_id: request.groupId,
        barrier_id: request.barrierId,
        round: request.round ?? 0,
        timeout_ms: request.timeoutMs ?? 3e4,
        min_acks: request.minAcks ?? 0
      };
      const reqBytes = encodeBarrierShardGroupRequest(wireReq);
      const result = safeCall(barrierShardGroup, reqBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      const bytes2 = hostPayloadToBytes(result);
      if (bytes2.length === 0)
        return { shard_responses: [] };
      return decodeBarrierShardGroupResponse(bytes2);
    }
    spawnActors(request) {
      const result = safeCall(spawnActors, JSON.stringify(request));
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      return JSON.parse(result);
    }
    applicationMetricsAdd(applicationId, metrics) {
      const metricsBytes = encodeApplicationMetrics(metrics);
      const result = safeCall(applicationMetricsAdd, applicationId, metricsBytes);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      const bytes2 = hostPayloadToBytes(result);
      if (bytes2.length === 0)
        return {};
      try {
        return JSON.parse(new TextDecoder().decode(bytes2));
      } catch {
        return {};
      }
    }
    applicationGetMetrics(applicationId, nodeId) {
      const result = safeCall(applicationGetMetrics, applicationId, nodeId);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      const bytes2 = hostPayloadToBytes(result);
      if (bytes2.length === 0)
        return {};
      return decodeApplicationMetrics(bytes2);
    }
    applicationGetStatus(applicationId, nodeId) {
      const result = safeCall(applicationGetStatus, applicationId, nodeId);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      const bytes2 = hostPayloadToBytes(result);
      if (bytes2.length === 0)
        return { node_id: nodeId, node_address: "", application: null };
      return decodeGetApplicationStatusResponse(bytes2);
    }
    /**
     * Execute an outbound HTTP request via a named service link.
     *
     * The link must be pre-configured in RuntimeConfig.service_links.
     * The host handles retries, circuit breaking, and auth injection.
     *
     * @param linkName  Service link name (e.g. "payments-api")
     * @param method    HTTP method ("GET", "POST", "PUT", "DELETE", "PATCH")
     * @param pathAndQuery  Path and optional query string (e.g. "/v1/users?limit=10")
     * @param headers   Optional extra headers object
     * @param body      Optional request body string (JSON or base64-encoded bytes)
     * @returns Response object with status, headers, body
     */
    httpFetch(linkName, method, pathAndQuery, headers, body) {
      const bodyBytes = body !== void 0 && body.length > 0 ? new TextEncoder().encode(body) : new Uint8Array(0);
      const reqWire = encodeHttpFetchRequestWire(headers ?? {}, bodyBytes);
      const result = safeCall(httpFetch, linkName, method, pathAndQuery, reqWire);
      if (typeof result === "string" && result.startsWith("ERROR:")) {
        throw new Error(result);
      }
      const bytes2 = hostPayloadToBytes(result);
      if (bytes2.length === 0) {
        return { status: 0, headers: {}, body: "" };
      }
      if (hostErrorPrefixBytes(bytes2)) {
        throw new Error(new TextDecoder("utf-8", { fatal: false }).decode(bytes2));
      }
      const asText = new TextDecoder("utf-8", { fatal: false }).decode(bytes2);
      try {
        return JSON.parse(asText);
      } catch {
        return decodeHttpFetchResponseWire(bytes2);
      }
    }
  };
  var ServiceHttpClient = class {
    constructor(linkName) {
      this.linkName = linkName;
    }
    /** GET request. Returns response object with status, headers, body. */
    get(pathAndQuery, headers) {
      return host.httpFetch(this.linkName, "GET", pathAndQuery, headers);
    }
    /** POST JSON request. body is serialized to JSON. */
    post(pathAndQuery, body, headers) {
      const bodyStr = body !== void 0 ? JSON.stringify(body) : "";
      return host.httpFetch(this.linkName, "POST", pathAndQuery, headers, bodyStr);
    }
    /** PUT JSON request. */
    put(pathAndQuery, body, headers) {
      const bodyStr = body !== void 0 ? JSON.stringify(body) : "";
      return host.httpFetch(this.linkName, "PUT", pathAndQuery, headers, bodyStr);
    }
    /** DELETE request. */
    delete(pathAndQuery, headers) {
      return host.httpFetch(this.linkName, "DELETE", pathAndQuery, headers);
    }
  };
  var host = new Host();

  // node_modules/@plexspaces/sdk/dist/actor_id.js
  var ActorID = class _ActorID {
    constructor(name, actorType, namespace, nodeId) {
      this.name = name;
      this.actorType = actorType;
      this.namespace = namespace;
      this.nodeId = nodeId;
    }
    /**
     * Parse a canonical actor ID string into an ActorID.
     *
     * Expected format: {name}//{actor_type}::{namespace}@{node_id}
     * Throws if the string does not contain the expected separators.
     */
    static parse(id) {
      const slashIdx = id.indexOf("//");
      if (slashIdx < 0) {
        throw new Error(`parseActorID: missing '//' in ${JSON.stringify(id)}`);
      }
      const name = id.slice(0, slashIdx);
      const rest = id.slice(slashIdx + 2);
      const atIdx = rest.indexOf("@");
      const nodeId = atIdx >= 0 ? rest.slice(atIdx + 1) : "";
      const typeNs = atIdx >= 0 ? rest.slice(0, atIdx) : rest;
      const colonIdx = typeNs.indexOf("::");
      const actorType = colonIdx >= 0 ? typeNs.slice(0, colonIdx) : typeNs;
      const namespace = colonIdx >= 0 ? typeNs.slice(colonIdx + 2) : "";
      return new _ActorID(name, actorType, namespace, nodeId);
    }
    /** Return the canonical actor ID string: {name}//{actor_type}::{namespace}@{node_id}. */
    toString() {
      if (this.nodeId) {
        return `${this.name}//${this.actorType}::${this.namespace}@${this.nodeId}`;
      }
      return `${this.name}//${this.actorType}::${this.namespace}`;
    }
    /**
     * Return a copy with an explicit actor type and name.
     *
     * Use this to build a canonical ID for a peer actor with the given type and name,
     * keeping the same namespace and node.
     *
     * For supervisor-spawned actors with stable role names (name == type == role):
     * ```ts
     * const peer = self.withTypeAndName("budget_manager", "budget_manager");
     * ```
     *
     * For actors where name and type differ (e.g. ULID-named workers of a shared type):
     * ```ts
     * const peer = self.withTypeAndName("inference_worker", ulid);
     * ```
     */
    withTypeAndName(actorType, name) {
      return new _ActorID(name, actorType, this.namespace, this.nodeId);
    }
    /** Return a copy with a different name. */
    withName(name) {
      return new _ActorID(name, this.actorType, this.namespace, this.nodeId);
    }
    /** Return a copy with a different name and actor_type. */
    withType(name, actorType) {
      return new _ActorID(name, actorType, this.namespace, this.nodeId);
    }
  };

  // node_modules/@plexspaces/sdk/dist/wire/ws-frame-wire.js
  var textEnc = new TextEncoder();
  var textDec = new TextDecoder("utf-8", { fatal: false });
  function str(buf, fieldNum, s) {
    if (!s)
      return buf;
    return appendLengthDelimited(buf, fieldNum, new Uint8Array(textEnc.encode(s)));
  }
  function bytes(buf, fieldNum, data) {
    if (data.length === 0)
      return buf;
    return appendLengthDelimited(buf, fieldNum, data);
  }
  function uint32(buf, fieldNum, v) {
    if (v === 0)
      return buf;
    let b = appendVarint(buf, fieldNum << 3 | 0);
    return appendVarint(b, v >>> 0);
  }
  function uint64(buf, fieldNum, v) {
    if (v === 0)
      return buf;
    let b = appendVarint(buf, fieldNum << 3 | 0);
    return appendVarint(b, v);
  }
  function float32(buf, fieldNum, v) {
    if (v === 0)
      return buf;
    const tag = appendVarint(buf, fieldNum << 3 | 5);
    const out = new Uint8Array(tag.length + 4);
    out.set(tag, 0);
    new DataView(out.buffer, tag.length, 4).setFloat32(0, v, true);
    return out;
  }
  function mapStringString(buf, fieldNum, m) {
    let out = buf;
    for (const [k, v] of Object.entries(m)) {
      let entry = new Uint8Array(0);
      entry = str(entry, 1, k);
      entry = str(entry, 2, v);
      out = appendLengthDelimited(out, fieldNum, entry);
    }
    return out;
  }
  function encodeWsFrameTell(requestId, actorId, msgType, payloadBytes) {
    const parsed = ActorID.parse(actorId);
    let inner = new Uint8Array(0);
    inner = str(inner, 2, parsed.namespace);
    inner = str(inner, 3, actorId);
    if (msgType)
      inner = str(inner, 11, msgType);
    inner = bytes(inner, 5, payloadBytes);
    let frame = new Uint8Array(0);
    frame = str(frame, 1, requestId);
    frame = appendLengthDelimited(frame, 10, inner);
    return frame;
  }
  function encodeWsFrameAsk(requestId, actorId, msgType, payloadBytes, timeoutMs) {
    const parsed = ActorID.parse(actorId);
    let inner = new Uint8Array(0);
    inner = str(inner, 1, requestId);
    inner = str(inner, 2, parsed.namespace);
    inner = str(inner, 3, actorId);
    inner = str(inner, 4, "POST");
    if (msgType)
      inner = str(inner, 11, msgType);
    inner = bytes(inner, 5, payloadBytes);
    if (timeoutMs > 0) {
      const secs = Math.floor(timeoutMs / 1e3);
      const nanos = timeoutMs % 1e3 * 1e6;
      let dur = new Uint8Array(0);
      if (secs > 0)
        dur = uint64(dur, 1, secs);
      if (nanos > 0)
        dur = uint32(dur, 2, nanos);
      inner = appendLengthDelimited(inner, 15, dur);
    }
    let frame = new Uint8Array(0);
    frame = str(frame, 1, requestId);
    frame = appendLengthDelimited(frame, 12, inner);
    return frame;
  }
  function encodeWsFrameNodeRegister(requestId, nodeId, nodeAddress, capabilities, resourceHints) {
    let inner = new Uint8Array(0);
    inner = str(inner, 1, nodeId);
    inner = str(inner, 2, nodeAddress);
    inner = mapStringString(inner, 3, capabilities);
    inner = uint32(inner, 10, 2);
    if (resourceHints) {
      let hints = new Uint8Array(0);
      if (resourceHints.cpuPercent)
        hints = float32(hints, 1, resourceHints.cpuPercent);
      if (resourceHints.memoryAvailableMb)
        hints = uint64(hints, 2, resourceHints.memoryAvailableMb);
      if (resourceHints.availableCores)
        hints = uint32(hints, 3, resourceHints.availableCores);
      if (hints.length > 0)
        inner = appendLengthDelimited(inner, 11, hints);
    }
    let frame = new Uint8Array(0);
    frame = str(frame, 1, requestId);
    frame = appendLengthDelimited(frame, 20, inner);
    return frame;
  }
  function encodeWsFrameHeartbeat(requestId, nodeId) {
    let inner = new Uint8Array(0);
    inner = str(inner, 1, requestId);
    inner = str(inner, 2, nodeId);
    let frame = new Uint8Array(0);
    frame = str(frame, 1, requestId);
    frame = appendLengthDelimited(frame, 24, inner);
    return frame;
  }
  function encodeWsFrameNodePing(requestId, sourceNodeId, sequenceNumber) {
    let inner = new Uint8Array(0);
    inner = str(inner, 1, requestId);
    inner = str(inner, 2, sourceNodeId);
    if (sequenceNumber)
      inner = uint64(inner, 3, sequenceNumber);
    let frame = new Uint8Array(0);
    frame = str(frame, 1, requestId);
    frame = appendLengthDelimited(frame, 22, inner);
    return frame;
  }
  function parseMessage(data) {
    const fields = /* @__PURE__ */ new Map();
    const push = (fn, v) => {
      const arr = fields.get(fn) ?? [];
      arr.push(v);
      fields.set(fn, arr);
    };
    let pos = 0;
    while (pos < data.length) {
      const { value: tag, n: tn } = readVarint(data, pos);
      pos += tn;
      const fn = Number(tag >> 3n);
      const wt = Number(tag & 7n);
      if (wt === 0) {
        const { value, n } = readVarint(data, pos);
        pos += n;
        push(fn, value);
      } else if (wt === 2) {
        const { slice, nextPos } = readLengthDelimited(data, pos);
        pos = nextPos;
        push(fn, slice);
      } else if (wt === 5) {
        if (pos + 4 > data.length)
          throw new Error("fixed32 underflow");
        const v = new DataView(data.buffer, data.byteOffset + pos, 4).getFloat32(0, true);
        pos += 4;
        push(fn, v);
      } else {
        pos = skipField(data, pos, wt);
      }
    }
    return fields;
  }
  function getStr(fields, fn) {
    const arr = fields.get(fn);
    if (!arr || arr.length === 0)
      return "";
    const v = arr[0];
    if (v instanceof Uint8Array)
      return textDec.decode(v);
    return "";
  }
  function getU64(fields, fn) {
    const arr = fields.get(fn);
    if (!arr || arr.length === 0)
      return 0;
    const v = arr[0];
    if (typeof v === "bigint")
      return Number(v);
    return 0;
  }
  function getBool(fields, fn) {
    const arr = fields.get(fn);
    if (!arr || arr.length === 0)
      return false;
    const v = arr[0];
    if (typeof v === "bigint")
      return v !== 0n;
    return false;
  }
  function getFloat(fields, fn) {
    const arr = fields.get(fn);
    if (!arr || arr.length === 0)
      return 0;
    const v = arr[0];
    if (typeof v === "number")
      return v;
    return 0;
  }
  function getBytes(fields, fn) {
    const arr = fields.get(fn);
    if (!arr || arr.length === 0)
      return new Uint8Array(0);
    const v = arr[0];
    if (v instanceof Uint8Array)
      return v;
    return new Uint8Array(0);
  }
  function parseJson(raw) {
    if (raw.length === 0)
      return null;
    try {
      return JSON.parse(textDec.decode(raw));
    } catch {
      return textDec.decode(raw);
    }
  }
  function parseAskResponse(data) {
    const f = parseMessage(data);
    return {
      requestId: getStr(f, 1),
      success: getBool(f, 2),
      payloadJson: parseJson(getBytes(f, 3)),
      errorMessage: getStr(f, 6)
    };
  }
  function parseTellResponse(data) {
    const f = parseMessage(data);
    return { requestId: getStr(f, 1), success: getBool(f, 2), errorMessage: getStr(f, 5) };
  }
  function parseRegisterAck(data) {
    const f = parseMessage(data);
    return { success: getBool(f, 1), assignedNodeId: getStr(f, 2), errorMessage: getStr(f, 3) };
  }
  function parseNodeResourceHints(data) {
    const f = parseMessage(data);
    return {
      cpuPercent: getFloat(f, 1),
      memoryAvailableMb: getU64(f, 2),
      availableCores: getU64(f, 3)
    };
  }
  function parsePingResponse(data) {
    const f = parseMessage(data);
    const resourcesBytes = getBytes(f, 9);
    const hints = resourcesBytes.length > 0 ? parseNodeResourceHints(resourcesBytes) : { cpuPercent: 0, memoryAvailableMb: 0, availableCores: 0 };
    return {
      requestId: getStr(f, 1),
      nodeId: getStr(f, 2),
      cpuPercent: hints.cpuPercent,
      memoryAvailableMb: hints.memoryAvailableMb,
      availableCores: hints.availableCores
    };
  }
  function parseIncomingTell(requestId, data) {
    const f = parseMessage(data);
    return {
      actorId: getStr(f, 3),
      msgType: getStr(f, 11),
      payloadJson: parseJson(getBytes(f, 5))
    };
  }
  function parseError(data) {
    const f = parseMessage(data);
    return { requestId: getStr(f, 1), code: getU64(f, 2), message: getStr(f, 3) };
  }
  function decodeWsFrame(bytes2) {
    try {
      const top = parseMessage(bytes2);
      const requestId = getStr(top, 1);
      for (const [fn, arr] of top.entries()) {
        if (!(arr[0] instanceof Uint8Array))
          continue;
        const payload = arr[0];
        switch (fn) {
          case 10: {
            const t = parseIncomingTell(requestId, payload);
            return { type: "incoming_tell", requestId, actorId: t.actorId, msgType: t.msgType, payloadJson: t.payloadJson };
          }
          case 11: {
            const t = parseTellResponse(payload);
            return { type: "tell_response", requestId: t.requestId || requestId, success: t.success, errorMessage: t.errorMessage };
          }
          case 13: {
            const a = parseAskResponse(payload);
            return { type: "ask_response", requestId: a.requestId || requestId, success: a.success, payloadJson: a.payloadJson, errorMessage: a.errorMessage };
          }
          case 21: {
            const r = parseRegisterAck(payload);
            return { type: "node_register_ack", requestId, success: r.success, assignedNodeId: r.assignedNodeId, errorMessage: r.errorMessage };
          }
          case 23: {
            const p = parsePingResponse(payload);
            return { type: "node_ping_response", requestId: p.requestId || requestId, nodeId: p.nodeId, cpuPercent: p.cpuPercent, memoryAvailableMb: p.memoryAvailableMb, availableCores: p.availableCores };
          }
          case 25:
            return { type: "heartbeat_ack", requestId };
          case 30: {
            const e = parseError(payload);
            return { type: "error", requestId: e.requestId || requestId, code: e.code, message: e.message };
          }
        }
      }
      return { type: "unknown" };
    } catch {
      return { type: "unknown" };
    }
  }

  // node_modules/@plexspaces/sdk/dist/ulid.js
  var CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
  function newUlid() {
    const now = Date.now();
    let t = now;
    let ts = "";
    for (let i = 9; i >= 0; i--) {
      ts = CROCKFORD[t % 32] + ts;
      t = Math.floor(t / 32);
    }
    const rb = new Uint8Array(10);
    if (typeof crypto !== "undefined" && crypto.getRandomValues) {
      crypto.getRandomValues(rb);
    } else {
      for (let i = 0; i < 10; i++)
        rb[i] = Math.floor(Math.random() * 256);
    }
    let rand = "";
    let acc = 0, bits = 0;
    for (let i = 0; i < 10; i++) {
      acc = acc << 8 | rb[i];
      bits += 8;
      while (bits >= 5) {
        bits -= 5;
        rand += CROCKFORD[acc >>> bits & 31];
      }
    }
    return ts + rand;
  }

  // node_modules/@plexspaces/sdk/dist/ws_thin_client.js
  var WsThinClient = class {
    constructor(opts) {
      this.opts = opts;
      this.ws = null;
      this.assignedNodeId = "";
      this.pendingAsks = /* @__PURE__ */ new Map();
      this.pendingPings = /* @__PURE__ */ new Map();
      this.pendingReg = null;
      this.messageHandler = null;
      this.heartbeatTimer = null;
      this.HEARTBEAT_INTERVAL_MS = 25e3;
      this.DEFAULT_ASK_TIMEOUT_MS = 5e3;
    }
    /**
     * Open the WebSocket, complete the NodeRegistration handshake, and start the
     * heartbeat loop.  Returns the server-assigned node_id.
     */
    async connect() {
      return new Promise((resolve, reject) => {
        let url = this.opts.wsUrl;
        if (this.opts.jwtToken) {
          const sep = url.includes("?") ? "&" : "?";
          url = `${url}${sep}token=${encodeURIComponent(this.opts.jwtToken)}`;
        }
        if (this.opts.tenant) {
          url = `${url}${url.includes("?") ? "&" : "?"}tenant=${encodeURIComponent(this.opts.tenant)}`;
        }
        this.ws = new WebSocket(url);
        this.ws.binaryType = "arraybuffer";
        this.ws.onopen = () => {
          const nodeId = this.opts.nodeId ?? newUlid();
          const capabilities = {};
          if (this.opts.tenant)
            capabilities["tenant"] = this.opts.tenant;
          if (this.opts.namespace)
            capabilities["namespace"] = this.opts.namespace;
          if (typeof navigator !== "undefined") {
            capabilities["cpu_cores"] = String(navigator.hardwareConcurrency ?? 1);
          }
          const resourceHints = {};
          if (typeof navigator !== "undefined") {
            resourceHints.availableCores = navigator.hardwareConcurrency ?? 1;
          }
          const requestId = newUlid();
          this.pendingReg = { resolve, reject };
          const frame = encodeWsFrameNodeRegister(requestId, nodeId, "", capabilities, resourceHints);
          this.ws.send(frame);
        };
        this.ws.onmessage = (ev) => {
          const buf = ev.data instanceof ArrayBuffer ? new Uint8Array(ev.data) : new Uint8Array(ev.data);
          this.handleFrame(buf);
        };
        this.ws.onerror = () => {
          const err = new Error("WebSocket error");
          this.rejectAllPending(err);
          reject(err);
        };
        this.ws.onclose = (ev) => {
          const err = new Error(`WebSocket closed: ${ev.code} ${ev.reason}`);
          this.rejectAllPending(err);
          if (this.pendingReg) {
            this.pendingReg.reject(err);
            this.pendingReg = null;
          }
          this.stopHeartbeat();
        };
      });
    }
    /**
     * Fire-and-forget. actorId must be the canonical form:
     *   {name}//{type}::{namespace}@{nodeId}
     */
    async tell(actorId, msgType, payload) {
      const frame = encodeWsFrameTell(newUlid(), actorId, msgType, new TextEncoder().encode(JSON.stringify(payload)));
      this.send(frame);
    }
    /**
     * Request-reply. Returns the response payload (parsed JSON).
     * Rejects with a timeout error if no response arrives within timeoutMs.
     */
    async ask(actorId, msgType, payload, timeoutMs = this.DEFAULT_ASK_TIMEOUT_MS) {
      const requestId = newUlid();
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          this.pendingAsks.delete(requestId);
          reject(new Error(`ask timeout after ${timeoutMs}ms for ${actorId}`));
        }, timeoutMs);
        this.pendingAsks.set(requestId, { resolve, reject, timer });
        const frame = encodeWsFrameAsk(requestId, actorId, msgType, new TextEncoder().encode(JSON.stringify(payload)), timeoutMs);
        this.send(frame);
      });
    }
    /**
     * Register a handler for incoming tell frames addressed to this thin node.
     * Called whenever the server routes a tell to one of this node's actor IDs.
     */
    onMessage(handler2) {
      this.messageHandler = handler2;
    }
    /**
     * Send a SWIM-compatible ping and return the resource hints of the answer. The server
     * answers for itself whatever `targetNodeId` is; the id only names the node in the timeout
     * error (the wire PingRequest has no target field).
     */
    async pingNode(targetNodeId, timeoutMs = 5e3) {
      const requestId = newUlid();
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          this.pendingPings.delete(requestId);
          reject(new Error(`ping timeout for ${targetNodeId}`));
        }, timeoutMs);
        this.pendingPings.set(requestId, { resolve, reject, timer });
        const frame = encodeWsFrameNodePing(requestId, this.assignedNodeId, Date.now());
        this.send(frame);
      });
    }
    /** Send a heartbeat frame to keep the WS session alive. */
    async heartbeat() {
      const frame = encodeWsFrameHeartbeat(newUlid(), this.assignedNodeId);
      this.send(frame);
    }
    /**
     * Build a canonical actor ID on this thin node.
     * Format: {name}//{type}::{namespace}@{assignedNodeId}
     */
    localActorId(name, type, namespace) {
      const ns = namespace ?? this.opts.namespace ?? "default";
      return `${name}//${type}::${ns}@${this.assignedNodeId}`;
    }
    /** The server-assigned node_id (available after connect() resolves). */
    get nodeId() {
      return this.assignedNodeId;
    }
    /** Generate a new ULID. Exposed so examples can use it without a dep. */
    static newUlid() {
      return newUlid();
    }
    /** Disconnect and clean up. */
    async disconnect() {
      this.stopHeartbeat();
      if (this.ws && this.ws.readyState === WebSocket.OPEN) {
        this.ws.close(1e3, "client disconnect");
      }
      this.ws = null;
    }
    // ─── Private ──────────────────────────────────────────────────────────────
    send(data) {
      if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
        throw new Error("WsThinClient: not connected");
      }
      this.ws.send(data);
    }
    handleFrame(buf) {
      const frame = decodeWsFrame(buf);
      switch (frame.type) {
        case "node_register_ack": {
          if (this.pendingReg) {
            const reg = this.pendingReg;
            this.pendingReg = null;
            if (frame.success) {
              this.assignedNodeId = frame.assignedNodeId;
              this.startHeartbeat();
              reg.resolve(frame.assignedNodeId);
            } else {
              reg.reject(new Error(`registration failed: ${frame.errorMessage}`));
            }
          }
          break;
        }
        case "ask_response": {
          const pending = this.pendingAsks.get(frame.requestId);
          if (pending) {
            clearTimeout(pending.timer);
            this.pendingAsks.delete(frame.requestId);
            if (frame.success) {
              pending.resolve(frame.payloadJson);
            } else {
              pending.reject(new Error(frame.errorMessage || "ask failed"));
            }
          }
          break;
        }
        case "tell_response":
          break;
        case "heartbeat_ack":
          break;
        case "node_ping_response": {
          const pending = this.pendingPings.get(frame.requestId);
          if (pending) {
            clearTimeout(pending.timer);
            this.pendingPings.delete(frame.requestId);
            pending.resolve({
              success: true,
              nodeId: frame.nodeId,
              cpuPercent: frame.cpuPercent,
              memoryAvailableMb: frame.memoryAvailableMb,
              availableCores: frame.availableCores
            });
          }
          break;
        }
        case "incoming_tell": {
          if (this.messageHandler) {
            this.messageHandler(frame.actorId, frame.msgType, frame.payloadJson);
          }
          break;
        }
        case "error": {
          const pending = this.pendingAsks.get(frame.requestId);
          if (pending) {
            clearTimeout(pending.timer);
            this.pendingAsks.delete(frame.requestId);
            pending.reject(new Error(`server error ${frame.code}: ${frame.message}`));
          }
          break;
        }
      }
    }
    startHeartbeat() {
      this.heartbeatTimer = setInterval(() => {
        this.heartbeat().catch(() => {
        });
      }, this.HEARTBEAT_INTERVAL_MS);
    }
    stopHeartbeat() {
      if (this.heartbeatTimer !== null) {
        clearInterval(this.heartbeatTimer);
        this.heartbeatTimer = null;
      }
    }
    rejectAllPending(err) {
      for (const [, p] of this.pendingAsks) {
        clearTimeout(p.timer);
        p.reject(err);
      }
      this.pendingAsks.clear();
      for (const [, p] of this.pendingPings) {
        clearTimeout(p.timer);
        p.reject(err);
      }
      this.pendingPings.clear();
    }
  };

  // static/client.ts
  function decodeJwtPayload(token) {
    try {
      const part = token.split(".")[1];
      if (!part) return null;
      const padded = part.replace(/-/g, "+").replace(/_/g, "/");
      const json = atob(padded.padEnd(Math.ceil(padded.length / 4) * 4, "="));
      return JSON.parse(json);
    } catch {
      return null;
    }
  }
  var overlay = document.getElementById("overlay");
  var connError = document.getElementById("conn-error");
  var connectBtn = document.getElementById("connect-btn");
  var wsUrlInput = document.getElementById("ws-url");
  var jwtInput = document.getElementById("jwt-token");
  var usernameInput = document.getElementById("username");
  var tenantInput = document.getElementById("tenant");
  var leaderNodeInput = document.getElementById("leader-node-id");
  var myNameDisplay = document.getElementById("my-name-display");
  var myNodeDisplay = document.getElementById("my-node-display");
  var discBtn = document.getElementById("disc-btn");
  var searchInput = document.getElementById("search-input");
  var groupsList = document.getElementById("groups-list");
  var usersList = document.getElementById("users-list");
  var newGroupBtn = document.getElementById("new-group-btn");
  var chatArea = document.getElementById("chat-area");
  var noChat = document.getElementById("no-chat");
  var groupModal = document.getElementById("group-modal");
  var groupNameInput = document.getElementById("group-name-input");
  var groupConfirm = document.getElementById("group-confirm");
  var groupCancel = document.getElementById("group-cancel");
  var groupError = document.getElementById("group-error");
  var client = null;
  var myUsername = "alice";
  var myActorId = "";
  var leaderNodeId = "test-node-8091";
  var appNs = "ts-ws-chat-room";
  function stableNodeId(username) {
    return `${username}.io`;
  }
  var conversations = /* @__PURE__ */ new Map();
  var activeConvId = null;
  var knownUsers = /* @__PURE__ */ new Map();
  jwtInput.addEventListener("input", () => {
    const token = jwtInput.value.trim();
    if (!token) return;
    const payload = decodeJwtPayload(token);
    if (!payload) return;
    if (payload["sub"] && typeof payload["sub"] === "string") {
      usernameInput.value = payload["sub"];
    }
    if (payload["tenant_id"] && typeof payload["tenant_id"] === "string") {
      tenantInput.value = payload["tenant_id"];
    }
  });
  function showError(msg) {
    connError.textContent = msg;
    connError.style.display = "block";
  }
  function hideError() {
    connError.style.display = "none";
  }
  function nowTime() {
    const d = /* @__PURE__ */ new Date();
    return `${d.getHours().toString().padStart(2, "0")}:${d.getMinutes().toString().padStart(2, "0")}`;
  }
  function escHtml(s) {
    return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
  }
  function initials(name) {
    return name.slice(0, 2).toUpperCase();
  }
  connectBtn.addEventListener("click", async () => {
    hideError();
    const wsUrl = wsUrlInput.value.trim();
    const jwt = jwtInput.value.trim() || void 0;
    myUsername = usernameInput.value.trim() || "user";
    const tenant = tenantInput.value.trim() || "default";
    leaderNodeId = leaderNodeInput.value.trim() || "test-node-8091";
    if (!wsUrl) {
      showError("WebSocket URL is required");
      return;
    }
    connectBtn.disabled = true;
    connectBtn.textContent = "Connecting\u2026";
    try {
      const nodeId = stableNodeId(myUsername);
      const mkClient = () => new WsThinClient({
        wsUrl,
        jwtToken: jwt,
        nodeId,
        tenant,
        namespace: appNs
      });
      client = mkClient();
      client.onMessage(handleIncomingMessage);
      let assignedNodeId;
      try {
        assignedNodeId = await client.connect();
      } catch (connErr) {
        if (connErr.message.includes("already registered")) {
          await new Promise((r) => setTimeout(r, 1e3));
          client = mkClient();
          client.onMessage(handleIncomingMessage);
          assignedNodeId = await client.connect();
        } else {
          throw connErr;
        }
      }
      myActorId = client.localActorId(myUsername, "ChatClient", appNs);
      myNameDisplay.textContent = myUsername;
      myNodeDisplay.textContent = `node: ${assignedNodeId}`;
      overlay.classList.add("hidden");
      announcePresence();
      joinGroup("lobby");
    } catch (err) {
      showError(`Connection failed: ${err.message}`);
      connectBtn.disabled = false;
      connectBtn.textContent = "Connect";
      client = null;
    }
  });
  function announcePresence() {
    if (!client) return;
    const presenceId = new ActorID(myUsername, "PresenceActor", appNs, leaderNodeId).toString();
    client.tell(presenceId, "online", { actor_id: myActorId }).catch(() => {
    });
  }
  function handleIncomingMessage(from, msgType, payload) {
    const p = payload;
    if (msgType === "chat_message") {
      const roomId = p["room_id"] ?? "";
      const senderActorId = p["sender"] ?? from;
      const text3 = p["text"] ?? "";
      let senderName = p["sender_username"] ?? senderActorId;
      if (senderName === senderActorId) {
        try {
          senderName = ActorID.parse(senderActorId).name;
        } catch {
        }
      }
      const convId = `group:${roomId}`;
      let conv = conversations.get(convId);
      if (!conv) {
        conv = makeGroupConv(roomId);
        conversations.set(convId, conv);
        renderSidebar();
      }
      const isDup = senderName === myUsername && conv.messages.length > 0 && conv.messages[conv.messages.length - 1].text === text3 && conv.messages[conv.messages.length - 1].sender === myUsername;
      if (!isDup) {
        const entry = { sender: senderName, text: text3, mine: senderName === myUsername, time: nowTime() };
        conv.messages.push(entry);
        if (activeConvId === convId) appendMsgToPane(entry);
        else bumpBadge(convId);
      }
      return;
    }
    if (msgType === "dm_message") {
      const senderActorId = p["sender"] ?? from;
      const text3 = p["text"] ?? "";
      let senderName = senderActorId;
      try {
        senderName = ActorID.parse(senderActorId).name;
      } catch {
      }
      const peer = senderName === myUsername ? p["to"] ?? "" : senderName;
      const convId = dmConvId(peer);
      let conv = conversations.get(convId);
      if (!conv) {
        conv = makeDmConv(peer, senderActorId);
        conversations.set(convId, conv);
        renderSidebar();
      }
      const entry = { sender: senderName, text: text3, mine: senderName === myUsername, time: nowTime() };
      conv.messages.push(entry);
      if (activeConvId === convId) appendMsgToPane(entry);
      else bumpBadge(convId);
      return;
    }
    if (msgType === "presence_update") {
      const username = p["username"] ?? "";
      const online = p["online"] ?? false;
      const actorId = p["actor_id"] ?? "";
      if (username && username !== myUsername) {
        knownUsers.set(username, { online, actorId });
        renderSidebar();
      }
      return;
    }
    if (msgType === "member_joined" || msgType === "member_left") {
      const roomId = p["room_id"] ?? "";
      const members = p["members"] ?? [];
      const memberInfo = p["member_info"] ?? {};
      const convId = `group:${roomId}`;
      const conv = conversations.get(convId);
      if (conv && conv.kind === "group") {
        conv.members = members;
        for (const [actorId, uname] of Object.entries(memberInfo)) {
          if (uname !== myUsername) {
            knownUsers.set(uname, { online: true, actorId });
          }
        }
        renderSidebar();
        if (activeConvId === convId) updateChatHeader();
      }
    }
  }
  function makeGroupConv(roomName) {
    return {
      kind: "group",
      id: `group:${roomName}`,
      name: roomName,
      actorId: new ActorID(roomName, "ChatRoomActor", appNs, leaderNodeId).toString(),
      members: [],
      messages: [],
      joined: false
    };
  }
  function makeDmConv(peer, peerActorId) {
    return { kind: "dm", id: dmConvId(peer), peer, peerActorId, messages: [] };
  }
  function dmConvId(peer) {
    return `dm:${peer}`;
  }
  async function joinGroup(roomName) {
    if (!client) return;
    const convId = `group:${roomName}`;
    let conv = conversations.get(convId);
    if (!conv) {
      const c = makeGroupConv(roomName);
      conversations.set(convId, c);
      conv = c;
    }
    try {
      const resp = await client.ask(conv.actorId, "join", { actor_id: myActorId, username: myUsername }, 1e4);
      if (resp.error) throw new Error(resp.error);
      conv.joined = true;
      conv.members = resp.members ?? [];
      const memberInfo = resp.member_info ?? {};
      for (const [actorId, uname] of Object.entries(memberInfo)) {
        if (uname !== myUsername) {
          knownUsers.set(uname, { online: true, actorId });
        }
      }
      conv.messages = [];
      for (const h of resp.history ?? []) {
        const senderName = h.sender ?? h.senderActorId;
        conv.messages.push({ sender: senderName, text: h.text, mine: senderName === myUsername, time: nowTime() });
      }
      conv.messages.push({ sender: "system", text: `You joined #${roomName}`, mine: true, time: nowTime() });
      renderSidebar();
      selectConversation(convId);
    } catch (err) {
      showGroupError(`Failed to join ${roomName}: ${err.message}`);
    }
  }
  function showGroupError(msg) {
    groupError.textContent = msg;
    groupError.style.display = "block";
  }
  newGroupBtn.addEventListener("click", () => {
    groupError.style.display = "none";
    groupNameInput.value = "";
    groupModal.classList.remove("hidden");
    groupNameInput.focus();
  });
  groupCancel.addEventListener("click", () => groupModal.classList.add("hidden"));
  groupConfirm.addEventListener("click", async () => {
    const name = groupNameInput.value.trim();
    if (!name) {
      showGroupError("Group name required");
      return;
    }
    groupModal.classList.add("hidden");
    await joinGroup(name);
  });
  groupNameInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") groupConfirm.click();
  });
  function selectConversation(convId) {
    activeConvId = convId;
    renderChatArea();
    renderSidebar();
  }
  function renderSidebar() {
    const q = searchInput.value.toLowerCase();
    groupsList.innerHTML = "";
    for (const [id, conv] of conversations) {
      if (conv.kind !== "group") continue;
      if (q && !conv.name.toLowerCase().includes(q)) continue;
      const el = document.createElement("div");
      el.className = `conv-item${id === activeConvId ? " active" : ""}`;
      el.innerHTML = `
      <div class="avatar av-group">#</div>
      <div class="conv-info">
        <div class="conv-name">${escHtml(conv.name)}</div>
        <div class="conv-sub">${conv.members.length} member${conv.members.length !== 1 ? "s" : ""}${conv.joined ? "" : " \xB7 not joined"}</div>
      </div>`;
      el.addEventListener("click", () => {
        if (!conv.joined) joinGroup(conv.name);
        else selectConversation(id);
      });
      groupsList.appendChild(el);
    }
    usersList.innerHTML = "";
    const allUsers = /* @__PURE__ */ new Set();
    for (const name of knownUsers.keys()) allUsers.add(name);
    for (const [, conv] of conversations) {
      if (conv.kind === "group") {
        for (const m of conv.members) {
          try {
            const n = ActorID.parse(m).name;
            if (n !== myUsername) allUsers.add(n);
          } catch {
          }
        }
      }
    }
    for (const uname of Array.from(allUsers).sort()) {
      if (q && !uname.toLowerCase().includes(q)) continue;
      const info = knownUsers.get(uname);
      const dmId = dmConvId(uname);
      const el = document.createElement("div");
      el.className = `conv-item${dmId === activeConvId ? " active" : ""}`;
      el.innerHTML = `
      <div class="avatar av-user">${escHtml(initials(uname))}</div>
      <div class="conv-info">
        <div class="conv-name">${escHtml(uname)}</div>
        <div class="conv-sub">${info?.online ? "Online" : "Offline"}</div>
      </div>
      <div class="${info?.online ? "online-dot" : "offline-dot"}"></div>`;
      el.addEventListener("click", () => openDm(uname));
      usersList.appendChild(el);
    }
  }
  searchInput.addEventListener("input", renderSidebar);
  function openDm(peer) {
    const convId = dmConvId(peer);
    if (!conversations.has(convId)) {
      const info = knownUsers.get(peer);
      const peerActorId = info?.actorId ?? new ActorID(peer, "ChatClient", appNs, stableNodeId(peer)).toString();
      conversations.set(convId, makeDmConv(peer, peerActorId));
    }
    selectConversation(convId);
  }
  function renderChatArea() {
    if (!activeConvId) {
      chatArea.innerHTML = "";
      chatArea.appendChild(noChat);
      return;
    }
    const conv = conversations.get(activeConvId);
    if (!conv) return;
    chatArea.innerHTML = `
    <div id="chat-header" style="background:#075e54;color:white;padding:10px 16px;display:flex;align-items:flex-start;gap:12px;flex-shrink:0">
      <div class="ch-avatar">${conv.kind === "group" ? "#" : escHtml(initials(conv.kind === "dm" ? conv.peer : conv.name))}</div>
      <div style="flex:1;min-width:0">
        <div style="font-size:15px;font-weight:600">${conv.kind === "group" ? "#" + escHtml(conv.name) : escHtml(conv.peer)}</div>
        <div style="font-size:11px;opacity:.8;margin-top:2px" id="chat-sub"></div>
        ${conv.kind === "group" ? `<div id="members-chips" style="display:flex;flex-wrap:wrap;gap:4px;margin-top:5px"></div>` : ""}
      </div>
      ${conv.kind === "group" && !conv.joined ? `<button onclick="window.__joinGroup && window.__joinGroup('${escHtml(conv.name)}')" style="background:rgba(255,255,255,.2);border:none;color:white;border-radius:5px;padding:4px 10px;font-size:12px;cursor:pointer">Join</button>` : ""}
    </div>
    <div id="messages" style="flex:1;overflow-y:auto;padding:12px 16px;display:flex;flex-direction:column;gap:6px;background:#e5ddd5"></div>
    <div id="input-row" style="background:white;padding:8px 12px;display:flex;gap:8px;border-top:1px solid #ddd;flex-shrink:0">
      <input id="msg-input" type="text" placeholder="Type a message\u2026" style="flex:1;border:1px solid #ccc;border-radius:20px;padding:8px 14px;font-size:14px;outline:none" ${client ? "" : "disabled"} />
      <button id="send-btn" ${client ? "" : "disabled"} style="background:#075e54;color:white;border:none;border-radius:50%;width:36px;height:36px;font-size:17px;cursor:pointer;display:flex;align-items:center;justify-content:center;padding:0;flex-shrink:0">\u27A4</button>
    </div>`;
    const msgsDiv = chatArea.querySelector("#messages");
    const newMsgInput = chatArea.querySelector("#msg-input");
    const newSendBtn = chatArea.querySelector("#send-btn");
    for (const entry of conv.messages) {
      msgsDiv.appendChild(buildMsgEl(entry));
    }
    msgsDiv.scrollTop = msgsDiv.scrollHeight;
    updateChatHeader();
    newSendBtn.addEventListener("click", () => sendCurrentMessage(newMsgInput));
    newMsgInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        sendCurrentMessage(newMsgInput);
      }
    });
    newMsgInput.focus();
    window["__joinGroup"] = (n) => joinGroup(n);
  }
  function updateChatHeader() {
    if (!activeConvId) return;
    const conv = conversations.get(activeConvId);
    if (!conv) return;
    const sub = chatArea.querySelector("#chat-sub");
    const chips = chatArea.querySelector("#members-chips");
    if (conv.kind === "group") {
      if (sub) sub.textContent = `${conv.members.length} member${conv.members.length !== 1 ? "s" : ""}`;
      if (chips) {
        chips.innerHTML = "";
        for (const m of conv.members) {
          let n = m;
          try {
            n = ActorID.parse(m).name;
          } catch {
          }
          const sp = document.createElement("span");
          sp.className = "chip";
          sp.textContent = n;
          sp.style.cssText = "background:rgba(255,255,255,.2);border-radius:10px;padding:2px 8px;font-size:11px;cursor:pointer";
          sp.title = "Open DM";
          sp.addEventListener("click", () => openDm(n));
          chips.appendChild(sp);
        }
      }
    } else {
      const info = knownUsers.get(conv.peer);
      if (sub) sub.textContent = info?.online ? "Online" : "Offline";
    }
  }
  function buildMsgEl(entry) {
    const el = document.createElement("div");
    if (entry.sender === "system") {
      el.className = "msg system";
      el.textContent = entry.text;
      el.style.cssText = "align-self:center;background:rgba(255,255,255,.7);color:#666;font-size:11px;border-radius:12px;padding:3px 12px";
      return el;
    }
    el.className = `msg ${entry.mine ? "mine" : "theirs"}`;
    el.style.cssText = `max-width:68%;padding:7px 11px;border-radius:8px;font-size:14px;line-height:1.4;word-break:break-word;${entry.mine ? "align-self:flex-end;background:#dcf8c6;border-bottom-right-radius:2px" : "align-self:flex-start;background:white;border-bottom-left-radius:2px;box-shadow:0 1px 2px rgba(0,0,0,.1)"}`;
    el.innerHTML = `
    ${!entry.mine ? `<div style="font-size:11px;font-weight:600;color:#075e54;margin-bottom:2px">${escHtml(entry.sender)}</div>` : ""}
    <div>${escHtml(entry.text)}</div>
    <div style="font-size:10px;color:#aaa;text-align:right;margin-top:2px">${entry.time}</div>`;
    return el;
  }
  function appendMsgToPane(entry) {
    const msgsDiv = chatArea.querySelector("#messages");
    if (!msgsDiv) return;
    msgsDiv.appendChild(buildMsgEl(entry));
    msgsDiv.scrollTop = msgsDiv.scrollHeight;
  }
  function bumpBadge(_convId) {
    renderSidebar();
  }
  function sendCurrentMessage(input) {
    const text3 = input.value.trim();
    if (!text3 || !client || !activeConvId) return;
    input.value = "";
    const conv = conversations.get(activeConvId);
    if (!conv) return;
    if (conv.kind === "group") {
      client.tell(conv.actorId, "send", { sender_actor_id: myActorId, text: text3 }).catch((err) => {
        appendMsgToPane({ sender: "system", text: `Send failed: ${err.message}`, mine: false, time: nowTime() });
      });
    } else {
      const dmEntry = { sender: myUsername, text: text3, mine: true, time: nowTime() };
      conv.messages.push(dmEntry);
      appendMsgToPane(dmEntry);
      client.tell(conv.peerActorId, "dm_message", { sender: myActorId, text: text3, to: conv.peer }).catch((err) => {
        appendMsgToPane({ sender: "system", text: `DM failed: ${err.message}`, mine: false, time: nowTime() });
      });
    }
  }
  discBtn.addEventListener("click", async () => {
    if (!client) return;
    for (const [, conv] of conversations) {
      if (conv.kind === "group" && conv.joined) {
        client.ask(conv.actorId, "leave", { actor_id: myActorId }, 3e3).catch(() => {
        });
      }
    }
    await client.disconnect();
    client = null;
    conversations.clear();
    knownUsers.clear();
    activeConvId = null;
    chatArea.innerHTML = "";
    chatArea.appendChild(noChat);
    overlay.classList.remove("hidden");
    connectBtn.disabled = false;
    connectBtn.textContent = "Connect";
    hideError();
  });
})();
