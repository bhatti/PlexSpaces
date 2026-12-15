// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// PlexSpaces Go SDK - Ask reply decoding shared by the WASM host.

package plexspaces

// decodeAskReply turns the text of an actor's reply into a Go value, as the Python and
// TypeScript SDKs do: valid JSON becomes bool, int64, uint64, float64, string, []any or
// map[string]any (see StateDecode), and text that is not JSON is returned unchanged. A reply of
// JSON null also comes back as its text "null", because StateDecode reports null and invalid
// text alike as nil. The WASM build cannot use encoding/json, which is why this goes through
// StateDecode.
func decodeAskReply(text string) any {
	if value := StateDecode(text); value != nil {
		return value
	}
	return text
}
