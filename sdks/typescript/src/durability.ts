// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Durable event log and replay-safe side effects (WIT interface host-durability).
//
// Thin wrappers: the host owns the semantics. Host errors keep their stable prefixes
// (not-configured, invalid-argument, limit-exceeded, conflict, storage, side-effect-failed,
// side-effect-diverged) and are thrown as Error with the host's text unchanged. The WIT
// functions are injected so this module loads (and is tested) without the virtual imports.

import type {
  JournalReadResponse,
} from './generated/proto/plexspaces/v1/journaling/journaling.js';
import { decodeJournalReadResponse, safeSequence } from './wire/journal-proto-wire.js';

export type {
  ActorEvent,
  JournalReadResponse,
} from './generated/proto/plexspaces/v1/journaling/journaling.js';

/** One event of an append batch. */
export interface JournalEvent {
  eventType: string;
  data: Uint8Array;
}

/** The host-durability WIT functions, as bound by jco (u64 is bigint). */
export interface DurabilityImports {
  journalAppend(eventType: string, data: Uint8Array): bigint;
  journalAppendBatch(events: JournalEvent[]): bigint;
  journalRead(fromSequence: bigint, limit: number): Uint8Array;
  journalLastSequence(): bigint;
  journalCompact(throughSequence: bigint): bigint;
  isReplaying(): boolean;
  sideEffectLookup(name: string): Uint8Array | undefined;
  sideEffectRecord(name: string, outcome: Uint8Array): void;
  sideEffectRecordFailure(name: string, message: string): void;
  markChanged(): void;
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

/** Accessor for the actor's own durable event log and side-effect journal. */
export class Durability {
  constructor(private readonly imports: DurabilityImports) {}

  /** Journal an event; returns its sequence (a no-op while replaying). */
  append(eventType: string, data: Uint8Array): number {
    return safeSequence(call(() => this.imports.journalAppend(eventType, data)));
  }

  /** Journal up to 100 events atomically; returns the last sequence. */
  appendBatch(events: JournalEvent[]): number {
    return safeSequence(call(() => this.imports.journalAppendBatch(events)));
  }

  /** Events with sequence >= fromSequence, at most `limit` (capped by the host). */
  read(fromSequence: number, limit: number): JournalReadResponse {
    return decodeJournalReadResponse(
      call(() => this.imports.journalRead(BigInt(fromSequence), limit)),
    );
  }

  /** Sequence of the newest event, 0 when the log is empty. */
  lastSequence(): number {
    return safeSequence(call(() => this.imports.journalLastSequence()));
  }

  /** Delete events through `throughSequence` (the newest stays); returns how many went. */
  compact(throughSequence: number): number {
    return safeSequence(call(() => this.imports.journalCompact(BigInt(throughSequence))));
  }

  /** True after a crash replay or while the instance is re-created (appends are suppressed). */
  isReplaying(): boolean {
    return this.imports.isReplaying();
  }

  /** The journaled outcome of effect `name`, or undefined when it must run and be recorded. */
  sideEffectLookup(name: string): Uint8Array | undefined {
    return call(() => this.imports.sideEffectLookup(name)) ?? undefined;
  }

  /** Journal the outcome of the effect the last lookup asked to run. */
  sideEffectRecord(name: string, outcome: Uint8Array): void {
    call(() => this.imports.sideEffectRecord(name, outcome));
  }

  /** Journal that the effect failed; a replay reports the same failure. */
  sideEffectRecordFailure(name: string, message: string): void {
    call(() => this.imports.sideEffectRecordFailure(name, message));
  }

  /** Mark the message being handled as one that changed state (kept by `journal: "on_change"`). */
  markChanged(): void {
    this.imports.markChanged();
  }

  /**
   * Run `fn` at most once across replays: a journaled outcome or failure is returned or thrown
   * instead. A lookup error (including a replayed "side-effect-failed: ...") is thrown unrun.
   */
  runSideEffect(name: string, fn: () => Uint8Array): Uint8Array {
    const journaled = this.sideEffectLookup(name);
    if (journaled !== undefined) return journaled;
    let outcome: Uint8Array;
    try {
      outcome = fn();
    } catch (e) {
      // A failed record outranks the effect error: the failure would not replay.
      this.sideEffectRecordFailure(name, e instanceof Error ? e.message : String(e));
      throw e;
    }
    this.sideEffectRecord(name, outcome);
    return outcome;
  }
}
