// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Manual protobuf wire encoding/decoding for plexspaces.object_registry.v1
// request/response messages used by WIT host imports from WASM.
// Matches sdks/go/plexspaces/registry_proto_wire.go.
//
// Field numbers from proto/plexspaces/v1/registry/object_registry.proto.

import { appendVarint, appendLengthDelimited, concatBytes, readLengthDelimited, readVarint, skipField } from './proto-wire-common.js';

type WireU8 = Uint8Array<ArrayBuffer>;

const enc = new TextEncoder();
const dec = new TextDecoder();

function appendStringField(buf: WireU8, fieldNum: number, s: string): WireU8 {
  if (!s) return buf;
  const encoded = enc.encode(s);
  // Copy to an ArrayBuffer-backed Uint8Array to satisfy strict TS types.
  const bytes = new Uint8Array(encoded.length) as WireU8;
  bytes.set(encoded);
  const tag = fieldNum << 3 | 2;
  let b = appendVarint(buf, tag);
  b = appendVarint(b, bytes.length);
  return concatBytes(b, bytes);
}

function appendVarintField(buf: WireU8, fieldNum: number, v: number): WireU8 {
  const tag = fieldNum << 3; // wire type 0
  let b = appendVarint(buf, tag);
  return appendVarint(b, v);
}

// ObjectType enum values
export const ObjectType = {
  UNSPECIFIED: 0,
  ACTOR: 1,
  TUPLESPACE: 2,
  SERVICE: 3,
  VM: 4,
  APPLICATION: 5,
  WORKFLOW: 6,
  NODE: 7,
  PROCESS_GROUP: 8,
} as const;

export type ObjectTypeValue = typeof ObjectType[keyof typeof ObjectType];

function objectTypeToString(n: number): string {
  switch (n) {
    case 1: return 'actor';
    case 2: return 'tuplespace';
    case 3: return 'service';
    case 4: return 'vm';
    case 5: return 'application';
    case 6: return 'workflow';
    case 7: return 'node';
    case 8: return 'process_group';
    default: return '';
  }
}

// Maps a registration's object type name to its enum value; throws for empty or
// unknown names because the host refuses them.
function objectTypeFromString(s: string | undefined): number {
  switch (s) {
    case 'actor': case 'OBJECT_TYPE_ACTOR': return 1;
    case 'tuplespace': case 'OBJECT_TYPE_TUPLESPACE': return 2;
    case 'service': case 'OBJECT_TYPE_SERVICE': return 3;
    case 'vm': case 'OBJECT_TYPE_VM': return 4;
    case 'application': case 'OBJECT_TYPE_APPLICATION': return 5;
    case 'workflow': case 'OBJECT_TYPE_WORKFLOW': return 6;
    case 'node': case 'OBJECT_TYPE_NODE': return 7;
    case 'process_group': case 'OBJECT_TYPE_PROCESS_GROUP': return 8;
    default:
      throw new Error(s ? `registry: unknown object_type "${s}"` : 'registry: object_type is required');
  }
}

// Maps the HealthStatus proto enum to the lowercase names used by the other SDKs.
function healthStatusToString(n: number): string {
  switch (n) {
    case 0: return 'unknown';
    case 1: return 'healthy';
    case 2: return 'degraded';
    case 3: return 'dead';
    case 4: return 'starting';
    case 5: return 'stopping';
    default: return '';
  }
}

// Accepts only concrete ObjectType enum values (1..8).
function requireObjectType(n: number): number {
  if (n === 0) throw new Error('registry: object_type is required');
  if (!Number.isInteger(n) || n < 1 || n > 8) throw new Error(`registry: unknown object_type ${n}`);
  return n;
}

