// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors

package plexspaces

import (
	"reflect"
	"strings"
	"testing"
)

func TestStateDecodeReadsEveryJSONKind(t *testing.T) {
	got := StateDecode(` {"s":"a\"b\\c\né😀","i":-7,"big":18446744073709551615,"f":1.5,"e":2e3,"t":true,"f2":false,"n":null,"a":[1,"x",[]],"o":{"k":{}}} `)
	want := map[string]any{
		"s":   "a\"b\\c\né😀",
		"i":   int64(-7),
		"big": uint64(18446744073709551615),
		"f":   1.5,
		"e":   2000.0,
		"t":   true,
		"f2":  false,
		"n":   nil,
		"a":   []any{int64(1), "x", []any{}},
		"o":   map[string]any{"k": map[string]any{}},
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %#v\nwant %#v", got, want)
	}
}

func TestStateDecodeRefusesMalformedAndTooDeepInput(t *testing.T) {
	for _, bad := range []string{"", "{", `{"a"}`, `{"a":}`, `[1,`, `"abc`, `{"a":1,}`, `{"a":1} x`, `1 2`, `tru`, `"\q"`, `"\u12"`, "[" + strings.Repeat("[", 80) + strings.Repeat("]", 80) + "]"} {
		if got := StateDecode(bad); got != nil {
			t.Errorf("StateDecode(%q) = %#v, want nil", bad, got)
		}
	}
}

func TestStateReadersConvertAndFallBackToZero(t *testing.T) {
	m := StateMap(StateDecode(`{"i":3,"u":4,"f":2.5,"s":"x","b":true,"a":[1,2]}`))
	if StateInt64(m["i"]) != 3 || StateInt64(m["f"]) != 2 || StateInt64(m["s"]) != 0 {
		t.Error("StateInt64")
	}
	if StateUint64(m["u"]) != 4 || StateUint64(int64(-1)) != 0 {
		t.Error("StateUint64")
	}
	if StateFloat64(m["i"]) != 3 || StateFloat64(m["f"]) != 2.5 || StateFloat64(nil) != 0 {
		t.Error("StateFloat64")
	}
	if StateString(m["s"]) != "x" || StateString(m["i"]) != "" || !StateBool(m["b"]) || StateBool(m["s"]) {
		t.Error("StateString/StateBool")
	}
	if len(StateSlice(m["a"])) != 2 || StateSlice(m["s"]) != nil || StateMap(m["a"]) != nil || StateMap(nil) != nil {
		t.Error("StateSlice/StateMap")
	}
}
