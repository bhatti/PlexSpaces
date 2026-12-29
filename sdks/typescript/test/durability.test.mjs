// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Tests for the host-durability wrappers (Durability) and the JournalReadResponse decoder.
// Durability takes the WIT functions as an argument, so an in-memory host stands in for them.

import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { Durability } from '../dist/durability.js';
import { decodeJournalReadResponse } from '../dist/wire/journal-proto-wire.js';

// ---------------------------------------------------------------------------
// Hand-written protobuf encoder (independent of the SDK's own helpers)
// ---------------------------------------------------------------------------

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

function cat(...parts) {
  return Uint8Array.from(parts.flatMap((p) => Array.from(p)));
}

const fVarint = (f, v) => Uint8Array.from([...varint(f << 3), ...varint(v)]);
const fBytes = (f, b) => cat(Uint8Array.from([...varint((f << 3) | 2), ...varint(b.length)]), b);
const fStr = (f, s) => fBytes(f, enc.encode(s));

// ---------------------------------------------------------------------------
// In-memory host-durability (bigint at the WIT boundary, like jco)
// ---------------------------------------------------------------------------

function makeHost() {
  const state = { events: [], last: 0n, replaying: false, effects: new Map(), fail: null, marks: 0 };
  const guard = () => { if (state.fail) throw state.fail; };
  const imports = {
    journalAppend(eventType, data) {
      guard();
      if (!state.replaying) state.events.push({ seq: ++state.last, eventType, data });
      return state.last;
    },
    journalAppendBatch(events) {
      guard();
      if (!state.replaying) for (const e of events) state.events.push({ seq: ++state.last, ...e });
      return state.last;
    },
    journalRead(from, limit) {
      guard();
      const page = state.events.filter((e) => e.seq >= from);
      const shown = page.slice(0, limit);
      const next = page.length > limit ? page[limit].seq : 0n;
      let wire = new Uint8Array(0);
      for (const e of shown) {
        const ev = cat(fVarint(3, e.seq), fStr(4, e.eventType), fBytes(5, e.data));
        wire = cat(wire, fBytes(1, ev));
      }
      return next ? cat(wire, fVarint(2, next)) : wire;
    },
    journalLastSequence() { guard(); return state.last; },
    journalCompact(through) {
      guard();
      const before = state.events.length;
      state.events = state.events.filter((e) => e.seq > through || e.seq === state.last);
      return BigInt(before - state.events.length);
    },
    isReplaying() { return state.replaying; },
    sideEffectLookup(name) {
      guard();
      const e = state.effects.get(name);
      if (!e) return undefined;
      if (e.failure !== undefined) throw `side-effect-failed: ${e.failure}`;
      return e.outcome;
    },
    sideEffectRecord(name, outcome) {
      guard();
      if (state.recordFail) throw state.recordFail;
      state.effects.set(name, { outcome });
    },
    sideEffectRecordFailure(name, message) {
      guard();
      state.effects.set(name, { failure: message });
    },
    markChanged() { state.marks += 1; },
  };
  return { state, durability: new Durability(imports) };
}

const bytes = (s) => enc.encode(s);

describe('Durability journal', () => {
  it('appends, batches and reads back decoded events', () => {
    const { durability } = makeHost();
    assert.equal(durability.append('opened', bytes('a')), 1);
    assert.equal(durability.appendBatch([
      { eventType: 'x', data: bytes('b') }, { eventType: 'y', data: bytes('c') },
    ]), 3);
    const page = durability.read(2, 10);
    assert.equal(page.events.length, 2);
    assert.equal(page.nextSequence, 0);
    assert.equal(page.events[1].sequence, 3);
    assert.equal(page.events[1].eventType, 'y');
    assert.deepEqual(Array.from(page.events[1].eventData), Array.from(bytes('c')));
    const first = durability.read(1, 2);
    assert.equal(first.events.length, 2);
    assert.equal(first.nextSequence, 3);
  });

  it('reports the last sequence and compacts', () => {
    const { durability } = makeHost();
    assert.equal(durability.lastSequence(), 0);
    durability.appendBatch([1, 2, 3].map((n) => ({ eventType: `e${n}`, data: bytes('') })));
    assert.equal(durability.lastSequence(), 3);
    assert.equal(durability.compact(2), 2);
  });

  it('reports replaying and keeps append a no-op then', () => {
    const { durability, state } = makeHost();
    durability.append('a', bytes(''));
    assert.equal(durability.isReplaying(), false);
    state.replaying = true;
    assert.equal(durability.isReplaying(), true);
    assert.equal(durability.append('b', bytes('')), 1);
  });

  it('rejects a sequence beyond the safe integer range', () => {
    const { durability, state } = makeHost();
    state.last = 2n ** 60n;
    assert.throws(() => durability.lastSequence(), /safe integer/);
  });
});