// Maps a health status name ("healthy" or "HEALTH_STATUS_HEALTHY") to its enum value;
// throws for unknown names because the host would silently match nothing.
function healthStatusFromString(s: string): number {
  switch (s) {
    case 'unknown': case 'HEALTH_STATUS_UNKNOWN': return 0;
    case 'healthy': case 'HEALTH_STATUS_HEALTHY': return 1;
    case 'degraded': case 'HEALTH_STATUS_DEGRADED': return 2;
    case 'dead': case 'HEALTH_STATUS_DEAD': return 3;
    case 'starting': case 'HEALTH_STATUS_STARTING': return 4;
    case 'stopping': case 'HEALTH_STATUS_STOPPING': return 5;
    default: throw new Error(`registry: unknown health_status "${s}"`);
  }
}

/**
 * A registered object. `objectType` is the lowercase name ("actor", "tuplespace",
 * "service", "vm", "application", "workflow", "node", "process_group") or the exact proto
 * name ("OBJECT_TYPE_ACTOR", ...); registrations returned by the host carry the lowercase
 * name. `createdAtMs`, `updatedAtMs` and `lastHeartbeatMs` are Unix epoch milliseconds
 * (the unit of every SDK time field, e.g. `host.ts` timestamps); the host sets them, Register
 * does not send them, and they are undefined when the host reported no value
 * (`lastHeartbeatMs` stays undefined until the object has sent a heartbeat).
 */
export interface ObjectRegistration {
  objectId: string;
  objectType: string;
  grpcAddress?: string;
  objectCategory?: string;
  tenantId?: string;
  namespace?: string;
  capabilities?: string[];
  labels?: string[];
  healthStatus?: string;
  createdAtMs?: number;
  updatedAtMs?: number;
  lastHeartbeatMs?: number;
  alias?: string;
}

/**
 * One page of a discover result. When `hasMore` is true the host holds more matches than
 * this page returned, so a caller that ignores it silently drops results; `nextPageToken`
 * fetches the next page. `totalCount` is the number of registrations in this page, not of all matches.
 */
export interface DiscoverPage {
  registrations: ObjectRegistration[];
  nextPageToken: string;
  hasMore: boolean;
  totalCount: number;
}

/**
 * Discover filters and paging position. `objectType` is a `RegistryObjectType` value
 * (0/undefined means no type filter). `healthStatus` and `healthStatuses` take the
 * lowercase names ("healthy", "degraded", "dead", "starting", "stopping", "unknown") or
 * the exact proto names ("HEALTH_STATUS_HEALTHY", ...); an object matches if its status
 * is in their union. `pageSize` 0 selects the host default (100; the host clamps a
 * larger value to 1000). `pageToken` is the previous page's `nextPageToken`.
 */
export interface DiscoverOptions {
  objectType?: number;
  objectCategory?: string;
  tenantId?: string;
  namespace?: string;
  capabilities?: string[];
  labels?: string[];
  healthStatus?: string;
  healthStatuses?: string[];
  pageSize?: number;
  pageToken?: string;
}

// ============================================================================
// ObjectRegistration encoder
// Field numbers: object_id=1, object_type=3, tenant_id=5, namespace=6,
//                grpc_address=8, object_category=9, capabilities=10 (repeated),
//                labels=13 (repeated), alias=18
// ============================================================================

function encodeObjectRegistration(reg: ObjectRegistration): WireU8 {
  let b: WireU8 = new Uint8Array(0) as WireU8;
  b = appendStringField(b, 1, reg.objectId);
  b = appendVarintField(b, 3, objectTypeFromString(reg.objectType));
  if (reg.tenantId) b = appendStringField(b, 5, reg.tenantId);
  if (reg.namespace) b = appendStringField(b, 6, reg.namespace);
  if (reg.grpcAddress) b = appendStringField(b, 8, reg.grpcAddress);
  if (reg.objectCategory) b = appendStringField(b, 9, reg.objectCategory);
  for (const cap of (reg.capabilities ?? [])) b = appendStringField(b, 10, cap);
  for (const lbl of (reg.labels ?? [])) b = appendStringField(b, 13, lbl);
  if (reg.alias) b = appendStringField(b, 18, reg.alias);
  return b;
}

