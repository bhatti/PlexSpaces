// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors

package plexspaces

import "testing"

func TestDecodeAskReplyReturnsAnObjectAsAMap(t *testing.T) {
	m, ok := decodeAskReply(`{"allowed":true,"remaining_usd":0.5,"n":3}`).(map[string]any)
	if !ok {
		t.Fatalf("an object reply must decode to a map")
	}
	if m["allowed"] != true || m["remaining_usd"] != 0.5 || m["n"] != int64(3) {
		t.Errorf("unexpected decoded values: %v", m)
	}
}

func TestDecodeAskReplyKeepsTextThatIsNotJSON(t *testing.T) {
	for _, text := range []string{"plain words", "", `{"unterminated":`, "null"} {
		if got, ok := decodeAskReply(text).(string); !ok || got != text {
			t.Errorf("%q must come back unchanged, got %v", text, got)
		}
	}
}

func TestDecodeAskReplyDecodesArraysAndScalars(t *testing.T) {
	if got, ok := decodeAskReply(`[1,"a"]`).([]any); !ok || len(got) != 2 {
		t.Errorf("an array reply must decode to a slice, got %v", got)
	}
	if got := decodeAskReply(`"text"`); got != "text" {
		t.Errorf("a JSON string must lose its quotes, got %v", got)
	}
}
