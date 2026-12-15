// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors

package plexspaces

import "testing"

func TestShardResponseBodyReadsEveryShapeTheHostSends(t *testing.T) {
	object := map[string]any{"n": int64(1)}
	for name, response := range map[string]map[string]any{
		"payload as a JSON string":  {"payload": `{"n":1}`, "latency_ms": int64(3)},
		"response as a JSON string": {"response": `{"n":1}`},
		"result as an object":       {"result": object},
		"data as an object":         {"data": object},
		"payload wins over result":  {"payload": `{"n":1}`, "result": map[string]any{"n": int64(2)}},
	} {
		if got := StateInt64(ShardResponseBody(response)["n"]); got != 1 {
			t.Errorf("%s: n = %d, want 1", name, got)
		}
	}
}

func TestShardResponseBodyFallsBackToTheEntryItself(t *testing.T) {
	for name, response := range map[string]map[string]any{
		"no reply key":             {"success": true},
		"payload that is not JSON": {"payload": "not json", "success": true},
		"payload that is an array": {"payload": `[1]`, "success": true},
	} {
		if got := ShardResponseBody(response); got["success"] != true {
			t.Errorf("%s: got %v, want the entry itself", name, got)
		}
	}
}