describe('Durability side effects', () => {
  it('lookup is undefined before a record and the bytes after', () => {
    const { durability } = makeHost();
    assert.equal(durability.sideEffectLookup('charge'), undefined);
    durability.sideEffectRecord('charge', bytes('ok-1'));
    assert.deepEqual(Array.from(durability.sideEffectLookup('charge')), Array.from(bytes('ok-1')));
  });

  it('an empty outcome is still found', () => {
    const { durability } = makeHost();
    durability.sideEffectRecord('noop', new Uint8Array(0));
    assert.equal(durability.sideEffectLookup('noop').length, 0);
  });

  it('runSideEffect runs once and records the outcome', () => {
    const { durability, state } = makeHost();
    let calls = 0;
    const out = durability.runSideEffect('charge', () => { calls++; return bytes('receipt'); });
    assert.equal(new TextDecoder().decode(out), 'receipt');
    assert.equal(calls, 1);
    assert.deepEqual(Array.from(state.effects.get('charge').outcome), Array.from(bytes('receipt')));
  });

  it('runSideEffect records a failure and rethrows the effect error', () => {
    const { durability, state } = makeHost();
    const boom = new Error('gateway down');
    assert.throws(
      () => durability.runSideEffect('charge', () => { throw boom; }),
      (e) => e === boom,
    );
    assert.equal(state.effects.get('charge').failure, 'gateway down');
  });

  it('markChanged reaches the host', () => {
    const { durability, state } = makeHost();
    durability.markChanged();
    assert.equal(state.marks, 1);
  });

  it('a replayed success returns the journaled bytes without running fn', () => {
    const { durability } = makeHost();
    durability.sideEffectRecord('charge', bytes('receipt'));
    const out = durability.runSideEffect('charge', () => assert.fail('must not run'));
    assert.equal(new TextDecoder().decode(out), 'receipt');
  });

  it('a replayed failure throws the side-effect-failed error without running fn', () => {
    const { durability } = makeHost();
    durability.sideEffectRecordFailure('charge', 'gateway down');
    assert.throws(
      () => durability.runSideEffect('charge', () => assert.fail('must not run')),
      (e) => e instanceof Error && e.message === 'side-effect-failed: gateway down',
    );
  });

  it('a failed record of the outcome is thrown', () => {
    const { durability, state } = makeHost();
    state.recordFail = 'conflict: step mismatch';
    assert.throws(
      () => durability.runSideEffect('n', () => bytes('x')),
      /^Error: conflict: step mismatch$/,
    );
  });
});

describe('Durability error pass-through', () => {
  const MSG = 'not-configured: no journal storage';

  it('surfaces string, payload-carrying and Error host failures with the text unchanged', () => {
    for (const thrown of [MSG, { payload: MSG }, new Error(MSG)]) {
      const { durability, state } = makeHost();
      state.fail = thrown;
      const calls = [
        () => durability.append('a', bytes('')),
        () => durability.appendBatch([{ eventType: 'a', data: bytes('') }]),
        () => durability.read(0, 1),
        () => durability.lastSequence(),
        () => durability.compact(1),
        () => durability.sideEffectLookup('n'),
        () => durability.sideEffectRecord('n', bytes('')),
        () => durability.sideEffectRecordFailure('n', 'm'),
        () => durability.runSideEffect('n', () => assert.fail('must not run')),
      ];
      for (const call of calls) {
        assert.throws(call, (e) => e instanceof Error && e.message === MSG);
      }
    }
  });
});

describe('decodeJournalReadResponse', () => {
  it('decodes two hand-encoded events and next_sequence', () => {
    const ts = cat(fVarint(1, 1700000000), fVarint(2, 500000000));
    const entry = cat(fStr(1, 'k'), fStr(2, 'v'));
    const ev1 = cat(
      fStr(1, 'ev-1'), fStr(2, 'actor-a'), fVarint(3, 7), fStr(4, 'opened'),
      fBytes(5, Uint8Array.from([0, 1, 2])), fBytes(6, ts), fStr(7, 'msg-9'), fBytes(8, entry),
    );
    const ev2 = cat(fVarint(3, 8), fStr(4, 'closed'));
    const got = decodeJournalReadResponse(cat(fBytes(1, ev1), fBytes(1, ev2), fVarint(2, 9)));
    assert.equal(got.events.length, 2);
    assert.equal(got.nextSequence, 9);
    const e = got.events[0];
    assert.equal(e.id, 'ev-1');
    assert.equal(e.actorId, 'actor-a');
    assert.equal(e.sequence, 7);
    assert.equal(e.eventType, 'opened');
    assert.deepEqual(Array.from(e.eventData), [0, 1, 2]);
    assert.equal(e.timestamp.getTime(), 1700000000500);
    assert.equal(e.causedBy, 'msg-9');
    assert.deepEqual(e.metadata, { k: 'v' });
    assert.equal(got.events[1].sequence, 8);
    assert.equal(got.events[1].timestamp, undefined);
    assert.deepEqual(got.events[1].metadata, {});
  });

  it('decodes an empty page and rejects a truncated one', () => {
    assert.deepEqual(decodeJournalReadResponse(new Uint8Array(0)), { events: [], nextSequence: 0 });
    assert.throws(() => decodeJournalReadResponse(Uint8Array.from([0x0a, 0x05, 0x08])));
  });
});