// ============================================================================
// RegisterRequest: request_id=1, registration=2 (message)
// ============================================================================

export function encodeRegisterRequest(reg: ObjectRegistration): WireU8 {
  const inner = encodeObjectRegistration(reg);
  return appendLengthDelimited(new Uint8Array(0) as WireU8, 2, inner);
}

// ============================================================================
// UnregisterRequest: request_id=1, object_id=2, object_type=3, tenant_id=4, namespace=5
// ============================================================================

export function encodeUnregisterRequest(objectId: string, objectType: number, tenantId?: string, namespace?: string): WireU8 {
  requireObjectType(objectType);
  let b: WireU8 = new Uint8Array(0) as WireU8;
  b = appendStringField(b, 2, objectId);
  b = appendVarintField(b, 3, objectType);
  if (tenantId) b = appendStringField(b, 4, tenantId);
  if (namespace) b = appendStringField(b, 5, namespace);
  return b;
}

// ============================================================================
// LookupRequest: request_id=1, object_id=2, object_type=3, tenant_id=4, namespace=5, alias=6
// ============================================================================

export function encodeLookupRequest(objectId: string, objectType: number, tenantId?: string, namespace?: string, alias?: string): WireU8 {
  // The host resolves an alias without an object type; an id lookup needs one.
  if (!alias || objectType !== 0) requireObjectType(objectType);
  let b: WireU8 = new Uint8Array(0) as WireU8;
  if (objectId) b = appendStringField(b, 2, objectId);
  if (objectType !== 0) b = appendVarintField(b, 3, objectType);
  if (tenantId) b = appendStringField(b, 4, tenantId);
  if (namespace) b = appendStringField(b, 5, namespace);
  if (alias) b = appendStringField(b, 6, alias);
  return b;
}

// ============================================================================
// DiscoverRequest: request_id=1, object_type=2, object_category=3, tenant_id=5,
//                  namespace=6, capabilities=7, labels=8, health_status=9,
//                  page_size=11, page_token=12, health_statuses=15 (packed)
// objectType 0/undefined means no type filter.
//
// healthStatus is equivalent to a one-element healthStatuses. UNKNOWN is 0 and a zero
// scalar is not sent, so it travels in the packed set.
// ============================================================================

export function encodeDiscoverRequest(opts: DiscoverOptions): WireU8 {
  const statuses = (opts.healthStatuses ?? []).map(healthStatusFromString);
  const single = opts.healthStatus ? healthStatusFromString(opts.healthStatus) : 0;
  if (opts.healthStatus && single === 0) statuses.push(0);

  let b: WireU8 = new Uint8Array(0) as WireU8;
  if (opts.objectType) b = appendVarintField(b, 2, requireObjectType(opts.objectType));
  if (opts.objectCategory) b = appendStringField(b, 3, opts.objectCategory);
  if (opts.tenantId) b = appendStringField(b, 5, opts.tenantId);
  if (opts.namespace) b = appendStringField(b, 6, opts.namespace);
  for (const cap of (opts.capabilities ?? [])) b = appendStringField(b, 7, cap);
  for (const lbl of (opts.labels ?? [])) b = appendStringField(b, 8, lbl);
  if (single !== 0) b = appendVarintField(b, 9, single);
  if (opts.pageSize && opts.pageSize > 0) b = appendVarintField(b, 11, opts.pageSize);
  if (opts.pageToken) b = appendStringField(b, 12, opts.pageToken);
  if (statuses.length > 0) {
    let packed: WireU8 = new Uint8Array(0) as WireU8;
    for (const s of statuses) packed = appendVarint(packed, s);
    b = appendLengthDelimited(b, 15, packed);
  }
  return b;
}

/**
 * Follows `nextPageToken` through `fetchPage` and returns every registration. Throws
 * rather than return a truncated list when more than `maxPages` pages remain, which
 * bounds a runaway or looping host. `options.pageToken` must be unset.
 */
