// node_modules/@plexspaces/sdk/dist/actor.js
import { log as hostLog } from "plexspaces:actor/host-logging@0.1.0";

// node_modules/@plexspaces/sdk/dist/decorators.js
var ACTOR_METADATA = /* @__PURE__ */ Symbol.for("plexspaces.actor.metadata");
var explicitBehavior = /* @__PURE__ */ new WeakSet();
var appliedStatics = /* @__PURE__ */ new WeakSet();
function cloneMetadata(source) {
  const copy = {
    ...source,
    facets: [...source.facets],
    handlers: Object.fromEntries(Object.entries(source.handlers).map(([k, h]) => [k, { ...h, msgTypes: [...h.msgTypes] }])),
    signalHandlers: { ...source.signalHandlers },
    queryHandlers: { ...source.queryHandlers }
  };
  if (source.fsmStates !== void 0)
    copy.fsmStates = [...source.fsmStates];
  if (explicitBehavior.has(source))
    explicitBehavior.add(copy);
  return copy;
}
function ensureMetadata(target) {
  const ctor = typeof target === "function" ? target : target.constructor;
  if (Object.prototype.hasOwnProperty.call(ctor, ACTOR_METADATA)) {
    return Reflect.get(ctor, ACTOR_METADATA);
  }
  const inherited = Reflect.get(ctor, ACTOR_METADATA);
  const created = inherited ? cloneMetadata(inherited) : {
    behaviorType: "GenServer",
    facets: [],
    handlers: {},
    signalHandlers: {},
    queryHandlers: {}
  };
  Reflect.set(ctor, ACTOR_METADATA, created);
  return created;
}
function recordFsm(target, states, initial) {
  const metadata = ensureMetadata(target);
  if (states !== void 0)
    metadata.fsmStates = [...states];
  if (initial !== void 0)
    metadata.fsmInitial = initial;
}
function applyStaticFsm(ctor) {
  if (appliedStatics.has(ctor))
    return;
  const statics = ctor;
  if (statics.FSM_STATES === void 0 && statics.FSM_INITIAL === void 0)
    return;
  const metadata = ensureMetadata(ctor);
  if (metadata.behaviorType !== "GenStateMachine") {
    if (explicitBehavior.has(metadata)) {
      const name = ctor.name ?? "<anonymous>";
      throw new Error(`${name} declares FSM_STATES/FSM_INITIAL but is decorated as ${metadata.behaviorType}; use @fsm_actor or drop the decorator`);
    }
    metadata.behaviorType = "GenStateMachine";
  }
  appliedStatics.add(ctor);
  recordFsm(ctor, metadata.fsmStates === void 0 ? statics.FSM_STATES : void 0, metadata.fsmInitial === void 0 ? statics.FSM_INITIAL : void 0);
}
function getActorDefinition(target) {
  const ctor = typeof target === "function" ? target : target.constructor;
  return Reflect.get(ctor, ACTOR_METADATA);
}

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
function actorLog(level, location, message, extra) {
  try {
    if (typeof hostLog === "function") {
      const entry = extra ? `[${location}] ${message} ${extra}` : `[${location}] ${message}`;
      hostLog(level, entry);
    }
  } catch {
  }
}
var PlexSpacesActor = class {
  constructor() {
    this.cachedStateJson = null;
    applyStaticFsm(this.constructor);
    this.state = this.getDefaultState();
    this.cachedStateJson = null;
  }
  /** Optional: called from init() with parsed config. Override to apply config to state. */
  onInit(_config) {
  }
  /**
   * WIT `init(config: payload) -> result<_, actor-error>`.
   * Success: return (unit). Failure: throw (jco maps throws to `err` for function-return `result`).
   */
  init(configJson) {
    try {
      const text3 = decodeWitPayloadUtf8(configJson);
      const config = text3.trim() ? JSON.parse(text3) : {};
      this.onInit(config);
      this.cachedStateJson = null;
    } catch {
      throw new Error("ERROR:init failed");
    }
  }
  /**
   * WIT `handle(...) -> result<payload, actor-error>` (`payload` is `list<u8>` → `Uint8Array` in jco).
   * Dispatches by msgType for Workflow behavior (workflow_run, workflow_signal:name, workflow_query:name),
   * then by payload.op (or payload) to on<Op>(payload). Returns UTF-8 JSON bytes.
   * Uses iterative serializer to avoid WASM recursion.
   *
   * Workflow behavior (aligned with Rust Workflow trait and Python @workflow_actor):
   * - msgType "workflow_run" -> run(payload)
   * - msgType "workflow_signal:name" -> signal(name, payload)
   * - msgType "workflow_query:name" -> query(name, payload)
   */
  handle(_fromActor, msgType, payloadJson) {
    try {
      const text3 = decodeWitPayloadUtf8(payloadJson);
      const payload = text3.trim() ? JSON.parse(text3) : {};
      const definition = getActorDefinition(this);
      if (msgType === "workflow_run") {
        const runMethod = definition?.runHandler;
        const runFn = runMethod ? this[runMethod] : this.run;
        if (typeof runFn === "function") {
          const result = runFn.call(this, payload);
          this.cachedStateJson = null;
          return encodeWitPayloadUtf8(iterativeStringify(result ?? {}));
        }
      }
      if (msgType.startsWith("workflow_signal:")) {
        const name = msgType.slice("workflow_signal:".length).trim();
        const signalMethod = definition?.signalHandlers?.[name];
        const signalFn = signalMethod ? this[signalMethod] : this.signal;
        if (typeof signalFn === "function") {
          if (signalMethod) {
            signalFn.call(this, payload);
          } else {
            signalFn.call(this, name, payload);
          }
          this.cachedStateJson = null;
          return encodeWitPayloadUtf8("{}");
        }
      }
      if (msgType.startsWith("workflow_query:")) {
        const name = msgType.slice("workflow_query:".length).trim();
        const queryMethod = definition?.queryHandlers?.[name];
        const queryFn = queryMethod ? this[queryMethod] : this.query;
        if (typeof queryFn === "function") {
          const result = queryMethod ? queryFn.call(this, payload) : queryFn.call(this, name, payload);
          return encodeWitPayloadUtf8(iterativeStringify(result ?? {}));
        }
      }
      const opRaw = payload.message_type ?? payload.op ?? payload.msg_type;
      const op = typeof opRaw === "string" && opRaw ? opRaw : msgType;
      const decoratedMethod = this.resolveDecoratedHandler(op, definition);
      const opKey = typeof op === "string" ? this.capitalize(op) : "";
      const methodName = decoratedMethod ?? (opKey ? `on${opKey}` : "");
      const method = methodName && typeof this[methodName] === "function" ? this[methodName] : null;
      if (method) {
        let result;
        try {
          result = method.call(this, payload);
        } catch (handlerError) {
          const errorMsg = handlerError instanceof Error ? handlerError.message : String(handlerError);
          actorLog("error", "actor.ts:handle", `Handler ${methodName} failed`, errorMsg);
          throw new Error("ERROR:" + errorMsg);
        }
        this.cachedStateJson = null;
        try {
          return encodeWitPayloadUtf8(iterativeStringify(result ?? {}));
        } catch (jsonError) {
          const errorMsg = jsonError instanceof Error ? jsonError.message : String(jsonError);
          actorLog("error", "actor.ts:handle", "JSON serialization failed", errorMsg);
          throw new Error("ERROR:JSON serialization failed: " + errorMsg);
        }
      }
      actorLog("warn", "actor.ts:handle", "Unknown operation", String(op));
      return encodeWitPayloadUtf8(iterativeStringify({ error: "unknown_op", op: String(op) }));
    } catch (e) {
      const errorMsg = e instanceof Error ? e.message : String(e);
      actorLog("error", "actor.ts:handle", "Handle failed", errorMsg);
      if (e instanceof Error && errorMsg.startsWith("ERROR:")) {
        throw e;
      }
      throw new Error("ERROR:" + errorMsg);
    }
  }
  /** WIT `get-state() -> result<payload, actor-error>`. Returns JSON state as UTF-8 bytes. */
  getState() {
    if (this.cachedStateJson !== null) {
      return encodeWitPayloadUtf8(this.cachedStateJson);
    }
    try {
      const serialized = iterativeStringify(this.state);
      this.cachedStateJson = serialized;
      return encodeWitPayloadUtf8(serialized);
    } catch {
      return encodeWitPayloadUtf8("{}");
    }
  }
  /** WIT `set-state(state: payload) -> result<_, actor-error>`. */
  setState(stateJson) {
    try {
      const text3 = decodeWitPayloadUtf8(stateJson);
      if (text3.trim()) {
        this.state = JSON.parse(text3);
        this.cachedStateJson = null;
      }
    } catch {
      throw new Error("ERROR:set_state failed");
    }
  }
  capitalize(s) {
    if (!s)
      return "";
    return s.charAt(0).toUpperCase() + s.slice(1);
  }
  resolveDecoratedHandler(op, definition = getActorDefinition(this)) {
    if (!definition)
      return null;
    return definition.handlers[op]?.methodName ?? null;
  }
  /**
   * Serialize object to JSON string using fully iterative approach (zero recursion).
   *
   * jco componentize compiles JS to WASM (StarlingMonkey) with a tiny call stack.
   * Native JSON.stringify recurses per-element and per-nesting-level, hitting
   * stack limits with arrays of 2+ items. This iterative serializer uses a work
   * stack instead of recursive function calls.
   */
  json(obj) {
    return iterativeStringify(obj);
  }
  error(message) {
    return "ERROR:" + message;
  }
};
var WorkflowActor = class extends PlexSpacesActor {
};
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
function escapeStr(s) {
  let out = '"';
  for (let i = 0, len = s.length; i < len; i++) {
    const c = s.charCodeAt(i);
    if (c < 128) {
      const esc = ESCAPE_TABLE[c];
      if (esc) {
        out += esc;
      } else {
        out += String.fromCharCode(c);
      }
    } else {
      out += String.fromCharCode(c);
    }
  }
  out += '"';
  return out;
}
var TAG_VALUE = 0;
var TAG_LITERAL = 1;
function iterativeStringify(root) {
  const stackTags = [];
  const stackPayloads = [];
  let sp = 0;
  stackTags[0] = TAG_VALUE;
  stackPayloads[0] = root;
  sp = 1;
  const fragments = [];
  let fragCount = 0;
  while (sp > 0) {
    sp--;
    const tag = stackTags[sp];
    const payload = stackPayloads[sp];
    stackPayloads[sp] = null;
    if (tag === TAG_LITERAL) {
      fragments[fragCount++] = payload;
      continue;
    }
    if (payload === null || payload === void 0) {
      fragments[fragCount++] = "null";
      continue;
    }
    const t = typeof payload;
    if (t === "string") {
      fragments[fragCount++] = escapeStr(payload);
      continue;
    }
    if (t === "number") {
      fragments[fragCount++] = "" + payload;
      continue;
    }
    if (t === "boolean") {
      fragments[fragCount++] = payload ? "true" : "false";
      continue;
    }
    if (t === "function") {
      fragments[fragCount++] = "null";
      continue;
    }
    const obj = payload;
    const len = obj["length"];
    const isArr = typeof len === "number" && len >= 0 && len >>> 0 === len;
    if (isArr) {
      const arr = payload;
      const arrLen = arr.length;
      if (arrLen === 0) {
        fragments[fragCount++] = "[]";
        continue;
      }
      stackTags[sp] = TAG_LITERAL;
      stackPayloads[sp] = "]";
      sp++;
      for (let i = arrLen - 1; i >= 0; i--) {
        stackTags[sp] = TAG_VALUE;
        stackPayloads[sp] = arr[i];
        sp++;
        if (i > 0) {
          stackTags[sp] = TAG_LITERAL;
          stackPayloads[sp] = ",";
          sp++;
        }
      }
      stackTags[sp] = TAG_LITERAL;
      stackPayloads[sp] = "[";
      sp++;
      continue;
    }
    let keys = [];
    try {
      const allProps = Object.getOwnPropertyNames(obj);
      for (let i = 0; i < allProps.length; i++) {
        const k = allProps[i];
        const v = obj[k];
        if (v !== void 0 && typeof v !== "function") {
          keys.push(k);
        }
      }
    } catch {
      fragments[fragCount++] = "{}";
      continue;
    }
    if (keys.length === 0) {
      fragments[fragCount++] = "{}";
      continue;
    }
    stackTags[sp] = TAG_LITERAL;
    stackPayloads[sp] = "}";
    sp++;
    for (let i = keys.length - 1; i >= 0; i--) {
      stackTags[sp] = TAG_VALUE;
      stackPayloads[sp] = obj[keys[i]];
      sp++;
      stackTags[sp] = TAG_LITERAL;
      stackPayloads[sp] = escapeStr(keys[i]) + ":";
      sp++;
      if (i > 0) {
        stackTags[sp] = TAG_LITERAL;
        stackPayloads[sp] = ",";
        sp++;
      }
    }
    stackTags[sp] = TAG_LITERAL;
    stackPayloads[sp] = "{";
    sp++;
  }
  let result = "";
  for (let i = 0; i < fragCount; i++) {
    result += fragments[i];
  }
  return result;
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
    const bytes = new Uint8Array(enc3.encode(v));
    let inner = new Uint8Array([26]);
    inner = appendVarint(inner, bytes.length);
    inner = concatBytes(inner, bytes);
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
function utf8Valid(bytes) {
  try {
    new TextDecoder("utf-8", { fatal: true }).decode(bytes);
    return true;
  } catch {
    return false;
  }
}
function bytesToBase64Sync(bytes) {
  let bin = "";
  for (let i = 0; i < bytes.length; i++)
    bin += String.fromCharCode(bytes[i]);
  if (typeof btoa !== "undefined")
    return btoa(bin);
  const Buf = globalThis.Buffer;
  if (Buf)
    return Buf.from(bytes).toString("base64");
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
  const bytes = new Uint8Array(encoded.length);
  bytes.set(encoded);
  const tag = fieldNum << 3 | 2;
  let b = appendVarint(buf, tag);
  b = appendVarint(b, bytes.length);
  return concatBytes(b, bytes);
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
      const str = dec.decode(chunk);
      switch (fn_) {
        case 1:
          reg.objectId = str;
          break;
        case 5:
          reg.tenantId = str;
          break;
        case 6:
          reg.namespace = str;
          break;
        case 8:
          reg.grpcAddress = str;
          break;
        case 9:
          reg.objectCategory = str;
          break;
        case 10:
          (reg.capabilities ?? (reg.capabilities = [])).push(str);
          break;
        case 13:
          (reg.labels ?? (reg.labels = [])).push(str);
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
          reg.alias = str;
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

// node_modules/@plexspaces/sdk/dist/host.js
import { log as hostLog2, nowMs as hostNowMs } from "plexspaces:actor/host-logging@0.1.0";
import { send as hostSend, ask as hostAsk, selfId as hostSelfId, spawn as hostSpawn, stop as hostStop, link as hostLink, unlink as hostUnlink, monitor as hostMonitor, demonitor as hostDemonitor, sendAfter as hostSendAfter, pgJoin as hostPgJoin, pgLeave as hostPgLeave, pgMembers as hostPgMembers, pgBroadcast as hostPgBroadcast } from "plexspaces:actor/host-actor@0.1.0";
import { kvGet as hostKvGet, kvPut as hostKvPut, kvDelete as hostKvDelete, kvList as hostKvList, kvPutWithTtl as hostKvPutWithTtl, kvGetTtl as hostKvGetTtl, kvCas as hostKvCas, kvIncrement as hostKvIncrement, kvMultiGet as hostKvMultiGet, kvMultiPut as hostKvMultiPut, alarmSet as hostAlarmSet, alarmGet as hostAlarmGet, alarmDelete as hostAlarmDelete } from "plexspaces:actor/host-kv@0.1.0";
import { tsWrite as hostTsWrite, tsRead as hostTsRead, tsTake as hostTsTake, tsReadAll as hostTsReadAll } from "plexspaces:actor/host-ts@0.1.0";
import { lockAcquire as hostLockAcquire, lockRelease as hostLockRelease, lockRenew as hostLockRenew } from "plexspaces:actor/host-locks@0.1.0";
import { blobUpload as hostBlobUpload, blobDownload as hostBlobDownload, blobDelete as hostBlobDelete, blobList as hostBlobList } from "plexspaces:actor/host-blob@0.1.0";
import { poolCheckout as hostPoolCheckout, poolCheckin as hostPoolCheckin, poolGetMetrics as hostPoolGetMetrics } from "plexspaces:actor/host-pool@0.1.0";
import { createShardGroup as hostCreateShardGroup, bulkUpdateShardGroup as hostBulkUpdateShardGroup, mapShardGroup as hostMapShardGroup, broadcastShardGroup as hostBroadcastShardGroup, reduceShardGroup as hostReduceShardGroup, allReduceShardGroup as hostAllReduceShardGroup, barrierShardGroup as hostBarrierShardGroup, scatterGather as hostScatterGather, spawnActors as hostSpawnActors, applicationMetricsAdd as hostApplicationMetricsAdd, applicationGetMetrics as hostApplicationGetMetrics, applicationGetStatus as hostApplicationGetStatus } from "plexspaces:actor/host-shard@0.1.0";
import { httpFetch as hostHttpFetch } from "plexspaces:actor/host-http@0.1.0";
import * as hostDurability from "plexspaces:actor/host-durability@0.1.0";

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

// node_modules/@plexspaces/sdk/dist/host.js
import * as hostTasks from "plexspaces:actor/host-tasks@0.1.0";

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

// node_modules/@plexspaces/sdk/dist/host.js
import { channelSend as hostChannelSend, channelSendWithOptions as hostChannelSendWithOptions, channelReceive as hostChannelReceive, channelPublish as hostChannelPublish, channelSubscribe as hostChannelSubscribe, channelUnsubscribe as hostChannelUnsubscribe, channelAck as hostChannelAck, channelNack as hostChannelNack, channelCreate as hostChannelCreate, channelDelete as hostChannelDelete, channelDepth as hostChannelDepth } from "plexspaces:actor/channels@0.1.0";
import { outboxDispatch as hostOutboxDispatch, outboxStatus as hostOutboxStatus } from "plexspaces:actor/outbox@0.1.0";
import { register as hostRegistryRegister, unregister as hostRegistryUnregister, lookup as hostRegistryLookup, lookupByAlias as hostRegistryLookupByAlias, discover as hostRegistryDiscover, heartbeat as hostRegistryHeartbeat } from "plexspaces:actor/registry@0.1.0";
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
function bytesToBase64(bytes) {
  const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let result = "";
  const len = bytes.length;
  for (let i = 0; i < len; i += 3) {
    const b0 = bytes[i];
    const b1 = i + 1 < len ? bytes[i + 1] : 0;
    const b2 = i + 2 < len ? bytes[i + 2] : 0;
    result += chars[b0 >> 2] + chars[(b0 & 3) << 4 | b1 >> 4] + (i + 1 < len ? chars[(b1 & 15) << 2 | b2 >> 6] : "=") + (i + 2 < len ? chars[b2 & 63] : "=");
  }
  return result;
}
function base64ToBytes(b64) {
  const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  const clean = b64.replace(/=+$/, "");
  const len = clean.length;
  const bytes = new Uint8Array(Math.floor(len * 3 / 4));
  let pos = 0;
  for (let i = 0; i < len; i += 4) {
    const c0 = chars.indexOf(clean[i]);
    const c1 = chars.indexOf(clean[i + 1]);
    const c2 = i + 2 < len ? chars.indexOf(clean[i + 2]) : 0;
    const c3 = i + 3 < len ? chars.indexOf(clean[i + 3]) : 0;
    bytes[pos++] = c0 << 2 | c1 >> 4;
    if (i + 2 < len)
      bytes[pos++] = (c1 & 15) << 4 | c2 >> 2;
    if (i + 3 < len)
      bytes[pos++] = (c2 & 3) << 6 | c3;
  }
  return bytes.subarray(0, pos);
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
    const result = safeCall(hostPgJoin, group);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  /** Leave a named process group */
  leave(group) {
    const result = safeCall(hostPgLeave, group);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  /** Get members of a process group */
  members(group) {
    const raw = safeCall(hostPgMembers, group);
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
    const result = safeCall(hostPgBroadcast, group, msgType, payloadBytes);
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
    const result = safeCall(hostRegistryRegister, reqBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  /**
   * Unregister an object from the registry.
   */
  unregister(objectId, objectType, tenantId, namespace) {
    const reqBytes = encodeUnregisterRequest(objectId, objectType, tenantId, namespace);
    const result = safeCall(hostRegistryUnregister, reqBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  /**
   * Look up an object by ID. Returns null if not found, throws on storage errors.
   */
  lookup(objectId, objectType, tenantId, namespace) {
    const reqBytes = encodeLookupRequest(objectId, objectType, tenantId, namespace);
    const raw = safeCall(hostRegistryLookup, reqBytes);
    if (typeof raw === "string" && raw.startsWith("ERROR:")) {
      throw new Error(raw);
    }
    if (!raw)
      return null;
    const bytes = raw instanceof Uint8Array ? raw : new Uint8Array(0);
    if (bytes.length === 0)
      return null;
    return decodeLookupResponse(bytes);
  }
  /**
   * Look up an object by alias (Orleans grain directory pattern).
   * Alias format: "{actor_type}:{name}:{namespace}:{tenant_id}"
   * Returns null if not found, throws on storage errors.
   */
  lookupByAlias(alias) {
    const raw = safeCall(hostRegistryLookupByAlias, alias);
    if (typeof raw === "string" && raw.startsWith("ERROR:")) {
      throw new Error(raw);
    }
    if (!raw)
      return null;
    const bytes = raw instanceof Uint8Array ? raw : new Uint8Array(0);
    if (bytes.length === 0)
      return null;
    return decodeLookupResponse(bytes);
  }
  /**
   * Discover one page of objects with optional filtering. The host caps a page (100 by
   * default, 1000 at most), so a page with `hasMore` set is incomplete: pass its
   * `nextPageToken` as `pageToken` for the next page, or use `discoverAll`.
   */
  discover(options = {}) {
    const reqBytes = encodeDiscoverRequest(options);
    const raw = safeCall(hostRegistryDiscover, reqBytes);
    if (typeof raw === "string" && raw.startsWith("ERROR:")) {
      throw new Error(raw);
    }
    const bytes = raw instanceof Uint8Array ? raw : new Uint8Array(0);
    return decodeDiscoverResponse(bytes);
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
    const result = safeCall(hostRegistryHeartbeat, reqBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
};
var KVStore = class {
  get(key) {
    if (typeof hostKvGet !== "function")
      return null;
    try {
      const v = decodeWitPayloadUtf8(hostKvGet(key));
      return v || null;
    } catch {
      return null;
    }
  }
  put(key, value) {
    if (typeof hostKvPut !== "function")
      return;
    try {
      hostKvPut(key, encodeWitPayloadUtf8(value));
    } catch {
    }
  }
  delete(key) {
    if (typeof hostKvDelete !== "function")
      return;
    try {
      hostKvDelete(key);
    } catch {
    }
  }
  list(prefix) {
    if (typeof hostKvList !== "function")
      return [];
    try {
      return hostKvList(prefix);
    } catch {
      return [];
    }
  }
  putWithTtl(key, value, ttlSeconds) {
    if (typeof hostKvPutWithTtl !== "function")
      return;
    hostKvPutWithTtl(key, encodeWitPayloadUtf8(value), BigInt(ttlSeconds));
  }
  getTtl(key) {
    if (typeof hostKvGetTtl !== "function")
      return 0;
    try {
      return Number(hostKvGetTtl(key));
    } catch {
      return 0;
    }
  }
  cas(key, expected, newValue) {
    if (typeof hostKvCas !== "function")
      return false;
    const expectedBytes = expected !== null ? encodeWitPayloadUtf8(expected) : new Uint8Array(0);
    return hostKvCas(key, expectedBytes, encodeWitPayloadUtf8(newValue));
  }
  increment(key, delta) {
    if (typeof hostKvIncrement !== "function")
      return 0;
    try {
      return Number(hostKvIncrement(key, BigInt(delta)));
    } catch {
      return 0;
    }
  }
  multiGet(keys) {
    if (typeof hostKvMultiGet !== "function")
      return keys.map(() => null);
    try {
      const keysJson = encodeWitPayloadUtf8(JSON.stringify(keys));
      const resultBytes = hostKvMultiGet(keysJson);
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
    if (typeof hostKvMultiPut !== "function")
      return;
    const encoded = {};
    for (const [k, v] of Object.entries(entries)) {
      encoded[k] = bytesToBase64(new TextEncoder().encode(v));
    }
    const entriesJson = encodeWitPayloadUtf8(JSON.stringify(encoded));
    hostKvMultiPut(entriesJson);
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
    if (typeof hostAlarmSet !== "function")
      return;
    hostAlarmSet(BigInt(timestampMs));
  }
  setIn(delayMs) {
    if (typeof hostNowMs !== "function")
      return;
    const now = Number(hostNowMs());
    this.set(now + delayMs);
  }
  get() {
    if (typeof hostAlarmGet !== "function")
      return 0;
    try {
      return Number(hostAlarmGet());
    } catch {
      return 0;
    }
  }
  delete() {
    if (typeof hostAlarmDelete !== "function")
      return;
    hostAlarmDelete();
  }
};
var LockClient = class {
  acquire(holderId, lockName, leaseDurationSecs, timeoutMs) {
    const result = hostLockAcquire(holderId, lockName, leaseDurationSecs, timeoutMs);
    if (typeof result === "string")
      throw new Error(result);
    return result;
  }
  release(lockId, holderId, lockVersion) {
    const result = hostLockRelease(lockId, holderId, lockVersion);
    if (typeof result === "string")
      throw new Error(result);
  }
  renew(lockId, holderId, lockVersion, leaseDurationSecs) {
    const result = hostLockRenew(lockId, holderId, lockVersion, leaseDurationSecs);
    if (typeof result === "string")
      throw new Error(result);
    return result;
  }
};
var BlobClient = class {
  upload(name, data, contentType) {
    const result = hostBlobUpload(name, data, contentType);
    if (typeof result !== "string" || result.startsWith("ERROR:"))
      throw new Error(String(result));
    return result;
  }
  download(blobId) {
    const result = hostBlobDownload(blobId);
    if (typeof result === "string")
      throw new Error(result);
    return result;
  }
  delete(blobId) {
    const result = hostBlobDelete(blobId);
    if (typeof result === "string")
      throw new Error(result);
  }
  list(prefix) {
    const result = hostBlobList(prefix);
    if (Array.isArray(result))
      return result;
    return [];
  }
};
var Channel = class {
  /** Send a message to a channel (queue semantics). Returns message ID. */
  send(channelName, msgType, payload) {
    const payloadBytes = encodeWitPayloadUtf8(payload !== void 0 ? JSON.stringify(payload) : "{}");
    const result = safeCall(hostChannelSend, "", channelName, msgType, payloadBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    return result;
  }
  /** Send with delay, TTL, and custom headers. Returns message ID. */
  sendWithOptions(channelName, msgType, payload, delayMs = 0, ttlMs = 0, headers) {
    const payloadBytes = encodeWitPayloadUtf8(payload !== void 0 ? JSON.stringify(payload) : "{}");
    const headersJson = JSON.stringify(headers ?? {});
    const result = safeCall(hostChannelSendWithOptions, "", channelName, msgType, payloadBytes, BigInt(delayMs), BigInt(ttlMs), headersJson);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    return result;
  }
  /** Receive one message from a channel. Returns null on timeout/empty. */
  receive(channelName, timeoutMs = 0) {
    const raw = safeCall(hostChannelReceive, "", channelName, BigInt(timeoutMs));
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
    const result = safeCall(hostChannelPublish, "", channelName, msgType, payloadBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    return result;
  }
  /** Subscribe to a channel (pub/sub). Returns subscription ID. */
  subscribe(channelName, filter = "") {
    const result = safeCall(hostChannelSubscribe, "", channelName, filter);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    return result;
  }
  /** Cancel a subscription by ID. */
  unsubscribe(subscriptionId) {
    const result = safeCall(hostChannelUnsubscribe, subscriptionId);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  /** Acknowledge successful processing (prevents redelivery). */
  ack(channelName, messageId) {
    const result = safeCall(hostChannelAck, "", channelName, messageId);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  /** Negative-acknowledge a message. requeue=true retries; false sends to dead-letter. */
  nack(channelName, messageId, requeue = true) {
    const result = safeCall(hostChannelNack, "", channelName, messageId, requeue);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  /** Create a channel if it does not exist. maxSize=0 means unbounded. */
  create(channelName, maxSize = 0, messageTtlMs = 0) {
    const result = safeCall(hostChannelCreate, "", channelName, maxSize, BigInt(messageTtlMs));
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  /** Delete a channel and all pending messages. */
  delete(channelName) {
    const result = safeCall(hostChannelDelete, "", channelName);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  /** Return the number of pending (unacked) messages in a channel. */
  depth(channelName) {
    const result = safeCall(hostChannelDepth, "", channelName);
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
    const result = safeCall(hostOutboxDispatch, ctx, dispatcherID, targetActorIDs, payload, messageType, idempotencyKey, conflictResolution);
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
    const result = safeCall(hostOutboxStatus, ctx, dispatcherID);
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
    this.durability = new Durability(hostDurability);
    this.tasks = new Tasks(hostTasks);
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
    const raw = safeCall(hostSend, to, msgType, payloadBytes);
    if (typeof raw !== "string") {
      return "";
    }
    return raw;
  }
  /** Send request and wait for response (request-reply) */
  ask(to, msgType, payload, timeoutMs = 5e3) {
    const payloadBytes = encodeWitPayloadUtf8(payload !== void 0 ? JSON.stringify(payload) : "");
    const raw = safeCall(hostAsk, to, msgType, payloadBytes, BigInt(timeoutMs));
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
    return safeCall(hostSelfId);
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
    const result = safeCall(hostSpawn, moduleRef, actorName, role, argsJson);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    return result;
  }
  /** Stop an actor gracefully */
  stop(actorId) {
    const result = safeCall(hostStop, actorId);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  // ========================================================================
  // Actor Linking & Monitoring
  // ========================================================================
  /** Bidirectional link */
  link(actorId) {
    const result = safeCall(hostLink, actorId);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  /** Remove bidirectional link */
  unlink(actorId) {
    const result = safeCall(hostUnlink, actorId);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  /** Monitor an actor (returns monitor reference) */
  monitor(actorId) {
    const result = safeCall(hostMonitor, actorId);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    return result;
  }
  /** Cancel a monitor */
  demonitor(monitorRef) {
    const result = safeCall(hostDemonitor, monitorRef);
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
    const raw = safeCall(hostSendAfter, BigInt(delayMs), msgType, payloadBytes);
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
    safeCall(hostLog2, level, message);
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
    const result = safeCall(hostNowMs);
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
    const r = safeCall(hostTsWrite, data);
    return typeof r === "string" ? r : "";
  }
  /** @internal */
  tsReadPayload(data) {
    return hostPayloadToBytes(safeCall(hostTsRead, data));
  }
  /** @internal */
  tsTakePayload(data) {
    return hostPayloadToBytes(safeCall(hostTsTake, data));
  }
  /** @internal */
  tsReadAllPayload(data) {
    return hostPayloadToBytes(safeCall(hostTsReadAll, data));
  }
  // ========================================================================
  // Elastic pool (checkout/checkin)
  // ========================================================================
  /**
   * Checkout an actor from a named pool. Returns handle { actor_id, pool_name, checkout_id } or null on failure.
   */
  poolCheckout(poolName, timeoutMs = 5e3) {
    const result = safeCall(hostPoolCheckout, poolName, BigInt(timeoutMs));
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
    const result = safeCall(hostPoolCheckin, poolName, actorId, checkoutId, healthy);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
  }
  /**
   * Get pool metrics (total_actors, available_actors, busy_actors, current_load, etc.). Returns null if not available.
   */
  poolGetMetrics(poolName) {
    const result = safeCall(hostPoolGetMetrics, poolName);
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
    const result = safeCall(hostCreateShardGroup, reqBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    const bytes = hostPayloadToBytes(result);
    if (bytes.length === 0)
      return { groupId: "", actorType: "", shardActorIds: [], shardCount: 0 };
    const decoded = decodeCreateShardGroupResponse(bytes);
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
    const result = safeCall(hostBulkUpdateShardGroup, reqBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    const bytes = hostPayloadToBytes(result);
    if (bytes.length === 0)
      return { updates_sent: 0, updates_succeeded: 0, updates_failed: 0, errors: [] };
    return decodeBulkUpdateShardGroupResponse(bytes);
  }
  mapShardGroup(request) {
    const wireReq = {
      group_id: request.groupId,
      map_function: request.mapFunction,
      timeout_ms: request.timeoutMs ?? 3e4,
      min_responses: request.minResponses ?? 0
    };
    const reqBytes = encodeMapShardGroupRequest(wireReq);
    const result = safeCall(hostMapShardGroup, reqBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    const bytes = hostPayloadToBytes(result);
    if (bytes.length === 0)
      return { shard_results: [] };
    return decodeMapShardGroupResponse(bytes);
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
    const result = safeCall(hostScatterGather, reqBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    const bytes = hostPayloadToBytes(result);
    if (bytes.length === 0)
      return { shardResponses: [] };
    const decoded = decodeScatterGatherResponse(bytes);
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
    const result = safeCall(hostBroadcastShardGroup, reqBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    const bytes = hostPayloadToBytes(result);
    if (bytes.length === 0)
      return { shard_responses: [] };
    return decodeBroadcastShardGroupResponse(bytes);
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
    const result = safeCall(hostReduceShardGroup, reqBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    const bytes = hostPayloadToBytes(result);
    if (bytes.length === 0)
      return { shard_responses: [] };
    return decodeReduceShardGroupResponse(bytes);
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
    const result = safeCall(hostAllReduceShardGroup, reqBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    const bytes = hostPayloadToBytes(result);
    if (bytes.length === 0)
      return { shard_responses: [] };
    return decodeAllReduceShardGroupResponse(bytes);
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
    const result = safeCall(hostBarrierShardGroup, reqBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    const bytes = hostPayloadToBytes(result);
    if (bytes.length === 0)
      return { shard_responses: [] };
    return decodeBarrierShardGroupResponse(bytes);
  }
  spawnActors(request) {
    const result = safeCall(hostSpawnActors, JSON.stringify(request));
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    return JSON.parse(result);
  }
  applicationMetricsAdd(applicationId, metrics) {
    const metricsBytes = encodeApplicationMetrics(metrics);
    const result = safeCall(hostApplicationMetricsAdd, applicationId, metricsBytes);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    const bytes = hostPayloadToBytes(result);
    if (bytes.length === 0)
      return {};
    try {
      return JSON.parse(new TextDecoder().decode(bytes));
    } catch {
      return {};
    }
  }
  applicationGetMetrics(applicationId, nodeId) {
    const result = safeCall(hostApplicationGetMetrics, applicationId, nodeId);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    const bytes = hostPayloadToBytes(result);
    if (bytes.length === 0)
      return {};
    return decodeApplicationMetrics(bytes);
  }
  applicationGetStatus(applicationId, nodeId) {
    const result = safeCall(hostApplicationGetStatus, applicationId, nodeId);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    const bytes = hostPayloadToBytes(result);
    if (bytes.length === 0)
      return { node_id: nodeId, node_address: "", application: null };
    return decodeGetApplicationStatusResponse(bytes);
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
    const result = safeCall(hostHttpFetch, linkName, method, pathAndQuery, reqWire);
    if (typeof result === "string" && result.startsWith("ERROR:")) {
      throw new Error(result);
    }
    const bytes = hostPayloadToBytes(result);
    if (bytes.length === 0) {
      return { status: 0, headers: {}, body: "" };
    }
    if (hostErrorPrefixBytes(bytes)) {
      throw new Error(new TextDecoder("utf-8", { fatal: false }).decode(bytes));
    }
    const asText = new TextDecoder("utf-8", { fatal: false }).decode(bytes);
    try {
      return JSON.parse(asText);
    } catch {
      return decodeHttpFetchResponseWire(bytes);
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

// node_modules/@plexspaces/sdk/dist/router.js
var ActorRouter = class {
  constructor(routes) {
    this.active = null;
    this.factories = routes;
  }
  /** WIT `init(config: payload) -> result<_, actor-error>` */
  init(configJson) {
    const text3 = decodeWitPayloadUtf8(configJson);
    const config = text3.trim() ? JSON.parse(text3) : {};
    const actorType = config.actor_type || "";
    const role = config.role || "";
    let factory = actorType ? this.factories[actorType] : void 0;
    if (!factory && role) {
      factory = this.factories[role];
    }
    if (!factory) {
      throw new Error(`ERROR: no actor registered for actor_type='${actorType}' role='${role}'`);
    }
    this.active = factory();
    this.active.init(text3);
  }
  /** WIT `handle(...) -> result<payload, actor-error>` */
  handle(fromActor, msgType, payloadJson) {
    if (!this.active) {
      return encodeWitPayloadUtf8('{"error":"no active actor (init not called)"}');
    }
    return this.active.handle(fromActor, msgType, payloadJson);
  }
  /** WIT `get-state() -> result<payload, actor-error>` */
  getState() {
    if (!this.active) {
      return encodeWitPayloadUtf8("{}");
    }
    return this.active.getState();
  }
  /** WIT `set-state(state: payload) -> result<_, actor-error>` */
  setState(stateJson) {
    if (!this.active) {
      throw new Error("ERROR: no active actor");
    }
    this.active.setState(stateJson);
  }
};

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

// multi_agent_coordination_actor.ts
function tsRegisterService(serviceType, actorId) {
  const existing = host.ts.read(["svc", serviceType, null]);
  if (!existing) {
    host.ts.write(["svc", serviceType, actorId]);
  }
}
function tsDiscoverService(serviceType) {
  const tup = host.ts.read(["svc", serviceType, null]);
  if (tup && tup.length >= 3) {
    return String(tup[2]);
  }
  return null;
}
function siblingActorTarget(role) {
  const discovered = tsDiscoverService(role);
  if (discovered) return discovered;
  const selfId = host.selfId();
  try {
    return ActorID.parse(selfId).withName(role).toString();
  } catch {
    return role;
  }
}
function generateId() {
  const ts = Date.now().toString(36);
  const rnd = Math.random().toString(36).slice(2, 8);
  return `${ts}-${rnd}`;
}
function fireAuditEvent(eventType, source, data) {
  try {
    host.processGroups.broadcast(
      "coordination-events",
      "coordination_event",
      { type: eventType, source, data, timestamp: host.nowMs() }
    );
  } catch {
  }
}
var ResearchAgent = class extends PlexSpacesActor {
  getDefaultState() {
    return { actorId: "", findingsGenerated: 0, tasksClaimed: 0 };
  }
  onInit(config) {
    const selfId = host.selfId();
    this.state.actorId = selfId;
    tsRegisterService("research", selfId);
    try {
      host.processGroups.join("coordination-events");
    } catch {
    }
  }
  onResearch(payload) {
    const topic = String(payload.topic || "general security");
    const feedback = payload.feedback ? String(payload.feedback) : null;
    const depth = Number(payload.depth || 1);
    const words = topic.split(/\s+/).length;
    let confidence = Math.min(0.3 + words * 0.08 + depth * 0.1, 0.95);
    if (feedback) {
      confidence = Math.min(confidence + 0.2, 0.98);
    }
    const findingId = `finding-${generateId()}`;
    const content = feedback ? `Refined analysis of ${topic}: ${feedback}. Updated assessment with higher confidence.` : `Security analysis of ${topic}: identified ${words} key areas requiring review. Potential vulnerabilities detected in input validation and access control.`;
    const ts = host.nowMs();
    host.ts.write(["finding", findingId, topic, content, confidence, ts]);
    this.state.findingsGenerated++;
    fireAuditEvent("finding_written", this.state.actorId, { finding_id: findingId, topic });
    return { finding_id: findingId, content, confidence };
  }
  onPrepare_tasks(payload) {
    const count = Number(payload.count || 5);
    const prefix = String(payload.prefix || "test");
    const runId = generateId();
    const batchKey = `${prefix}-${runId}`;
    const taskIds = [];
    for (let i = 0; i < count; i++) {
      const taskId = `${batchKey}-${i}`;
      host.ts.write(["dtask", batchKey, taskId, "pending", `Task ${i}: investigate area ${i}`, i + 1]);
      taskIds.push(taskId);
    }
    return { tasks_written: count, task_ids: taskIds, batch_key: batchKey };
  }
  onClaim_task(payload) {
    const batchKey = payload.batch_key ? String(payload.batch_key) : null;
    const claimed = batchKey ? host.ts.take(["dtask", batchKey, null, "pending", null, null]) : host.ts.take(["dtask", null, null, "pending", null, null]);
    if (claimed && claimed.length >= 5) {
      this.state.tasksClaimed++;
      const taskId = String(claimed[2]);
      const description = String(claimed[4]);
      fireAuditEvent("task_claimed", this.state.actorId, { task_id: taskId });
      return { task_id: taskId, description, claimed: true };
    }
    return { task: null, claimed: false };
  }
  onGet_stats(_payload) {
    return {
      findings_generated: this.state.findingsGenerated,
      tasks_claimed: this.state.tasksClaimed
    };
  }
};
var AnalysisAgent = class extends PlexSpacesActor {
  getDefaultState() {
    return { actorId: "", analysesPerformed: 0 };
  }
  onInit(config) {
    const selfId = host.selfId();
    this.state.actorId = selfId;
    tsRegisterService("analysis", selfId);
    try {
      host.processGroups.join("coordination-events");
    } catch {
    }
  }
  onAnalyze(payload) {
    const findings = host.ts.readAll(["finding", null, null, null, null, null]);
    if (findings.length === 0) {
      return { analysis_id: null, summary: "No findings available", severity: "none", finding_count: 0 };
    }
    const findingIds = [];
    const topics = [];
    let maxConfidence = 0;
    for (const f of findings) {
      if (f.length >= 5) {
        findingIds.push(String(f[1]));
        topics.push(String(f[2]));
        const conf = Number(f[4]) || 0;
        if (conf > maxConfidence) maxConfidence = conf;
      }
    }
    const uniqueTopics = [...new Set(topics)];
    let severity;
    if (maxConfidence > 0.8) severity = "critical";
    else if (maxConfidence > 0.6) severity = "high";
    else if (maxConfidence > 0.4) severity = "medium";
    else severity = "low";
    const analysisId = `analysis-${generateId()}`;
    const summary = `Cross-referenced ${findings.length} findings across ${uniqueTopics.length} topics. Areas: ${uniqueTopics.join(", ")}. Overall severity: ${severity}.`;
    host.ts.write(["analysis", analysisId, JSON.stringify(findingIds), summary, severity]);
    this.state.analysesPerformed++;
    fireAuditEvent("analysis_completed", this.state.actorId, {
      analysis_id: analysisId,
      finding_count: findings.length,
      severity
    });
    return { analysis_id: analysisId, summary, severity, finding_count: findings.length };
  }
  onGet_stats(_payload) {
    return { analyses_performed: this.state.analysesPerformed };
  }
};
var VerifierAgent = class extends PlexSpacesActor {
  getDefaultState() {
    return { actorId: "", verifications: 0, vetoesIssued: 0, votesCast: 0 };
  }
  onInit(config) {
    const selfId = host.selfId();
    this.state.actorId = selfId;
    tsRegisterService("verifier", selfId);
    try {
      host.processGroups.join("coordination-events");
    } catch {
    }
  }
  onVerify(payload) {
    const analysisId = String(payload.analysis_id || "unknown");
    const summary = String(payload.summary || "");
    const severity = String(payload.severity || "medium");
    const confidence = Number(payload.confidence ?? 0.5);
    this.state.verifications++;
    if (confidence < 0.3) {
      host.ts.write(["veto", analysisId, "Insufficient evidence: confidence below threshold", host.nowMs()]);
      this.state.vetoesIssued++;
      fireAuditEvent("veto_issued", this.state.actorId, { analysis_id: analysisId, confidence });
      return {
        approved: false,
        veto_issued: true,
        feedback: `Confidence ${confidence.toFixed(2)} is below 0.30 threshold. Provide stronger evidence.`
      };
    }
    return { approved: true, feedback: "Verified: evidence meets threshold", veto_issued: false };
  }
  onVote(payload) {
    const proposalId = String(payload.proposal_id || "unknown");
    const voterId = String(payload.voter_id || "anonymous");
    const analysis = payload.analysis || {};
    const severity = String(analysis.severity || "medium");
    let decision;
    if (severity === "critical" || severity === "high") {
      decision = "approve";
    } else if (severity === "medium") {
      const voterNum = parseInt(voterId.replace(/\D/g, ""), 10);
      decision = voterNum % 2 !== 0 ? "approve" : "reject";
    } else {
      decision = "reject";
    }
    host.ts.write(["vote", proposalId, voterId, decision, host.nowMs()]);
    this.state.votesCast++;
    fireAuditEvent("vote_cast", this.state.actorId, { proposal_id: proposalId, voter_id: voterId, decision });
    return { voter_id: voterId, decision };
  }
  onGet_stats(_payload) {
    return {
      verifications: this.state.verifications,
      vetoes_issued: this.state.vetoesIssued,
      votes_cast: this.state.votesCast
    };
  }
};
var SynthesizerAgent = class extends PlexSpacesActor {
  getDefaultState() {
    return { actorId: "", synthesesPerformed: 0 };
  }
  onInit(config) {
    const selfId = host.selfId();
    this.state.actorId = selfId;
    tsRegisterService("synthesizer", selfId);
    try {
      host.processGroups.join("coordination-events");
    } catch {
    }
  }
  onSynthesize(payload) {
    const analyses = host.ts.readAll(["analysis", null, null, null, null]);
    let includedCount = 0;
    let vetoedCount = 0;
    const reportParts = [];
    for (const a of analyses) {
      if (a.length < 5) continue;
      const aId = String(a[1]);
      const summary = String(a[3]);
      const severity = String(a[4]);
      const veto = host.ts.read(["veto", aId, null, null]);
      if (veto) {
        vetoedCount++;
        continue;
      }
      includedCount++;
      reportParts.push(`[${severity.toUpperCase()}] ${summary}`);
    }
    const allVetoes = host.ts.readAll(["veto", null, null, null]);
    if (allVetoes.length > vetoedCount) {
      vetoedCount = allVetoes.length;
    }
    const report = reportParts.length > 0 ? `Security Audit Report
${"=".repeat(40)}
${reportParts.join("\n\n")}

Total findings included: ${includedCount}, vetoed: ${vetoedCount}` : `No unvetoed analyses available. ${vetoedCount} analyses were vetoed.`;
    this.state.synthesesPerformed++;
    fireAuditEvent("synthesis_completed", this.state.actorId, { included_count: includedCount, vetoed_count: vetoedCount });
    return {
      report,
      included_count: includedCount,
      vetoed_count: vetoedCount,
      timestamp: host.nowMs()
    };
  }
  onGet_stats(_payload) {
    return { syntheses_performed: this.state.synthesesPerformed };
  }
};
var BenchmarkAgent = class extends PlexSpacesActor {
  getDefaultState() {
    return { actorId: "", lastResults: [] };
  }
  onInit(config) {
    this.state.actorId = host.selfId();
  }
  onRun_pattern_benchmark(payload) {
    const pattern = String(payload.pattern || "blackboard");
    const iterations = Number(payload.iterations || 10);
    const result = this.benchmarkPattern(pattern, iterations);
    return result;
  }
  onRun_all_benchmarks(payload) {
    const iterations = Number(payload.iterations || 10);
    const patterns = [
      "blackboard",
      "scatter_gather",
      "generator_verifier",
      "pipeline",
      "pubsub",
      "voting",
      "task_delegation",
      "veto",
      "barrier",
      "capability_discovery"
    ];
    const results = [];
    for (const p of patterns) {
      results.push(this.benchmarkPattern(p, iterations));
    }
    this.state.lastResults = results;
    return { results, pattern_count: patterns.length };
  }
  onGet_results(_payload) {
    return { results: this.state.lastResults };
  }
  benchmarkPattern(pattern, iterations) {
    const timings = [];
    for (let i = 0; i < iterations; i++) {
      const start = host.nowMs();
      this.runPatternIteration(pattern, i);
      const elapsed = host.nowMs() - start;
      timings.push(elapsed);
    }
    timings.sort((a, b) => a - b);
    const sum = timings.reduce((s, t) => s + t, 0);
    const avg = sum / timings.length;
    const min = timings[0] || 0;
    const max = timings[timings.length - 1] || 0;
    const p50 = timings[Math.floor(timings.length * 0.5)] || 0;
    const p95 = timings[Math.floor(timings.length * 0.95)] || 0;
    const tps = avg > 0 ? Math.round(1e3 / avg) : 0;
    return { pattern, iterations, avg_ms: Math.round(avg * 100) / 100, min_ms: min, max_ms: max, p50_ms: p50, p95_ms: p95, tps };
  }
  runPatternIteration(pattern, i) {
    const tag = `bench-${pattern}-${i}`;
    switch (pattern) {
      case "blackboard": {
        host.ts.write(["bench", tag, "data", host.nowMs()]);
        host.ts.read(["bench", tag, null, null]);
        host.ts.take(["bench", tag, null, null]);
        break;
      }
      case "scatter_gather": {
        for (let s = 0; s < 3; s++) {
          host.ts.write(["sg", tag, `shard-${s}`, `result-${s}`, host.nowMs()]);
        }
        host.ts.readAll(["sg", tag, null, null, null]);
        for (let s = 0; s < 3; s++) {
          host.ts.take(["sg", tag, `shard-${s}`, null, null]);
        }
        break;
      }
      case "generator_verifier": {
        host.ts.write(["gv", tag, "draft", 0.5, host.nowMs()]);
        const draft = host.ts.read(["gv", tag, null, null, null]);
        if (draft) {
          host.ts.write(["gv", tag + "-v", "verified", 0.9, host.nowMs()]);
        }
        host.ts.take(["gv", tag, null, null, null]);
        host.ts.take(["gv", tag + "-v", null, null, null]);
        break;
      }
      case "pipeline": {
        host.ts.write(["pipe", tag, "stage1", "researched", host.nowMs()]);
        host.ts.write(["pipe", tag, "stage2", "analyzed", host.nowMs()]);
        host.ts.write(["pipe", tag, "stage3", "verified", host.nowMs()]);
        host.ts.readAll(["pipe", tag, null, null, null]);
        for (let s = 1; s <= 3; s++) {
          host.ts.take(["pipe", tag, `stage${s}`, null, null]);
        }
        break;
      }
      case "pubsub": {
        host.ts.write(["event", tag, "published", "test-data", host.nowMs()]);
        host.ts.readAll(["event", tag, null, null, null]);
        host.ts.take(["event", tag, null, null, null]);
        break;
      }
      case "voting": {
        for (let v = 0; v < 3; v++) {
          host.ts.write(["vote-bench", tag, `voter-${v}`, v % 2 === 0 ? "approve" : "reject", host.nowMs()]);
        }
        host.ts.readAll(["vote-bench", tag, null, null, null]);
        for (let v = 0; v < 3; v++) {
          host.ts.take(["vote-bench", tag, `voter-${v}`, null, null]);
        }
        break;
      }
      case "task_delegation": {
        host.ts.write(["td", tag, "pending", "benchmark task", host.nowMs()]);
        host.ts.take(["td", tag, "pending", null, null]);
        break;
      }
      case "veto": {
        host.ts.write(["veto-bench", tag, "test-reason", host.nowMs()]);
        host.ts.read(["veto-bench", tag, null, null]);
        host.ts.take(["veto-bench", tag, null, null]);
        break;
      }
      case "barrier": {
        for (let a = 0; a < 3; a++) {
          host.ts.write(["ready-bench", tag, `agent-${a}`, host.nowMs()]);
        }
        const ready = host.ts.readAll(["ready-bench", tag, null, null]);
        if (ready.length >= 3) {
          host.ts.write(["signal-bench", tag, "COMMIT", host.nowMs()]);
        }
        host.ts.take(["signal-bench", tag, null, null]);
        for (let a = 0; a < 3; a++) {
          host.ts.take(["ready-bench", tag, `agent-${a}`, null]);
        }
        break;
      }
      case "capability_discovery": {
        host.ts.write(["cap", tag, "capability-data", host.nowMs()]);
        host.ts.readAll(["cap", tag, null, null]);
        host.ts.take(["cap", tag, null, null]);
        break;
      }
    }
  }
};
var AuditEventAgent = class extends PlexSpacesActor {
  getDefaultState() {
    return { actorId: "", logCount: 0 };
  }
  onInit(config) {
    const selfId = host.selfId();
    this.state.actorId = selfId;
    tsRegisterService("audit", selfId);
    try {
      host.processGroups.join("coordination-events");
    } catch {
    }
  }
  onCoordination_event(payload) {
    this.state.logCount++;
    const entry = {
      seq: this.state.logCount,
      type: payload.type || "unknown",
      source: payload.source || "unknown",
      data: payload.data || {},
      timestamp: payload.timestamp || host.nowMs()
    };
    try {
      host.kv.put(`audit:${this.state.logCount}`, JSON.stringify(entry));
      host.kv.put("audit:count", String(this.state.logCount));
    } catch {
    }
    return { logged: true, seq: this.state.logCount };
  }
  onGet_audit_log(payload) {
    const limit = Number(payload.limit || 20);
    const entries = [];
    const countStr = host.kv.get("audit:count");
    const totalCount = countStr ? parseInt(countStr, 10) || 0 : this.state.logCount;
    const start = Math.max(1, totalCount - limit + 1);
    for (let i = start; i <= totalCount; i++) {
      const raw = host.kv.get(`audit:${i}`);
      if (raw) {
        try {
          entries.push(JSON.parse(raw));
        } catch {
        }
      }
    }
    return { entries, total_count: totalCount };
  }
  onGet_stats(_payload) {
    return { log_count: this.state.logCount };
  }
};
var VALID_TRANSITIONS = {
  idle: ["decomposing", "failed"],
  decomposing: ["researching", "failed"],
  researching: ["analyzing", "failed"],
  analyzing: ["verifying", "failed"],
  verifying: ["voting", "failed"],
  voting: ["synthesizing", "failed"],
  synthesizing: ["complete", "failed"],
  complete: ["idle", "failed"],
  failed: ["idle"]
};
var CoordinationFSM = class extends PlexSpacesActor {
  getDefaultState() {
    return { actorId: "", currentState: "idle", transitionsCount: 0 };
  }
  onInit(config) {
    this.state.actorId = host.selfId();
  }
  onTransition(payload) {
    const targetState = String(payload.target_state || "");
    const current = this.state.currentState;
    const allowed = VALID_TRANSITIONS[current] || ["failed"];
    if (allowed.includes(targetState)) {
      const previous = current;
      this.state.currentState = targetState;
      this.state.transitionsCount++;
      return { previous, current: targetState, valid: true };
    }
    return { previous: current, current, valid: false, error: `Invalid transition: ${current} -> ${targetState}` };
  }
  onGet_state(_payload) {
    return { current_state: this.state.currentState, transitions_count: this.state.transitionsCount };
  }
  onReset(_payload) {
    const previous = this.state.currentState;
    this.state.currentState = "idle";
    this.state.transitionsCount = 0;
    return { previous, current: "idle", reset: true };
  }
};
var CoordinatorWorkflow = class extends WorkflowActor {
  getDefaultState() {
    return {
      actorId: "",
      status: "idle",
      subtasks: 0,
      findings: 0,
      analyses: 0,
      vetoes: 0,
      votes: 0,
      iterations: 0,
      report: ""
    };
  }
  onInit(config) {
    const selfId = host.selfId();
    this.state.actorId = selfId;
    tsRegisterService("coordinator", selfId);
    try {
      host.processGroups.join("coordination-events");
    } catch {
    }
  }
  run(payload) {
    const task = String(payload.task || "security audit");
    this.state.status = "running";
    const fsmTarget = siblingActorTarget("coordination_fsm");
    const researchTarget = siblingActorTarget("research");
    const analysisTarget = siblingActorTarget("analysis");
    const verifierTarget = siblingActorTarget("verifier");
    const synthesizerTarget = siblingActorTarget("synthesizer");
    tsRegisterService("coordinator", this.state.actorId);
    try {
      host.ask(fsmTarget, "transition", { target_state: "decomposing" });
    } catch {
    }
    const domains = ["SQL injection and input validation", "Authentication bypass and JWT handling", "Cross-site scripting in templates"];
    this.state.subtasks = domains.length;
    for (let i = 0; i < domains.length; i++) {
      host.ts.write(["task", `wf-task-${i}`, "pending", domains[i], i + 1]);
    }
    fireAuditEvent("tasks_posted", this.state.actorId, { count: domains.length });
    try {
      host.ask(fsmTarget, "transition", { target_state: "researching" });
    } catch {
    }
    const researchResults = [];
    for (const domain of domains) {
      try {
        const result = host.ask(researchTarget, "research", { topic: domain, depth: 2 });
        researchResults.push(result);
        this.state.findings++;
      } catch {
        researchResults.push({ error: `research failed for ${domain}` });
      }
    }
    try {
      host.ask(fsmTarget, "transition", { target_state: "analyzing" });
    } catch {
    }
    let analysisResult = {};
    try {
      analysisResult = host.ask(analysisTarget, "analyze", {});
      this.state.analyses++;
    } catch {
    }
    try {
      host.ask(fsmTarget, "transition", { target_state: "verifying" });
    } catch {
    }
    let verified = false;
    const maxIterations = 3;
    for (let i = 0; i < maxIterations; i++) {
      this.state.iterations++;
      try {
        const verifyResult = host.ask(verifierTarget, "verify", {
          analysis_id: analysisResult.analysis_id || "unknown",
          summary: analysisResult.summary || "",
          severity: analysisResult.severity || "medium",
          confidence: 0.7
        });
        if (verifyResult.approved) {
          verified = true;
          break;
        }
        if (researchResults.length > 0) {
          try {
            const refined = host.ask(researchTarget, "research", {
              topic: domains[0],
              feedback: verifyResult.feedback,
              depth: 3
            });
            this.state.findings++;
            analysisResult = host.ask(analysisTarget, "analyze", {});
            this.state.analyses++;
          } catch {
            break;
          }
        }
      } catch {
        break;
      }
    }
    try {
      host.ask(fsmTarget, "transition", { target_state: "voting" });
    } catch {
    }
    const proposalId = `proposal-${generateId()}`;
    const voterIds = ["v1", "v2", "v3"];
    let approvals = 0;
    for (const vid of voterIds) {
      try {
        const voteResult = host.ask(verifierTarget, "vote", {
          proposal_id: proposalId,
          voter_id: vid,
          analysis: { severity: analysisResult.severity || "high" }
        });
        this.state.votes++;
        if (voteResult.decision === "approve") approvals++;
      } catch {
      }
    }
    const consensusReached = approvals > voterIds.length / 2;
    try {
      host.ask(fsmTarget, "transition", { target_state: "synthesizing" });
    } catch {
    }
    let synthesisResult = {};
    try {
      synthesisResult = host.ask(synthesizerTarget, "synthesize", {});
      this.state.vetoes = Number(synthesisResult.vetoed_count || 0);
    } catch {
    }
    this.state.report = String(synthesisResult.report || "synthesis unavailable");
    try {
      host.ask(fsmTarget, "transition", { target_state: "complete" });
    } catch {
    }
    this.state.status = "completed";
    fireAuditEvent("workflow_completed", this.state.actorId, {
      subtasks: this.state.subtasks,
      findings: this.state.findings,
      consensus: consensusReached
    });
    return {
      status: "completed",
      report: this.state.report,
      consensus_reached: consensusReached,
      metrics: {
        subtasks: this.state.subtasks,
        findings: this.state.findings,
        analyses: this.state.analyses,
        vetoes: this.state.vetoes,
        votes: this.state.votes,
        iterations: this.state.iterations,
        approvals
      }
    };
  }
  signal(name, data) {
    if (name === "cancel") {
      this.state.status = "cancelled";
      const fsmTarget = siblingActorTarget("coordination_fsm");
      try {
        host.ask(fsmTarget, "transition", { target_state: "failed" });
      } catch {
      }
      fireAuditEvent("workflow_cancelled", this.state.actorId, {});
    }
  }
  query(name, _params) {
    if (name === "progress") {
      return {
        status: this.state.status,
        subtasks: this.state.subtasks,
        findings: this.state.findings,
        analyses: this.state.analyses,
        vetoes: this.state.vetoes,
        votes: this.state.votes,
        iterations: this.state.iterations
      };
    }
    return { status: this.state.status };
  }
};
var router = new ActorRouter({
  coordinator: () => new CoordinatorWorkflow(),
  research: () => new ResearchAgent(),
  analysis: () => new AnalysisAgent(),
  verifier: () => new VerifierAgent(),
  synthesizer: () => new SynthesizerAgent(),
  benchmark: () => new BenchmarkAgent(),
  audit: () => new AuditEventAgent(),
  coordination_fsm: () => new CoordinationFSM()
});
var actor2 = {
  init: (configJson) => router.init(configJson),
  handle: (from, msgType, payloadJson) => router.handle(from, msgType, payloadJson),
  getState: () => router.getState(),
  setState: (stateJson) => router.setState(stateJson)
};
export {
  actor2 as actor
};
