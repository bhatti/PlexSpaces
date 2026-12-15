// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Background tasks (WIT interface host-tasks): durable work run by the workers of an elastic
// pool, in the calling actor's own tenant and namespace.
//
// Thin wrappers: the host owns the semantics. Host errors are thrown as Error with the host's
// text unchanged. The WIT functions are injected so this module loads (and is tested) without
// the virtual imports.

import type { TaskRecord } from './generated/proto/plexspaces/v1/tasks/tasks.js';
import { decodeTaskRecord } from './wire/task-proto-wire.js';

export type { TaskRecord, TaskResult } from './generated/proto/plexspaces/v1/tasks/tasks.js';
export { TaskStatus } from './generated/proto/plexspaces/v1/tasks/tasks.js';

/** The host-tasks WIT functions, as bound by jco (u64 is bigint). */
export interface TaskImports {
  taskSubmit(
    queue: string, method: string, payload: Uint8Array, idempotencyKey: string, delayMs: bigint,
  ): string;
  taskGet(taskId: string): Uint8Array;
  taskCancel(taskId: string): void;
}

/** Options of {@link Tasks.submit}. */
export interface SubmitOptions {
  /** A repeated submit with one key returns the first task id. */
  idempotencyKey?: string;
  /** Run no earlier than this many milliseconds from now (at most 7 days). */
  delayMs?: number;
}

/** Host failure text: jco throws the actor-error string, or an object carrying it as payload. */
function hostError(e: unknown): Error {
  if (typeof e === 'string') return new Error(e);
  const payload = (e as { payload?: unknown } | null)?.payload;
  if (typeof payload === 'string') return new Error(payload);
  return e instanceof Error ? e : new Error(String(e));
}

function call<T>(fn: () => T): T {
  try {
    return fn();
  } catch (e) {
    throw hostError(e);
  }
}

/** Client of the node's background task queues. */
export class Tasks {
  constructor(private readonly imports: TaskImports) {}

  /** Queue `method` with `payload` on `queue`; returns the task id. */
  submit(queue: string, method: string, payload: Uint8Array, options: SubmitOptions = {}): string {
    const delay = options.delayMs ?? 0;
    if (!Number.isSafeInteger(delay) || delay < 0) {
      throw new Error('delayMs must be a non-negative integer');
    }
    return call(() => this.imports.taskSubmit(
      queue, method, payload, options.idempotencyKey ?? '', BigInt(delay),
    ));
  }

  /** The task's record: status, attempts and, once finished, its result. */
  get(taskId: string): TaskRecord {
    return decodeTaskRecord(call(() => this.imports.taskGet(taskId)));
  }

  /** Cancel a task that has not started; a running or finished one is an error. */
  cancel(taskId: string): void {
    call(() => this.imports.taskCancel(taskId));
  }
}
