// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors

package plexspaces

// ShardResponseBody returns the reply a shard actor sent, out of one entry of
// ScatterGatherResponse.ShardResponses.
//
// The host carries the reply as a JSON string under "payload" (and "response"); "result" and
// "data" hold an already decoded object. An entry with none of them is returned as it is, so a
// caller reads its fields the same way whichever shape arrived.
func ShardResponseBody(response map[string]any) map[string]any {
	for _, key := range []string{"payload", "response", "result", "data"} {
		switch body := response[key].(type) {
		case map[string]any:
			return body
		case string:
			if decoded := StateMap(StateDecode(body)); decoded != nil {
				return decoded
			}
		}
	}
	return response
}
