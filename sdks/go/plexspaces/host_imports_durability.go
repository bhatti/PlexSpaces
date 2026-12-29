// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// host-durability WIT imports for TinyGo WASM. Each wrapper returns the value and the raw host
// error string ("" = ok); durability.go turns it into *HostError. See host_stubs_durability.go
// for the native stand-in.

//go:build wasm

package plexspaces

import (
	"runtime"
	"unsafe"
)

// Canonical-ABI result layouts (retArea is 16 bytes, 8-aligned):
//   result<u64, string>:         tag@0, u64@8, err ptr@8 len@12
//   result<list<u8>, string>:    tag@0, ptr@4 len@8 (ok and err)
//   result<option<list<u8>>,..>: tag@0, some@4, ptr@8 len@12; err ptr@4 len@8

func bytesArg(b []byte) (uintptr, uint32) {
	if len(b) == 0 {
		return 0, 0
	}
	return uintptr(unsafe.Pointer(&b[0])), uint32(len(b))
}

func readErrAt(retptr unsafe.Pointer, off uintptr) string {
	ptr := *(*uint32)(unsafe.Add(retptr, off))
	ln := *(*uint32)(unsafe.Add(retptr, off+4))
	return wasmBytesToString(ptr, ln)
}

// readResultU64 decodes result<u64, actor-error>.
func readResultU64(retptr unsafe.Pointer) (uint64, string) {
	switch *(*byte)(retptr) {
	case 0:
		return *(*uint64)(unsafe.Add(retptr, 8)), ""
	case 1:
		return 0, readErrAt(retptr, 8)
	}
	return 0, "invalid host result discriminant"
}

// readResultBytes decodes result<list<u8>, actor-error>, copying the bytes out of host memory.
func readResultBytes(retptr unsafe.Pointer) ([]byte, string) {
	switch *(*byte)(retptr) {
	case 0:
		return []byte(readErrAt(retptr, 4)), ""
	case 1:
		return nil, readErrAt(retptr, 4)
	}
	return nil, "invalid host result discriminant"
}

// readResultUnitRaw decodes result<_, actor-error> to the raw error string.
func readResultUnitRaw(retptr unsafe.Pointer) string {
	switch *(*byte)(retptr) {
	case 0:
		return ""
	case 1:
		return readErrAt(retptr, 4)
	}
	return "invalid host result discriminant"
}

//go:wasmimport plexspaces:actor/host-durability@0.1.0 journal-append
func rawHostJournalAppend(eventType string, dataPtr uintptr, dataLen uint32, retptr unsafe.Pointer)

func hostJournalAppend(eventType string, data []byte) (uint64, string) {
	p, l := bytesArg(data)
	rawHostJournalAppend(eventType, p, l, unsafe.Pointer(&retArea))
	runtime.KeepAlive(data)
	return readResultU64(unsafe.Pointer(&retArea))
}

//go:wasmimport plexspaces:actor/host-durability@0.1.0 journal-append-batch
func rawHostJournalAppendBatch(eventsPtr uintptr, eventsLen uint32, retptr unsafe.Pointer)

// journal-event is {event-type: string, data: list<u8>}: 16 bytes, four u32 words per element.
func hostJournalAppendBatch(events []JournalEvent) (uint64, string) {
	words := make([]uint32, 0, 4*len(events))
	for _, e := range events {
		dp, dl := bytesArg(e.Data)
		words = append(words,
			uint32(uintptr(unsafe.Pointer(unsafe.StringData(e.EventType)))), uint32(len(e.EventType)),
			uint32(dp), dl)
	}
	var p uintptr
	if len(words) > 0 {
		p = uintptr(unsafe.Pointer(&words[0]))
	}
	rawHostJournalAppendBatch(p, uint32(len(events)), unsafe.Pointer(&retArea))
	runtime.KeepAlive(words)
	runtime.KeepAlive(events)
	return readResultU64(unsafe.Pointer(&retArea))
}

//go:wasmimport plexspaces:actor/host-durability@0.1.0 journal-read
func rawHostJournalRead(fromSequence uint64, limit uint32, retptr unsafe.Pointer)

func hostJournalRead(fromSequence uint64, limit uint32) ([]byte, string) {
	rawHostJournalRead(fromSequence, limit, unsafe.Pointer(&retArea))
	return readResultBytes(unsafe.Pointer(&retArea))
}

//go:wasmimport plexspaces:actor/host-durability@0.1.0 journal-last-sequence
func rawHostJournalLastSequence(retptr unsafe.Pointer)

func hostJournalLastSequence() (uint64, string) {
	rawHostJournalLastSequence(unsafe.Pointer(&retArea))
	return readResultU64(unsafe.Pointer(&retArea))
}

//go:wasmimport plexspaces:actor/host-durability@0.1.0 journal-compact
func rawHostJournalCompact(throughSequence uint64, retptr unsafe.Pointer)

func hostJournalCompact(throughSequence uint64) (uint64, string) {
	rawHostJournalCompact(throughSequence, unsafe.Pointer(&retArea))
	return readResultU64(unsafe.Pointer(&retArea))
}

//go:wasmimport plexspaces:actor/host-durability@0.1.0 is-replaying
func hostIsReplaying() bool

//go:wasmimport plexspaces:actor/host-durability@0.1.0 side-effect-lookup
func rawHostSideEffectLookup(name string, retptr unsafe.Pointer)

func hostSideEffectLookup(name string) ([]byte, bool, string) {
	rawHostSideEffectLookup(name, unsafe.Pointer(&retArea))
	ptr := unsafe.Pointer(&retArea)
	switch *(*byte)(ptr) {
	case 0:
		if *(*byte)(unsafe.Add(ptr, 4)) == 0 {
			return nil, false, ""
		}
		return []byte(readErrAt(ptr, 8)), true, ""
	case 1:
		return nil, false, readErrAt(ptr, 4)
	}
	return nil, false, "invalid host result discriminant"
}

//go:wasmimport plexspaces:actor/host-durability@0.1.0 side-effect-record
func rawHostSideEffectRecord(name string, outPtr uintptr, outLen uint32, retptr unsafe.Pointer)

func hostSideEffectRecord(name string, outcome []byte) string {
	p, l := bytesArg(outcome)
	rawHostSideEffectRecord(name, p, l, unsafe.Pointer(&retArea))
	runtime.KeepAlive(outcome)
	return readResultUnitRaw(unsafe.Pointer(&retArea))
}

//go:wasmimport plexspaces:actor/host-durability@0.1.0 mark-changed
func hostMarkChanged()

//go:wasmimport plexspaces:actor/host-durability@0.1.0 side-effect-record-failure
func rawHostSideEffectRecordFailure(name, message string, retptr unsafe.Pointer)

func hostSideEffectRecordFailure(name, message string) string {
	rawHostSideEffectRecordFailure(name, message, unsafe.Pointer(&retArea))
	return readResultUnitRaw(unsafe.Pointer(&retArea))
}
