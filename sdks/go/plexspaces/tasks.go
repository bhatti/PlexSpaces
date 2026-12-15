// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Background tasks (WIT interface host-tasks): durable work run by the workers of an elastic
// pool, in the calling actor's own tenant and namespace.
//
// Thin wrappers: the host owns the semantics. Host errors keep the host's text and surface as
// *HostError unchanged.

package plexspaces

import "time"

// TaskStatus is plexspaces.tasks.v1.TaskStatus.
type TaskStatus int32

// Task statuses.
const (
	TaskStatusUnspecified TaskStatus = 0
	TaskStatusPending     TaskStatus = 1
	TaskStatusRunning     TaskStatus = 2
	TaskStatusSucceeded   TaskStatus = 3
	TaskStatusFailed      TaskStatus = 4
	TaskStatusCancelled   TaskStatus = 5
)

// TaskResult is what a finished task returned (or why it failed).
type TaskResult struct {
	Success      bool
	Payload      []byte
	ErrorMessage string
}

// TaskRecord is a task as the host reports it (plexspaces.tasks.v1.TaskRecord, without the
// caller's own spec). Unset timestamps are the zero time.
type TaskRecord struct {
	TaskID      string
	Status      TaskStatus
	Attempts    uint32
	Result      *TaskResult
	TenantID    string
	Namespace   string
	SubmittedAt time.Time
	StartedAt   time.Time
	FinishedAt  time.Time
}

// SubmitOptions are the optional arguments of Tasks.Submit.
type SubmitOptions struct {
	// IdempotencyKey makes a repeated submit return the first task id.
	IdempotencyKey string
	// Delay defers the first run (at most 7 days).
	Delay time.Duration
}

// Tasks is the client of the node's background task queues.
type Tasks struct{}

// Tasks returns the background-task accessor.
func (h *Host) Tasks() *Tasks { return &Tasks{} }

// Submit queues method with payload on queue and returns the task id.
func (t *Tasks) Submit(queue, method string, payload []byte, opts SubmitOptions) (string, error) {
	if opts.Delay < 0 {
		return "", &HostError{"delay must be non-negative"}
	}
	id, msg := hostTaskSubmit(queue, method, payload, opts.IdempotencyKey, uint64(opts.Delay.Milliseconds()))
	if err := hostResultError(msg); err != nil {
		return "", err
	}
	return id, nil
}

// Get returns the task's record: status, attempts and, once finished, its result.
func (t *Tasks) Get(taskID string) (*TaskRecord, error) {
	wire, msg := hostTaskGet(taskID)
	if err := hostResultError(msg); err != nil {
		return nil, err
	}
	return decodeTaskRecordWire(wire)
}

// Cancel cancels a task that has not started; a running or finished one is an error.
func (t *Tasks) Cancel(taskID string) error {
	return hostResultError(hostTaskCancel(taskID))
}
