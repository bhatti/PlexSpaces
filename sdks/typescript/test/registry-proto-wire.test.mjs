// SPDX-License-Identifier: AGPL-3.0-or-later
//
// Registry wire codecs: field numbers must match object_registry.proto, and object types
// the host would refuse must fail in the SDK.

import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import {
  collectDiscoverPages,
  encodeRegisterRequest,
  encodeUnregisterRequest,
  encodeLookupRequest,
  encodeHeartbeatRequest,
  encodeDiscoverRequest,
  decodeLookupResponse,
  decodeDiscoverResponse,
  ObjectType,
} from '../dist/wire/registry-proto-wire.js';

const bytes = (...b) => Uint8Array.from(b);
const ch = (c) => c.charCodeAt(0);

describe('registry object_type validation', () => {
  it('rejects empty and unknown names on register', () => {
    assert.throws(() => encodeRegisterRequest({ objectId: 'a', objectType: '' }), /object_type is required/);
    assert.throws(() => encodeRegisterRequest({ objectId: 'a', objectType: 'actr' }), /unknown object_type/);
  });

  it('rejects 0 and out-of-range values on unregister, lookup and heartbeat', () => {
    for (const bad of [0, 9, -1, 1.5]) {
      assert.throws(() => encodeUnregisterRequest('a', bad));
      assert.throws(() => encodeLookupRequest('a', bad));
      assert.throws(() => encodeHeartbeatRequest('a', bad));
    }
  });

  it('treats discover without object type as an unfiltered query', () => {
    assert.deepEqual(encodeDiscoverRequest({}), bytes());
    assert.throws(() => encodeDiscoverRequest({ objectType: 9 }));
  });
});

describe('registry request field numbers', () => {
  it('register wraps the registration in field 2', () => {
    const got = encodeRegisterRequest({ objectId: 'a', objectType: 'actor', objectCategory: 'c' });
    assert.deepEqual(got, bytes(0x12, 0x08, 0x0a, 0x01, ch('a'), 0x18, 0x01, 0x4a, 0x01, ch('c')));
  });

  it('unregister and heartbeat use object_id=2, object_type=3, tenant_id=4, namespace=5', () => {
    const want = bytes(0x12, 0x01, ch('a'), 0x18, 0x01, 0x22, 0x01, ch('t'), 0x2a, 0x01, ch('n'));
    assert.deepEqual(encodeUnregisterRequest('a', 1, 't', 'n'), want);
    assert.deepEqual(encodeHeartbeatRequest('a', 1, 't', 'n'), want);
  });

  it('lookup uses object_id=2, object_type=3, alias=6', () => {
    assert.deepEqual(encodeLookupRequest('a', 3, undefined, undefined, 'z'),
      bytes(0x12, 0x01, ch('a'), 0x18, 0x03, 0x32, 0x01, ch('z')));
  });

  it('discover uses object_type=2, object_category=3, capabilities=7, labels=8, page_size=11', () => {
    assert.deepEqual(
      encodeDiscoverRequest({ objectType: 1, objectCategory: 'c', capabilities: ['p'], labels: ['l'], pageSize: 5 }),
      bytes(0x10, 0x01, 0x1a, 0x01, ch('c'), 0x3a, 0x01, ch('p'), 0x42, 0x01, ch('l'), 0x58, 0x05));
  });
});

