// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Tests for the host-durability wrappers (journal + replay-safe side effects).

//go:build !wasm

package plexspaces

import (
	"errors"
	"strings"
	"testing"
	"time"
)

func newDurability(t *testing.T) *Durability {
	t.Helper()
	ResetStubs()
	return NewHost().Durability()
}

func TestJournalAppendBatchAndRead(t *testing.T) {
	d := newDurability(t)
	seq, err := d.Append("opened", []byte("a"))
	if err != nil || seq != 1 {
		t.Fatalf("append: seq=%d err=%v", seq, err)
	}
	last, err := d.AppendBatch([]JournalEvent{{"x", []byte("b")}, {"y", []byte("c")}})
	if err != nil || last != 3 {
		t.Fatalf("batch: last=%d err=%v", last, err)
	}
	page, err := d.Read(2, 10)
	if err != nil {
		t.Fatal(err)
	}
	if len(page.Events) != 2 || page.NextSequence != 0 {
		t.Fatalf("page: %+v", page)
	}
	if e := page.Events[1]; e.Sequence != 3 || e.EventType != "y" || string(e.EventData) != "c" {
		t.Fatalf("event: %+v", e)
	}
	page, err = d.Read(1, 2)
	if err != nil || len(page.Events) != 2 || page.NextSequence != 3 {
		t.Fatalf("limited page: %+v err=%v", page, err)
	}
}

func TestJournalLastSequenceAndCompact(t *testing.T) {
	d := newDurability(t)
	if n, err := d.LastSequence(); err != nil || n != 0 {
		t.Fatalf("empty log: %d %v", n, err)
	}
	if _, err := d.AppendBatch([]JournalEvent{{"a", nil}, {"b", nil}, {"c", nil}}); err != nil {
		t.Fatal(err)
	}
	if n, _ := d.LastSequence(); n != 3 {
		t.Fatalf("last sequence %d", n)
	}
	deleted, err := d.Compact(2)
	if err != nil || deleted != 2 {
		t.Fatalf("compact: %d %v", deleted, err)
	}
}

func TestIsReplayingAndReplayAppendIsNoop(t *testing.T) {
	d := newDurability(t)
	d.Append("a", nil)
	if d.IsReplaying() {
		t.Fatal("not replaying by default")
	}
	setStubReplaying(true)
	if !d.IsReplaying() {
		t.Fatal("expected replaying")
	}
	if seq, err := d.Append("b", nil); err != nil || seq != 1 {
		t.Fatalf("replayed append returns last sequence: %d %v", seq, err)
	}
}

func TestMarkChangedReachesTheHost(t *testing.T) {
	d := newDurability(t)
	d.MarkChanged()
	if stubJournal.changes != 1 {
		t.Fatalf("changes = %d, want 1", stubJournal.changes)
	}
}

func TestSideEffectLookupNoneThenSome(t *testing.T) {
	d := newDurability(t)
	out, found, err := d.SideEffectLookup("charge")
	if err != nil || found || out != nil {
		t.Fatalf("expected none: %v %v %v", out, found, err)
	}
	if err := d.SideEffectRecord("charge", []byte("ok-1")); err != nil {
		t.Fatal(err)
	}
	out, found, err = d.SideEffectLookup("charge")
	if err != nil || !found || string(out) != "ok-1" {
		t.Fatalf("expected some: %q %v %v", out, found, err)
	}
}

func TestSideEffectLookupReturnsEmptyOutcomeAsFound(t *testing.T) {
	d := newDurability(t)
	if err := d.SideEffectRecord("noop", []byte{}); err != nil {
		t.Fatal(err)
	}
	out, found, err := d.SideEffectLookup("noop")
	if err != nil || !found || len(out) != 0 {
		t.Fatalf("empty outcome must still be found: %v %v %v", out, found, err)
	}
}

func TestRunSideEffectSuccessRecordsOutcome(t *testing.T) {
	d := newDurability(t)
	calls := 0
	out, err := d.RunSideEffect("charge", func() ([]byte, error) {
		calls++
		return []byte("receipt"), nil
	})
	if err != nil || string(out) != "receipt" || calls != 1 {
		t.Fatalf("out=%q err=%v calls=%d", out, err, calls)
	}
	if got, found, _ := d.SideEffectLookup("charge"); !found || string(got) != "receipt" {
		t.Fatalf("outcome not recorded: %q %v", got, found)
	}
}

