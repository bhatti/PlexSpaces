// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Manual protobuf decoding of plexspaces.tasks.v1.TaskRecord (the payload of the host-tasks
// task-get call). `spec` (field 2) is the caller's own submission and is not decoded.

import type { TaskRecord, TaskResult } from '../generated/proto/plexspaces/v1/tasks/tasks.js';
import { TaskStatus } from '../generated/proto/plexspaces/v1/tasks/tasks.js';
import {
  readLengthDelimited, readVarint, skipField,
} from './proto-wire-common.js';

const text = new TextDecoder('utf-8', { fatal: false });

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

function decodeResult(data: Uint8Array): TaskResult {
  const out: TaskResult = { success: false, payload: new Uint8Array(0), errorMessage: '' };
  let pos = 0;
  while (pos < data.length) {
    const { field, wireType, next } = readTag(data, pos);
    pos = next;
    if (field === 1 && wireType === 0) {
      const { value, n } = readVarint(data, pos);
      pos += n;
      out.success = value !== 0n;
    } else if (wireType === 2 && (field === 2 || field === 3)) {
      const { slice, nextPos } = readLengthDelimited(data, pos);
      pos = nextPos;
      if (field === 2) out.payload = slice;
      else out.errorMessage = text.decode(slice);
    } else {
      pos = skipField(data, pos, wireType);
    }
  }
  return out;
}

/** Decode TaskRecord: task_id (1), status (3), attempts (4), result (5), tenant (6), namespace
 * (7), submitted/started/finished (8-10). */
export function decodeTaskRecord(data: Uint8Array): TaskRecord {
  const out: TaskRecord = {
    taskId: '', status: TaskStatus.TASK_STATUS_UNSPECIFIED, attempts: 0,
    tenantId: '', namespace: '',
  };
  let pos = 0;
  while (pos < data.length) {
    const { field, wireType, next } = readTag(data, pos);
    pos = next;
    if ((field === 3 || field === 4) && wireType === 0) {
      const { value, n } = readVarint(data, pos);
      pos += n;
      if (field === 3) out.status = Number(BigInt.asIntN(32, value)) as TaskStatus;
      else out.attempts = Number(BigInt.asUintN(32, value));
    } else if (wireType === 2 && field >= 1 && field <= 10) {
      const { slice, nextPos } = readLengthDelimited(data, pos);
      pos = nextPos;
      if (field === 1) out.taskId = text.decode(slice);
      else if (field === 5) out.result = decodeResult(slice);
      else if (field === 6) out.tenantId = text.decode(slice);
      else if (field === 7) out.namespace = text.decode(slice);
      else if (field === 8) out.submittedAt = decodeTimestamp(slice);
      else if (field === 9) out.startedAt = decodeTimestamp(slice);
      else if (field === 10) out.finishedAt = decodeTimestamp(slice);
    } else {
      pos = skipField(data, pos, wireType);
    }
  }
  return out;
}