export function collectDiscoverPages(
  fetchPage: (options: DiscoverOptions) => DiscoverPage,
  options: DiscoverOptions,
  maxPages: number,
): ObjectRegistration[] {
  if (options.pageToken) throw new Error('registry: discoverAll manages pageToken itself');
  const all: ObjectRegistration[] = [];
  let pageToken = '';
  for (let i = 0; i < maxPages; i++) {
    const page = fetchPage({ ...options, pageToken });
    all.push(...page.registrations);
    if (!page.nextPageToken) {
      if (page.hasMore) throw new Error('registry: has_more set without a next_page_token');
      return all;
    }
    pageToken = page.nextPageToken;
  }
  throw new Error(`registry: discoverAll exceeded ${maxPages} pages; narrow the filters`);
}

// ============================================================================
// HeartbeatRequest: request_id=1, object_id=2, object_type=3, tenant_id=4, namespace=5
// ============================================================================

export function encodeHeartbeatRequest(objectId: string, objectType: number, tenantId?: string, namespace?: string): WireU8 {
  requireObjectType(objectType);
  let b: WireU8 = new Uint8Array(0) as WireU8;
  b = appendStringField(b, 2, objectId);
  b = appendVarintField(b, 3, objectType);
  if (tenantId) b = appendStringField(b, 4, tenantId);
  if (namespace) b = appendStringField(b, 5, namespace);
  return b;
}

// ============================================================================
// ObjectRegistration decoder
// ============================================================================

// google.protobuf.Timestamp (seconds=1, nanos=2) as Unix epoch milliseconds; sub-millisecond
// nanos are truncated. Epoch seconds * 1000 stays far below Number.MAX_SAFE_INTEGER.
function decodeTimestampMs(data: Uint8Array): number {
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
      if (fn_ === 1) seconds = BigInt.asIntN(64, v);
      else if (fn_ === 2) nanos = BigInt.asIntN(32, v);
    } else {
      pos = skipField(data, pos, wt);
    }
  }
  return Number(seconds * 1000n + nanos / 1_000_000n);
}

function decodeObjectRegistration(data: Uint8Array): ObjectRegistration {
  const reg: ObjectRegistration = { objectId: '', objectType: '' };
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
        case 1: reg.objectId = str; break;
        case 5: reg.tenantId = str; break;
        case 6: reg.namespace = str; break;
        case 8: reg.grpcAddress = str; break;
        case 9: reg.objectCategory = str; break;
        case 10: (reg.capabilities ??= []).push(str); break;
        case 13: (reg.labels ??= []).push(str); break;
        case 15: reg.lastHeartbeatMs = decodeTimestampMs(chunk); break;
        case 16: reg.createdAtMs = decodeTimestampMs(chunk); break;
        case 17: reg.updatedAtMs = decodeTimestampMs(chunk); break;
        case 18: reg.alias = str; break;
      }
    } else if (wt === 0) {
      const { value: v, n: m } = readVarint(data, pos);
      pos += m;
      if (fn_ === 3) reg.objectType = objectTypeToString(Number(v));
      else if (fn_ === 12) reg.healthStatus = healthStatusToString(Number(v));
    } else {
      pos = skipField(data, pos, wt);
    }
  }
  return reg;
}

// ============================================================================
// LookupResponse decoder: request_id=1, registration=2 (message), found=3 (bool)
// ============================================================================

export function decodeLookupResponse(data: Uint8Array): ObjectRegistration | null {
  let pos = 0;
  let regBytes: Uint8Array | null = null;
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
  if (!found || !regBytes) return null;
  return decodeObjectRegistration(regBytes);
}

// ============================================================================
// DiscoverResponse decoder: request_id=1, registrations=2 (repeated message),
// total_count=3, next_page_token=4, has_more=5
// ============================================================================

export function decodeDiscoverResponse(data: Uint8Array): DiscoverPage {
  const page: DiscoverPage = { registrations: [], nextPageToken: '', hasMore: false, totalCount: 0 };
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