describe('registry response decoding', () => {
  const reg = [0x0a, 0x01, ch('a'), 0x18, 0x01, 0x4a, 0x01, ch('c')];

  it('decodes LookupResponse (registration=2, found=3)', () => {
    const got = decodeLookupResponse(bytes(0x0a, 0x01, ch('r'), 0x12, reg.length, ...reg, 0x18, 0x01));
    assert.equal(got.objectId, 'a');
    assert.equal(got.objectType, 'actor');
    assert.equal(got.objectCategory, 'c');
    assert.equal(decodeLookupResponse(bytes()), null);
  });

  it('decodes DiscoverResponse (registrations=2 repeated)', () => {
    const got = decodeDiscoverResponse(bytes(0x12, reg.length, ...reg, 0x12, reg.length, ...reg, 0x18, 0x02));
    assert.equal(got.registrations.length, 2);
    assert.equal(got.registrations[1].objectId, 'a');
    assert.equal(got.totalCount, 2);
  });

  it('decodes health_status (field 12)', () => {
    const got = decodeDiscoverResponse(bytes(0x12, 5, 0x0a, 0x01, ch('a'), 0x60, 0x02));
    assert.equal(got.registrations[0].healthStatus, 'degraded');
  });

  it('rejects truncated or malformed input', () => {
    const huge = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01];
    const bad = [
      [0x12, 0x05, 0x0a, 0x01],
      [0x0f],
      [0x18, 0x80],
      [0x09, 0x01, 0x02],
      [0x12, ...huge],
      [0x2a, ...huge],
    ];
    for (const b of bad) {
      assert.throws(() => decodeLookupResponse(bytes(...b)), undefined, `lookup ${b}`);
      assert.throws(() => decodeDiscoverResponse(bytes(...b)), undefined, `discover ${b}`);
    }
    assert.throws(() => decodeDiscoverResponse(bytes(0x12, 3, 0x0a, 0x09, ch('a'))));
  });

  it('decodes enum values that would wrap int32 as unknown', () => {
    const wrapped = [0x81, 0x80, 0x80, 0x80, 0x10];
    const reg = [0x18, ...wrapped, 0x60, ...wrapped];
    const got = decodeDiscoverResponse(bytes(0x12, reg.length, ...reg));
    assert.equal(got.registrations[0].objectType, '');
    assert.equal(got.registrations[0].healthStatus, '');
  });
});

describe('registry object type and health status names', () => {
  it('accepts only lowercase or exact proto object type names', () => {
    for (const ok of ['actor', 'OBJECT_TYPE_ACTOR', 'process_group', 'OBJECT_TYPE_PROCESS_GROUP']) {
      assert.doesNotThrow(() => encodeRegisterRequest({ objectId: 'a', objectType: ok }), ok);
    }
    for (const bad of ['ACTOR', 'Actor', 'object_type_actor', 'OBJECT_TYPE_UNSPECIFIED']) {
      assert.throws(() => encodeRegisterRequest({ objectId: 'a', objectType: bad }), /unknown object_type/, bad);
    }
  });

  it('accepts only lowercase or exact proto health status names', () => {
    for (const bad of ['HEALTHY', 'Healthy', 'health_status_healthy', 'sick']) {
      assert.throws(() => encodeDiscoverRequest({ healthStatus: bad }), /unknown health_status/, bad);
      assert.throws(() => encodeDiscoverRequest({ healthStatuses: [bad] }), /unknown health_status/, bad);
    }
  });

  it('encodes health filters and the page token', () => {
    assert.deepEqual(
      encodeDiscoverRequest({ healthStatus: 'HEALTH_STATUS_HEALTHY', healthStatuses: ['dead'], pageToken: 'tok' }),
      bytes(0x48, 0x01, 0x62, 0x03, ch('t'), ch('o'), ch('k'), 0x7a, 0x01, 0x03));
  });

  it('sends UNKNOWN in the packed set because a zero scalar is not sent', () => {
    assert.deepEqual(encodeDiscoverRequest({ healthStatus: 'unknown' }), bytes(0x7a, 0x01, 0x00));
  });
});

