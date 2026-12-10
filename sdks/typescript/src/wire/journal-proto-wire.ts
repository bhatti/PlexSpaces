// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Manual protobuf decoding of plexspaces.journaling.v1.JournalReadResponse (the payload of the
// host-durability journal-read call). Matches sdks/go/plexspaces/journal_proto_wire.go.

import type {
  ActorEvent,
  JournalReadResponse,
} from '../generated/proto/plexspaces/v1/journaling/journaling.js';
import {
  readLengthDelimited, readVarint, skipField, WireFormatError,
} from './proto-wire-common.js';

const text = new TextDecoder('utf-8', { fatal: false });

/** Sequences are `number` in the generated types; refuse values a double cannot hold exactly. */
export function safeSequence(v: bigint): number {
  if (v > BigInt(Number.MAX_SAFE_INTEGER)) {
    throw new WireFormatError('sequence exceeds the safe integer range');
  }
  return Number(v);
}

function readTag(data: Uint8Array, pos: number): { field: number; wireType: number; next: number } {
  const { value, n } = readVarint(data, pos);
  return { field: Number(value >> 3n), wireType: Number(value & 7n), next: pos + n };
}

function decodeTimestamp(data: Uint8Array): Date {
  let seconds = 0n;
  let nanos = 0n;
  let pos = 0;
  while (pos < data.length) {
    const { field, wireType, next } = readTag(data, pos);
    pos = next;
    if (wireType === 0 && (field === 1 || field === 2)) {
      const { value, n } = readVarint(data, pos);
      pos += n;
      if (field === 1) seconds = BigInt.asIntN(64, value);
      else nanos = BigInt.asIntN(32, value);
    } else {
      pos = skipField(data, pos, wireType);
    }
  }
  return new Date(Number(seconds) * 1000 + Number(nanos) / 1e6);
}

function decodeMetadataEntry(data: Uint8Array): [string, string] {
  let key = '';
  let val = '';
  let pos = 0;
  while (pos < data.length) {
    const { field, wireType, next } = readTag(data, pos);
    pos = next;
    if (wireType === 2 && (field === 1 || field === 2)) {
      const { slice, nextPos } = readLengthDelimited(data, pos);
      pos = nextPos;
      if (field === 1) key = text.decode(slice);
      else val = text.decode(slice);
    } else {
      pos = skipField(data, pos, wireType);
    }
  }
  return [key, val];
}

function decodeActorEvent(data: Uint8Array): ActorEvent {
  const ev: ActorEvent = {
    id: '', actorId: '', sequence: 0, eventType: '', eventData: new Uint8Array(0),
    timestamp: undefined, causedBy: '', metadata: {},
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
      if (field === 1) ev.id = text.decode(slice);
      else if (field === 2) ev.actorId = text.decode(slice);
      else if (field === 4) ev.eventType = text.decode(slice);
      else if (field === 5) ev.eventData = slice;
      else if (field === 6) ev.timestamp = decodeTimestamp(slice);
      else if (field === 7) ev.causedBy = text.decode(slice);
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

/** Decode JournalReadResponse: events (1), next_sequence (2). */
export function decodeJournalReadResponse(data: Uint8Array): JournalReadResponse {
  const out: JournalReadResponse = { events: [], nextSequence: 0 };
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
