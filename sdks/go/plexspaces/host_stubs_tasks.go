// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// In-memory stand-in for the host-tasks WIT interface (native builds and unit tests). Submitted
// tasks stay PENDING: nothing runs them under test; a test moves one on with SetStubTaskStatus.

//go:build !wasm

package plexspaces

import (
	"fmt"
	"sync"
	"time"
)

// maxTaskDelay is the host's bound on a task's initial delay.
const maxTaskDelay = 7 * 24 * time.Hour

var stubTasks = struct {
	mu      sync.Mutex
	records map[string]*TaskRecord
	keys    map[string]string
}{records: map[string]*TaskRecord{}, keys: map[string]string{}}

// resetStubTasks clears the task stub; ResetStubs calls it.
func resetStubTasks() {
	stubTasks.mu.Lock()
	defer stubTasks.mu.Unlock()
	stubTasks.records = map[string]*TaskRecord{}
	stubTasks.keys = map[string]string{}
}

// SetStubTaskStatus moves a stub task to status (for tests of code that polls Get).
func SetStubTaskStatus(taskID string, status TaskStatus) {
	stubTasks.mu.Lock()
	defer stubTasks.mu.Unlock()
	if r, ok := stubTasks.records[taskID]; ok {
		r.Status = status
	}
}

func hostTaskSubmit(queue, method string, _ []byte, idempotencyKey string, delayMs uint64) (string, string) {
	if queue == "" {
		return "", "unknown task queue: "
	}
	if method == "" || len(method) > 64 {
		return "", "invalid task spec: method must be 1..64 characters"
	}
	if time.Duration(delayMs)*time.Millisecond > maxTaskDelay {
		return "", "invalid task spec: initial_delay must be within 7 days"
	}
	stubTasks.mu.Lock()
	defer stubTasks.mu.Unlock()
	key := queue + "/" + idempotencyKey
	if idempotencyKey != "" {
		if id, ok := stubTasks.keys[key]; ok {
			return id, ""
		}
	}
	id := fmt.Sprintf("mock-task-%d", len(stubTasks.records)+1)
	stubTasks.records[id] = &TaskRecord{TaskID: id, Status: TaskStatusPending}
	if idempotencyKey != "" {
		stubTasks.keys[key] = id
	}
	return id, ""
}

func hostTaskGet(taskID string) ([]byte, string) {
	stubTasks.mu.Lock()
	defer stubTasks.mu.Unlock()
	r, ok := stubTasks.records[taskID]
	if !ok {
		return nil, "task not found"
	}
	var wire []byte
	wire = appendLengthDelimited(wire, 1, []byte(r.TaskID))
	wire = appendVarint(appendVarint(wire, 3<<3), uint64(r.Status))
	if r.Attempts != 0 {
		wire = appendVarint(appendVarint(wire, 4<<3), uint64(r.Attempts))
	}
	return wire, ""
}

func hostTaskCancel(taskID string) string {
	stubTasks.mu.Lock()
	defer stubTasks.mu.Unlock()
	r, ok := stubTasks.records[taskID]
	switch {
	case !ok:
		return "task not found"
	case r.Status == TaskStatusCancelled:
		return ""
	case r.Status != TaskStatusPending:
		return "task already running or finished"
	}
	r.Status = TaskStatusCancelled
	return ""
}
