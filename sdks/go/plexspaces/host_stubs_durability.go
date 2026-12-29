// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// In-memory stand-in for the host-durability WIT interface (native builds and unit tests).
// Side effects are keyed by name here; the real host keys them by step order within a message.

//go:build !wasm

package plexspaces

import (
	"fmt"
	"sync"
)

type stubEffect struct {
	outcome []byte
	failed  bool
	failure string
}

var stubJournal = struct {
	mu        sync.Mutex
	events    []ActorEvent
	last      uint64
	replaying bool
	err       string // returned by every journal and side-effect call when set
	recordErr string // returned by side-effect record calls only when set
	effects   map[string]stubEffect
	changes   int // mark-changed calls
}{effects: map[string]stubEffect{}}

// resetStubJournal clears the durability stub; ResetStubs calls it.
func resetStubJournal() {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	stubJournal.events = nil
	stubJournal.last = 0
	stubJournal.replaying = false
	stubJournal.err = ""
	stubJournal.recordErr = ""
	stubJournal.effects = map[string]stubEffect{}
	stubJournal.changes = 0
}

// appendLocked journals one event; the caller holds the lock and has checked replaying.
func appendLocked(eventType string, data []byte) {
	stubJournal.last++
	stubJournal.events = append(stubJournal.events, ActorEvent{
		Sequence: stubJournal.last, EventType: eventType, EventData: append([]byte{}, data...),
	})
}

// The host's append limits (crates/wasm-runtime/src/guest_journal.rs), so a guest that exceeds
// one fails under test as it would on a node.
const (
	maxEventDataBytes = 256 * 1024
	maxEventTypeBytes = 256
	maxAppendBatch    = 100
	maxLogEvents      = 10_000
)

// checkAppendLocked validates a batch like the host does; the caller holds the lock.
func checkAppendLocked(events []JournalEvent) string {
	if len(events) == 0 {
		return "invalid-argument: no events"
	}
	if len(events) > maxAppendBatch {
		return fmt.Sprintf("limit-exceeded: a batch holds at most %d events", maxAppendBatch)
	}
	for _, e := range events {
		if e.EventType == "" || len(e.EventType) > maxEventTypeBytes {
			return fmt.Sprintf("invalid-argument: event-type must be 1 to %d bytes", maxEventTypeBytes)
		}
		if len(e.Data) > maxEventDataBytes {
			return fmt.Sprintf("limit-exceeded: an event holds at most %d bytes", maxEventDataBytes)
		}
	}
	if !stubJournal.replaying && len(stubJournal.events)+len(events) > maxLogEvents {
		return fmt.Sprintf("limit-exceeded: the event log holds at most %d events: compact it", maxLogEvents)
	}
	return ""
}

func hostJournalAppend(eventType string, data []byte) (uint64, string) {
	return hostJournalAppendBatch([]JournalEvent{{EventType: eventType, Data: data}})
}

func hostJournalAppendBatch(events []JournalEvent) (uint64, string) {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	if stubJournal.err != "" {
		return 0, stubJournal.err
	}
	if msg := checkAppendLocked(events); msg != "" {
		return 0, msg
	}
	if !stubJournal.replaying {
		for _, e := range events {
			appendLocked(e.EventType, e.Data)
		}
	}
	return stubJournal.last, ""
}

func hostJournalRead(fromSequence uint64, limit uint32) ([]byte, string) {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	if stubJournal.err != "" {
		return nil, stubJournal.err
	}
	if limit == 0 {
		return nil, "invalid-argument: limit must be at least 1"
	}
	if limit > 100 { // the host's read cap
		limit = 100
	}
	var page []ActorEvent
	var next uint64
	for _, e := range stubJournal.events {
		if e.Sequence < fromSequence {
			continue
		}
		if uint32(len(page)) == limit {
			next = e.Sequence
			break
		}
		page = append(page, e)
	}
	var wire []byte
	for _, e := range page {
		var ev []byte
		ev = appendVarint(appendVarint(ev, 3<<3), e.Sequence)
		ev = appendLengthDelimited(ev, 4, []byte(e.EventType))
		ev = appendLengthDelimited(ev, 5, e.EventData)
		wire = appendLengthDelimited(wire, 1, ev)
	}
	if next != 0 {
		wire = appendVarint(appendVarint(wire, 2<<3), next)
	}
	return wire, ""
}

func hostJournalLastSequence() (uint64, string) {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	return stubJournal.last, stubJournal.err
}

func hostJournalCompact(throughSequence uint64) (uint64, string) {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	if stubJournal.err != "" {
		return 0, stubJournal.err
	}
	if throughSequence >= stubJournal.last {
		return 0, "invalid-argument: through-sequence must be below the newest event"
	}
	var kept []ActorEvent
	var deleted uint64
	for _, e := range stubJournal.events {
		if e.Sequence <= throughSequence {
			deleted++
			continue
		}
		kept = append(kept, e)
	}
	stubJournal.events = kept
	return deleted, ""
}

func hostIsReplaying() bool {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	return stubJournal.replaying
}

func hostSideEffectLookup(name string) ([]byte, bool, string) {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	if stubJournal.err != "" {
		return nil, false, stubJournal.err
	}
	e, ok := stubJournal.effects[name]
	switch {
	case !ok:
		return nil, false, ""
	case e.failed:
		return nil, false, "side-effect-failed: " + e.failure
	}
	return e.outcome, true, ""
}

func hostSideEffectRecord(name string, outcome []byte) string {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	if msg := recordErrorLocked(); msg != "" {
		return msg
	}
	stubJournal.effects[name] = stubEffect{outcome: append([]byte{}, outcome...)}
	return ""
}

func hostSideEffectRecordFailure(name, message string) string {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	if msg := recordErrorLocked(); msg != "" {
		return msg
	}
	stubJournal.effects[name] = stubEffect{failed: true, failure: message}
	return ""
}

func hostMarkChanged() {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	stubJournal.changes++
}

func recordErrorLocked() string {
	if stubJournal.err != "" {
		return stubJournal.err
	}
	return stubJournal.recordErr
}
