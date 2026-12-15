// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
package plexspaces

import (
	"strings"
	"testing"
	"time"
)

func TestSubmittedTaskIsPendingAndCancellable(t *testing.T) {
	ResetStubs()
	tasks := (&Host{}).Tasks()
	id, err := tasks.Submit("jobs", "run", []byte("in"), SubmitOptions{})
	if err != nil {
		t.Fatal(err)
	}
	rec, err := tasks.Get(id)
	if err != nil || rec.Status != TaskStatusPending || rec.TaskID != id {
		t.Fatalf("record %+v err %v", rec, err)
	}
	if err := tasks.Cancel(id); err != nil {
		t.Fatal(err)
	}
	if err := tasks.Cancel(id); err != nil {
		t.Fatalf("cancelling twice: %v", err)
	}
	if rec, _ := tasks.Get(id); rec.Status != TaskStatusCancelled {
		t.Fatalf("status %v", rec.Status)
	}
}

func TestIdempotencyKeyReturnsFirstTask(t *testing.T) {
	ResetStubs()
	tasks := (&Host{}).Tasks()
	first, _ := tasks.Submit("jobs", "run", nil, SubmitOptions{IdempotencyKey: "k"})
	again, _ := tasks.Submit("jobs", "run", nil, SubmitOptions{IdempotencyKey: "k"})
	other, _ := tasks.Submit("jobs", "run", nil, SubmitOptions{IdempotencyKey: "k2"})
	if first != again || first == other {
		t.Fatalf("ids %s %s %s", first, again, other)
	}
}

func TestHostErrorsKeepTheirText(t *testing.T) {
	ResetStubs()
	tasks := (&Host{}).Tasks()
	if _, err := tasks.Get("missing"); err == nil || err.Error() != "task not found" {
		t.Fatalf("get: %v", err)
	}
	if _, err := tasks.Submit("jobs", "run", nil, SubmitOptions{Delay: 8 * 24 * time.Hour}); err == nil || !strings.Contains(err.Error(), "7 days") {
		t.Fatalf("delay: %v", err)
	}
	if _, err := tasks.Submit("jobs", "run", nil, SubmitOptions{Delay: -time.Second}); err == nil {
		t.Fatal("negative delay accepted")
	}
	id, _ := tasks.Submit("jobs", "run", nil, SubmitOptions{})
	SetStubTaskStatus(id, TaskStatusRunning)
	if err := tasks.Cancel(id); err == nil || !strings.Contains(err.Error(), "already running") {
		t.Fatalf("cancel running: %v", err)
	}
}

func TestDecodeTaskRecordWire(t *testing.T) {
	var result []byte
	result = appendVarint(appendVarint(result, 1<<3), 1)
	result = appendLengthDelimited(result, 2, []byte("done"))
	var ts []byte
	ts = appendVarint(appendVarint(ts, 1<<3), 1_700_000_000)
	var wire []byte
	wire = appendLengthDelimited(wire, 1, []byte("t-1"))
	wire = appendLengthDelimited(wire, 2, []byte("spec is skipped"))
	wire = appendVarint(appendVarint(wire, 3<<3), uint64(TaskStatusSucceeded))
	wire = appendVarint(appendVarint(wire, 4<<3), 2)
	wire = appendLengthDelimited(wire, 5, result)
	wire = appendLengthDelimited(wire, 6, []byte("t"))
	wire = appendLengthDelimited(wire, 7, []byte("ns"))
	wire = appendLengthDelimited(wire, 10, ts)
	rec, err := decodeTaskRecordWire(wire)
	if err != nil {
		t.Fatal(err)
	}
	if rec.TaskID != "t-1" || rec.Status != TaskStatusSucceeded || rec.Attempts != 2 ||
		rec.TenantID != "t" || rec.Namespace != "ns" ||
		rec.Result == nil || !rec.Result.Success || string(rec.Result.Payload) != "done" ||
		rec.FinishedAt.Unix() != 1_700_000_000 {
		t.Fatalf("decoded %+v result %+v", rec, rec.Result)
	}
	if empty, err := decodeTaskRecordWire(nil); err != nil || empty.TaskID != "" {
		t.Fatalf("empty: %+v %v", empty, err)
	}
}