describe('registry golden vectors (sdks/testdata/registry_golden.json)', () => {
  const { vectors } = JSON.parse(
    readFileSync(new URL('../../testdata/registry_golden.json', import.meta.url), 'utf8'));
  const toHex = (b) => Buffer.from(b).toString('hex');
  const typeValue = (name) => (name ? ObjectType[name.toUpperCase()] : 0);
  const registration = (f) => ({
    objectId: f.object_id, objectType: f.object_type, tenantId: f.tenant_id, namespace: f.namespace,
    grpcAddress: f.grpc_address, objectCategory: f.object_category, capabilities: f.capabilities,
    labels: f.labels, alias: f.alias,
  });
  const assertRegistration = (got, want) => {
    assert.equal(got.objectId, want.object_id ?? '');
    assert.equal(got.objectType, want.object_type ?? '');
    assert.equal(got.tenantId ?? '', want.tenant_id ?? '');
    assert.equal(got.namespace ?? '', want.namespace ?? '');
    assert.equal(got.grpcAddress ?? '', want.grpc_address ?? '');
    assert.equal(got.objectCategory ?? '', want.object_category ?? '');
    assert.deepEqual(got.capabilities ?? [], want.capabilities ?? []);
    assert.deepEqual(got.labels ?? [], want.labels ?? []);
    assert.equal(got.healthStatus ?? '', want.health_status ?? '');
    assert.equal(got.alias ?? '', want.alias ?? '');
    assert.equal(got.createdAtMs, want.created_at_ms);
    assert.equal(got.updatedAtMs, want.updated_at_ms);
    assert.equal(got.lastHeartbeatMs, want.last_heartbeat_ms);
  };

  for (const v of vectors) {
    it(v.name, () => {
      const f = v.fields;
      if (v.kind === 'request') {
        const encoders = {
          RegisterRequest: () => encodeRegisterRequest(registration(f)),
          UnregisterRequest: () => encodeUnregisterRequest(f.object_id, typeValue(f.object_type), f.tenant_id, f.namespace),
          HeartbeatRequest: () => encodeHeartbeatRequest(f.object_id, typeValue(f.object_type), f.tenant_id, f.namespace),
          LookupRequest: () => encodeLookupRequest(f.object_id, typeValue(f.object_type), f.tenant_id, f.namespace, f.alias),
          DiscoverRequest: () => encodeDiscoverRequest({
            objectType: typeValue(f.object_type), objectCategory: f.object_category, tenantId: f.tenant_id,
            namespace: f.namespace, capabilities: f.capabilities, labels: f.labels,
            healthStatus: f.health_status, healthStatuses: f.health_statuses,
            pageSize: f.page_size, pageToken: f.page_token,
          }),
        };
        assert.equal(toHex(encoders[v.message]()), v.hex);
        return;
      }
      const data = Uint8Array.from(Buffer.from(v.hex, 'hex'));
      if (v.message === 'LookupResponse') {
        const got = decodeLookupResponse(data);
        if (f.found) assertRegistration(got, f.registration);
        else assert.equal(got, null);
        return;
      }
      const page = decodeDiscoverResponse(data);
      assert.equal(page.totalCount, f.total_count);
      assert.equal(page.nextPageToken, f.next_page_token);
      assert.equal(page.hasMore, f.has_more);
      assert.equal(page.registrations.length, f.registrations.length);
      f.registrations.forEach((want, i) => assertRegistration(page.registrations[i], want));
    });
  }
});

describe('collectDiscoverPages', () => {
  const page = (ids, nextPageToken = '', hasMore = false) => ({
    registrations: ids.map((objectId) => ({ objectId, objectType: 'actor' })),
    nextPageToken, hasMore, totalCount: 0,
  });

  it('follows page tokens and keeps the filters on every page', () => {
    const pages = [page(['a'], 't1', true), page(['b'], 't2', true), page(['c'])];
    const seen = [];
    const got = collectDiscoverPages((o) => { seen.push(o); return pages.shift(); }, { pageSize: 1, objectCategory: 'w' }, 10);
    assert.deepEqual(got.map((r) => r.objectId), ['a', 'b', 'c']);
    assert.deepEqual(seen, [
      { pageSize: 1, objectCategory: 'w', pageToken: '' },
      { pageSize: 1, objectCategory: 'w', pageToken: 't1' },
      { pageSize: 1, objectCategory: 'w', pageToken: 't2' },
    ]);
  });

  it('fails instead of truncating', () => {
    const looping = () => page(['a'], 't', true);
    assert.throws(() => collectDiscoverPages(looping, {}, 2), /exceeded 2 pages/);
    assert.throws(() => collectDiscoverPages(() => page(['a'], '', true), {}, 5), /has_more/);
    assert.throws(() => collectDiscoverPages(looping, { pageToken: 'x' }, 5), /manages pageToken/);
  });
});
