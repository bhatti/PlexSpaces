// SPDX-License-Identifier: AGPL-3.0-or-later

package plexspaces

import (
	"errors"
	"testing"
)

type selfDecoding struct{ raw string }

func (s *selfDecoding) UnmarshalJSON(b []byte) error { s.raw = string(b); return nil }

type failDecoding struct{}

func (failDecoding) UnmarshalJSON([]byte) error { return errors.New("boom") }

func TestDecodeKVJSONString(t *testing.T) {
	var s string
	if err := decodeKVJSON(`{"a":1}`, &s); err != nil || s != `{"a":1}` {
		t.Fatalf("got %q, %v", s, err)
	}
}

func TestDecodeKVJSONBytes(t *testing.T) {
	var b []byte
	if err := decodeKVJSON(`[1]`, &b); err != nil || string(b) != `[1]` {
		t.Fatalf("got %q, %v", b, err)
	}
}

func TestDecodeKVJSONUnmarshaler(t *testing.T) {
	var d selfDecoding
	if err := decodeKVJSON(`{"x":2}`, &d); err != nil || d.raw != `{"x":2}` {
		t.Fatalf("got %q, %v", d.raw, err)
	}
	if err := decodeKVJSON(`1`, failDecoding{}); err == nil {
		t.Fatal("expected decoder error")
	}
}

func TestDecodeKVJSONUnsupportedDest(t *testing.T) {
	var m map[string]int
	if err := decodeKVJSON(`{}`, &m); err == nil {
		t.Fatal("expected error for unsupported dest")
	}
}

func TestDecodeKVJSONTypedNilDest(t *testing.T) {
	if err := decodeKVJSON(`1`, (*string)(nil)); err == nil {
		t.Fatal("expected error for nil *string")
	}
	if err := decodeKVJSON(`1`, (*[]byte)(nil)); err == nil {
		t.Fatal("expected error for nil *[]byte")
	}
	if err := decodeKVJSON(`1`, nil); err == nil {
		t.Fatal("expected error for nil dest")
	}
}

func TestDecodeKVJSONRawDestsStoreTextUnvalidated(t *testing.T) {
	var s string
	if err := decodeKVJSON(`not json`, &s); err != nil || s != `not json` {
		t.Fatalf("raw text must be stored as-is, got %q, %v", s, err)
	}
}
