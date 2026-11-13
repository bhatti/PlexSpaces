// SPDX-License-Identifier: AGPL-3.0-or-later
//
// GetApplicationStatusResponse decoding against the golden vectors shared with the Go and
// Python SDKs (sdks/testdata/application_status_golden.json, verified against prost by
// crates/wasm-runtime/tests/suite/application_status_golden_wire_tests.rs).

import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import {
  decodeApplicationMetrics,
  decodeGetApplicationStatusResponse,
} from '../dist/wire/shard-group-proto-wire.js';

const vectors = JSON.parse(
  readFileSync(new URL('../../testdata/application_status_golden.json', import.meta.url), 'utf8'),
).vectors;

const vector = (name) => vectors.find((v) => v.name === name);
const bytesOf = (hex) => Uint8Array.from(Buffer.from(hex, 'hex'));

const METRIC_MAPS = ['actor_counts', 'counter_metrics', 'latency_totals_ms', 'latency_max_ms', 'latency_samples'];
const METRIC_SCALARS = ['supervisor_count', 'uptime_seconds', 'message_count', 'error_count'];
const UNSPECIFIED = 'APPLICATION_STATUS_UNSPECIFIED';

// The metrics fields every SDK surfaces; an absent field holds its default.
function metricsView(metrics) {
  if (metrics === null || metrics === undefined) return null;
  const view = {};
  for (const name of METRIC_MAPS) view[name] = metrics[name] ?? {};
  for (const name of METRIC_SCALARS) view[name] = metrics[name] ?? 0;
  return view;
}

function applicationView(application) {
  if (application === null || application === undefined) return null;
  return {
    application_id: application.application_id ?? '',
    name: application.name ?? '',
    tenant_id: application.tenant_id ?? '',
    version: application.version ?? '',
    status: application.status ?? UNSPECIFIED,
    namespace: application.namespace ?? '',
    metrics: metricsView(application.metrics),
  };
}

// What a decoded response (or a vector's `fields`) says, with defaults filled in.
function view(response) {
  return {
    application: applicationView(response.application),
    error: response.error ?? '',
    node_id: response.node_id ?? '',
    node_address: response.node_address ?? '',
  };
}

describe('GetApplicationStatusResponse golden vectors', () => {
  for (const v of vectors) {
    it(`decodes ${v.name}`, () => {
      assert.deepEqual(view(decodeGetApplicationStatusResponse(bytesOf(v.hex))), view(v.fields));
    });
  }

  it('surfaces tenant, version, status, namespace and supervisor_count of the application', () => {
    const { application } = decodeGetApplicationStatusResponse(
      bytesOf(vector('full_response_with_state').hex),
    );
    assert.equal(application.tenant_id, 'acme');
    assert.equal(application.version, '1.0.0');
    assert.equal(application.status, 'APPLICATION_STATUS_RUNNING');
    assert.equal(application.namespace, 'app');
    assert.equal(application.metrics.supervisor_count, 1);
  });

  it('does not read an application out of field one', () => {
    const decoded = decodeGetApplicationStatusResponse(
      bytesOf(vector('application_at_field_one_is_not_the_application').hex),
    );
    assert.equal(decoded.application, null);
  });

  it('keeps what came before a truncated field and never throws', () => {
    const decoded = decodeGetApplicationStatusResponse(
      bytesOf(vector('truncated_field_keeps_the_prefix').hex),
    );
    assert.equal(decoded.error, 'bad');
    assert.equal(decoded.node_id, '');

    // Every cut of a valid payload decodes without an exception.
    const full = bytesOf(vector('full_response_with_state').hex);
    for (let cut = 0; cut <= full.length; cut++) {
      assert.doesNotThrow(() => decodeGetApplicationStatusResponse(full.subarray(0, cut)), `cut ${cut}`);
    }
    assert.doesNotThrow(() => decodeApplicationMetrics(Uint8Array.from([0x0a, 0x09, 0x61])));
  });
});