func TestRunSideEffectFailureIsRecordedAndReturned(t *testing.T) {
	d := newDurability(t)
	boom := errors.New("gateway down")
	out, err := d.RunSideEffect("charge", func() ([]byte, error) { return nil, boom })
	if out != nil || err != boom {
		t.Fatalf("out=%q err=%v", out, err)
	}
	if got := stubSideEffect("charge"); got.failure != "gateway down" || !got.failed {
		t.Fatalf("failure not recorded: %+v", got)
	}
}

func TestRunSideEffectReplayedSuccessSkipsFn(t *testing.T) {
	d := newDurability(t)
	d.SideEffectRecord("charge", []byte("receipt"))
	out, err := d.RunSideEffect("charge", func() ([]byte, error) {
		t.Fatal("fn must not run on replay")
		return nil, nil
	})
	if err != nil || string(out) != "receipt" {
		t.Fatalf("out=%q err=%v", out, err)
	}
}

func TestRunSideEffectReplayedFailureReturnsRecordedError(t *testing.T) {
	d := newDurability(t)
	d.SideEffectRecordFailure("charge", "gateway down")
	out, err := d.RunSideEffect("charge", func() ([]byte, error) {
		t.Fatal("fn must not run on replay")
		return nil, nil
	})
	var he *HostError
	if out != nil || !errors.As(err, &he) || !strings.HasPrefix(he.Message, "side-effect-failed:") {
		t.Fatalf("out=%q err=%v", out, err)
	}
	if !strings.Contains(he.Message, "gateway down") {
		t.Fatalf("message lost: %q", he.Message)
	}
}

func TestHostErrorsPassThroughUnchanged(t *testing.T) {
	d := newDurability(t)
	setStubJournalError("not-configured: no journal storage")
	check := func(name string, err error) {
		t.Helper()
		var he *HostError
		if !errors.As(err, &he) || he.Message != "not-configured: no journal storage" {
			t.Fatalf("%s: err=%v", name, err)
		}
	}
	_, err := d.Append("a", nil)
	check("append", err)
	_, err = d.AppendBatch([]JournalEvent{{"a", nil}})
	check("batch", err)
	_, err = d.Read(0, 1)
	check("read", err)
	_, err = d.LastSequence()
	check("last", err)
	_, err = d.Compact(1)
	check("compact", err)
	_, _, err = d.SideEffectLookup("n")
	check("lookup", err)
	check("record", d.SideEffectRecord("n", nil))
	check("record-failure", d.SideEffectRecordFailure("n", "m"))
	_, err = d.RunSideEffect("n", func() ([]byte, error) {
		t.Fatal("fn must not run when lookup fails")
		return nil, nil
	})
	check("run", err)
}

func TestRunSideEffectRecordErrorIsReturned(t *testing.T) {
	d := newDurability(t)
	setStubRecordError("conflict: step mismatch")
	_, err := d.RunSideEffect("n", func() ([]byte, error) { return []byte("x"), nil })
	var he *HostError
	if !errors.As(err, &he) || he.Message != "conflict: step mismatch" {
		t.Fatalf("err=%v", err)
	}
}

