// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// host-tasks WIT imports for TinyGo WASM. Each wrapper returns the value and the raw host error
// string ("" = ok); tasks.go turns it into *HostError. See host_stubs_tasks.go for the native
// stand-in. Result layouts are those of host_imports_durability.go.

//go:build wasm

package plexspaces

import (
	"runtime"
	"unsafe"
)

//go:wasmimport plexspaces:actor/host-tasks@0.1.0 task-submit
func rawHostTaskSubmit(queue, method string, payloadPtr uintptr, payloadLen uint32, idempotencyKey string, delayMs uint64, retptr unsafe.Pointer)

// hostTaskSubmit decodes result<string, actor-error>.
func hostTaskSubmit(queue, method string, payload []byte, idempotencyKey string, delayMs uint64) (string, string) {
	p, l := bytesArg(payload)
	rawHostTaskSubmit(queue, method, p, l, idempotencyKey, delayMs, unsafe.Pointer(&retArea))
	runtime.KeepAlive(payload)
	id, errText := readResultBytes(unsafe.Pointer(&retArea))
	return string(id), errText
}

//go:wasmimport plexspaces:actor/host-tasks@0.1.0 task-get
func rawHostTaskGet(taskID string, retptr unsafe.Pointer)

func hostTaskGet(taskID string) ([]byte, string) {
	rawHostTaskGet(taskID, unsafe.Pointer(&retArea))
	return readResultBytes(unsafe.Pointer(&retArea))
}

//go:wasmimport plexspaces:actor/host-tasks@0.1.0 task-cancel
func rawHostTaskCancel(taskID string, retptr unsafe.Pointer)

func hostTaskCancel(taskID string) string {
	rawHostTaskCancel(taskID, unsafe.Pointer(&retArea))
	return readResultUnitRaw(unsafe.Pointer(&retArea))
}
