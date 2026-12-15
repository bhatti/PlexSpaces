// SPDX-License-Identifier: AGPL-3.0-or-later
// Abstractions (Go WASM): state snapshot.
//
// The runtime replaces the WASM instance after every message and restores the actor from
// GetState/SetState, which in a WASM build serialize only what WASMStateful lists. Native builds
// (the unit tests) keep the SDK's JSON-based GetState/SetState, so this file is WASM-only: the
// WasmJSON helpers it uses exist only there.

//go:build wasm

package main

import (
	"strings"

	"github.com/bhatti/PlexSpaces/sdks/go/plexspaces"
)

// MarshalStateWASM is the snapshot the runtime takes after every message: the WASM instance is
// replaced per message, so only what is listed here survives to the next one.
func (a *abstractionsActor) MarshalStateWASM() string {
	return marshal(map[string]any{
		"application_id":   a.ApplicationID,
		"actor_id":         a.ActorID,
		"role":             a.Role,
		"count":            a.Count,
		"workflow_status":  a.WorkflowStatus,
		"workflow_signals": a.WorkflowSignals,
		"received":         a.Received,
		"timer_ticks":      a.TimerTicks,
		"reminder_ticks":   a.ReminderTicks,
		"joined_group":     a.JoinedGroup,
		"last_spawned_id":  a.LastSpawnedID,
	})
}

// UnmarshalStateWASM restores a snapshot taken by MarshalStateWASM. It reads with the SDK's
// WASM-safe helpers because encoding/json is not safe to decode with in this build.
func (a *abstractionsActor) UnmarshalStateWASM(stateJSON string) bool {
	a.ApplicationID = plexspaces.WasmJSONExtractStr(stateJSON, "application_id")
	a.ActorID = plexspaces.WasmJSONExtractStr(stateJSON, "actor_id")
	a.Role = plexspaces.WasmJSONExtractStr(stateJSON, "role")
	a.Count = plexspaces.WasmJSONExtractInt(stateJSON, "count")
	a.WorkflowStatus = plexspaces.WasmJSONExtractStr(stateJSON, "workflow_status")
	a.WorkflowSignals = stringArray(stateJSON, "workflow_signals")
	a.Received = stringArray(stateJSON, "received")
	a.TimerTicks = plexspaces.WasmJSONExtractInt(stateJSON, "timer_ticks")
	a.ReminderTicks = plexspaces.WasmJSONExtractInt(stateJSON, "reminder_ticks")
	a.JoinedGroup = plexspaces.WasmJSONExtractStr(stateJSON, "joined_group")
	a.LastSpawnedID = plexspaces.WasmJSONExtractStr(stateJSON, "last_spawned_id")
	return true
}

// stringArray reads the JSON string array at key; an absent or empty array is an empty slice.
func stringArray(obj, key string) []string {
	result := []string{}
	array := plexspaces.WasmJSONFindArray(obj, key)
	if len(array) <= 2 {
		return result
	}
	for _, item := range plexspaces.WasmJSONSplitArray(array[1 : len(array)-1]) {
		if item = strings.TrimSpace(item); strings.HasPrefix(item, `"`) {
			text, _ := plexspaces.WasmJSONConsumeParsedString(item)
			result = append(result, text)
		}
	}
	return result
}