// Hand-encoded plexspaces.journaling.v1.JournalReadResponse, independent of the stub encoder.
func TestDecodeJournalReadResponseWire(t *testing.T) {
	ev1 := wireString(nil, 1, "ev-1")
	ev1 = wireString(ev1, 2, "actor-a")
	ev1 = wireVarint(ev1, 3, 7)
	ev1 = wireString(ev1, 4, "opened")
	ev1 = wireBytes(ev1, 5, []byte{0, 1, 2})
	ts := wireVarint(nil, 1, 1700000000)
	ts = wireVarint(ts, 2, 500)
	ev1 = wireBytes(ev1, 6, ts)
	ev1 = wireString(ev1, 7, "msg-9")
	entry := wireString(nil, 1, "k")
	entry = wireString(entry, 2, "v")
	ev1 = wireBytes(ev1, 8, entry)

	ev2 := wireVarint(nil, 3, 8)
	ev2 = wireString(ev2, 4, "closed")

	wire := wireBytes(nil, 1, ev1)
	wire = wireBytes(wire, 1, ev2)
	wire = wireVarint(wire, 2, 9)

	got, err := decodeJournalReadResponseWire(wire)
	if err != nil {
		t.Fatal(err)
	}
	if len(got.Events) != 2 || got.NextSequence != 9 {
		t.Fatalf("got %+v", got)
	}
	e := got.Events[0]
	if e.ID != "ev-1" || e.ActorID != "actor-a" || e.Sequence != 7 || e.EventType != "opened" ||
		string(e.EventData) != "\x00\x01\x02" || e.CausedBy != "msg-9" || e.Metadata["k"] != "v" {
		t.Fatalf("event 1: %+v", e)
	}
	if !e.Timestamp.Equal(time.Unix(1700000000, 500)) {
		t.Fatalf("timestamp %v", e.Timestamp)
	}
	if got.Events[1].Sequence != 8 || got.Events[1].EventType != "closed" {
		t.Fatalf("event 2: %+v", got.Events[1])
	}
}

func TestDecodeJournalReadResponseWireRejectsTruncated(t *testing.T) {
	wire := wireBytes(nil, 1, []byte{0x08, 0x01})
	wire = wire[:len(wire)-1]
	if _, err := decodeJournalReadResponseWire(wire); err == nil {
		t.Fatal("expected a decode error")
	}
}

func wireVarint(buf []byte, field int, v uint64) []byte {
	return appendVarint(appendVarint(buf, uint64(field<<3)), v)
}

func wireBytes(buf []byte, field int, v []byte) []byte {
	return appendLengthDelimited(buf, field, v)
}

func wireString(buf []byte, field int, v string) []byte {
	return appendLengthDelimited(buf, field, []byte(v))
}

func setStubReplaying(v bool) {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	stubJournal.replaying = v
}

func setStubJournalError(msg string) {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	stubJournal.err = msg
}

func setStubRecordError(msg string) {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	stubJournal.recordErr = msg
}

func stubSideEffect(name string) stubEffect {
	stubJournal.mu.Lock()
	defer stubJournal.mu.Unlock()
	return stubJournal.effects[name]
}

func TestJournalAppendEnforcesTheHostLimits(t *testing.T) {
	d := newDurability(t)
	if _, err := d.AppendBatch(nil); err == nil || !strings.Contains(err.Error(), "no events") {
		t.Fatalf("empty batch: %v", err)
	}
	big := make([]JournalEvent, maxAppendBatch+1)
	for i := range big {
		big[i] = JournalEvent{"x", nil}
	}
	if _, err := d.AppendBatch(big); err == nil || !strings.Contains(err.Error(), "limit-exceeded") {
		t.Fatalf("oversized batch: %v", err)
	}
	if _, err := d.Append("", nil); err == nil || !strings.Contains(err.Error(), "event-type") {
		t.Fatalf("empty event type: %v", err)
	}
	if _, err := d.Append("x", make([]byte, maxEventDataBytes+1)); err == nil ||
		!strings.Contains(err.Error(), "limit-exceeded") {
		t.Fatalf("oversized event: %v", err)
	}
	// The log holds at most maxLogEvents events until it is compacted.
	for i := 0; i < maxLogEvents/maxAppendBatch; i++ {
		batch := make([]JournalEvent, maxAppendBatch)
		for j := range batch {
			batch[j] = JournalEvent{"x", nil}
		}
		if _, err := d.AppendBatch(batch); err != nil {
			t.Fatalf("batch %d: %v", i, err)
		}
	}
	if _, err := d.Append("x", nil); err == nil || !strings.Contains(err.Error(), "compact it") {
		t.Fatalf("full log: %v", err)
	}
	if _, err := d.Compact(5000); err != nil {
		t.Fatal(err)
	}
	if _, err := d.Append("x", nil); err != nil {
		t.Fatalf("after compaction: %v", err)
	}
}
