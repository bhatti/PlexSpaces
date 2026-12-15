// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Tests for the host-tasks wrappers (Tasks) and the TaskRecord decoder. Tasks takes the WIT
// functions as an argument, so a fake host stands in for them.

import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { Tasks } from '../dist/tasks.js';
import { decodeTaskRecord } from '../dist/wire/task-proto-wire.js';

const enc = new TextEncoder();

function varint(n) {
  const out = [];
  let v = BigInt(n);
  while (v >= 0x80n) {
    out.push(Number(v & 0x7fn) | 0x80);
    v >>= 7n;
  }
  out.push(Number(v));
  return out;
}

const cat = (...parts) => Uint8Array.from(parts.flatMap((p) => Array.from(p)));
const fVarint = (f, v) => Uint8Array.from([...varint(f << 3), ...varint(v)]);
const fBytes = (f, b) => cat(Uint8Array.from([...varint((f << 3) | 2), ...varint(b.length)]), b);
const fStr = (f, s) => fBytes(f, enc.encode(s));

function record() {
  const result = cat(fVarint(1, 1), fBytes(2, enc.encode('done')));
  const finished = cat(fVarint(1, 1_700_000_000));
  return cat(
    fStr(1, 'task-1'), fVarint(3, 3), fVarint(4, 2), fBytes(5, result),
    fStr(6, 't'), fStr(7, 'ns'), fBytes(10, finished),
  );
}

describe('Tasks', () => {
  it('submits with the idempotency key and delay and decodes the record', () => {
    const seen = [];
    const tasks = new Tasks({
      taskSubmit: (...args) => { seen.push(args); return 'task-1'; },
      taskGet: () => record(),
      taskCancel: () => {},
    });
    const id = tasks.submit('jobs', 'run', enc.encode('x'), { idempotencyKey: 'k', delayMs: 1500 });
    assert.equal(id, 'task-1');
    assert.deepEqual(seen[0].slice(0, 2), ['jobs', 'run']);
    assert.equal(seen[0][3], 'k');
    assert.equal(seen[0][4], 1500n);

    const rec = tasks.get('task-1');
    assert.equal(rec.taskId, 'task-1');
    assert.equal(rec.status, 3);
    assert.equal(rec.attempts, 2);
    assert.equal(rec.result.success, true);
    assert.deepEqual(Array.from(rec.result.payload), Array.from(enc.encode('done')));
    assert.equal(rec.tenantId, 't');
    assert.equal(rec.namespace, 'ns');
    assert.equal(rec.finishedAt.getTime(), 1_700_000_000_000);
  });

  it('defaults the key and delay and skips unknown fields', () => {
    let args;
    const tasks = new Tasks({
      taskSubmit: (...a) => { args = a; return 'id'; },
      taskGet: () => cat(fStr(1, 'x'), fVarint(15, 1)),
      taskCancel: () => {},
    });
    tasks.submit('q', 'm', new Uint8Array(0));
    assert.deepEqual(args.slice(3), ['', 0n]);
    assert.equal(tasks.get('x').taskId, 'x');
    assert.equal(decodeTaskRecord(new Uint8Array(0)).attempts, 0);
  });

  it('rejects a bad delay and keeps the host error text', () => {
    const tasks = new Tasks({
      taskSubmit: () => { throw 'unknown task queue: nope'; },
      taskGet: () => { throw { payload: 'task not found' }; },
      taskCancel: () => { throw new Error('task already running or finished'); },
    });
    assert.throws(() => tasks.submit('q', 'm', new Uint8Array(0), { delayMs: -1 }), /non-negative/);
    assert.throws(() => tasks.submit('nope', 'm', new Uint8Array(0)), /unknown task queue: nope/);
    assert.throws(() => tasks.get('x'), /task not found/);
    assert.throws(() => tasks.cancel('x'), /already running or finished/);
  });
});
