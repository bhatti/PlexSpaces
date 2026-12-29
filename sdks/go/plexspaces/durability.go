// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Durable event log and replay-safe side effects (WIT interface host-durability).
//
// Thin wrappers: the host owns the semantics. Host errors keep their stable prefixes
// (not-configured, invalid-argument, limit-exceeded, conflict, storage, side-effect-failed,
// side-effect-diverged) and surface as *HostError unchanged.

package plexspaces

import "time"

// JournalEvent is one event of an append batch.
type JournalEvent struct {
	EventType string
	Data      []byte
}

// ActorEvent is one journaled event (plexspaces.journaling.v1.ActorEvent).
type ActorEvent struct {
	ID        string
	ActorID   string
	Sequence  uint64
	EventType string
	EventData []byte
	Timestamp time.Time
	CausedBy  string
	Metadata  map[string]string
}

// JournalReadResponse is one page of the log (plexspaces.journaling.v1.JournalReadResponse).
// NextSequence is the `fromSequence` of the next page, 0 when the log ends in this page.
type JournalReadResponse struct {
	Events       []ActorEvent
	NextSequence uint64
}

// Durability is the accessor for the actor's own event log and side-effect journal.
type Durability struct{}

// Durability returns the durable-log accessor.
func (h *Host) Durability() *Durability { return &Durability{} }

// Append journals an event and returns its sequence (a no-op while replaying).
func (d *Durability) Append(eventType string, data []byte) (uint64, error) {
	seq, msg := hostJournalAppend(eventType, data)
	return seq, hostResultError(msg)
}

// AppendBatch journals up to 100 events atomically and returns the last sequence.
func (d *Durability) AppendBatch(events []JournalEvent) (uint64, error) {
	seq, msg := hostJournalAppendBatch(events)
	return seq, hostResultError(msg)
}

// Read returns events with sequence >= fromSequence, at most limit (capped by the host).
func (d *Durability) Read(fromSequence uint64, limit uint32) (*JournalReadResponse, error) {
	wire, msg := hostJournalRead(fromSequence, limit)
	if err := hostResultError(msg); err != nil {
		return nil, err
	}
	return decodeJournalReadResponseWire(wire)
}

// LastSequence returns the newest event's sequence, 0 when the log is empty.
func (d *Durability) LastSequence() (uint64, error) {
	seq, msg := hostJournalLastSequence()
	return seq, hostResultError(msg)
}

// Compact deletes events through throughSequence (the newest stays) and returns the count.
func (d *Durability) Compact(throughSequence uint64) (uint64, error) {
	n, msg := hostJournalCompact(throughSequence)
	return n, hostResultError(msg)
}

// IsReplaying reports a crash replay or an instance re-creation (appends are suppressed).
func (d *Durability) IsReplaying() bool { return hostIsReplaying() }

// SideEffectLookup returns the journaled outcome of effect name; found is false when the
// effect must run and be recorded.
func (d *Durability) SideEffectLookup(name string) (outcome []byte, found bool, err error) {
	outcome, found, msg := hostSideEffectLookup(name)
	return outcome, found, hostResultError(msg)
}

// SideEffectRecord journals the outcome of the effect the last lookup asked to run.
func (d *Durability) SideEffectRecord(name string, outcome []byte) error {
	return hostResultError(hostSideEffectRecord(name, outcome))
}

// SideEffectRecordFailure journals that the effect failed; a replay reports the same failure.
func (d *Durability) SideEffectRecordFailure(name, message string) error {
	return hostResultError(hostSideEffectRecordFailure(name, message))
}

// MarkChanged tells the journal the message being handled changed the actor's state, so an
// actor journaling "on_change" keeps it for recovery. A side effect keeps its message on its own.
func (d *Durability) MarkChanged() { hostMarkChanged() }

// RunSideEffect runs fn at most once across replays: a journaled outcome (or failure) is
// returned instead of running fn. A lookup error, including a replayed
// "side-effect-failed: ..." one, is returned without running fn.
func (d *Durability) RunSideEffect(name string, fn func() ([]byte, error)) ([]byte, error) {
	outcome, found, err := d.SideEffectLookup(name)
	if err != nil {
		return nil, err
	}
	if found {
		return outcome, nil
	}
	outcome, fnErr := fn()
	if fnErr != nil {
		// A failed record outranks fnErr: the failure would not replay.
		if err := d.SideEffectRecordFailure(name, fnErr.Error()); err != nil {
			return nil, err
		}
		return nil, fnErr
	}
	if err := d.SideEffectRecord(name, outcome); err != nil {
		return nil, err
	}
	return outcome, nil
}

// hostResultError turns a raw host error string ("" = ok) into the SDK's error type.
func hostResultError(msg string) error {
	if msg == "" {
		return nil
	}
	return &HostError{msg}
}
