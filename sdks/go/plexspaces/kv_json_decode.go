// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Reflection-free KV JSON decoding used by the WASM build only (host_wasm.go), where
// encoding/json is forbidden (see safe_marshal_wasm.go). It has no build tag so the native
// test harness can exercise it; the native build uses encoding/json in host.go instead.

package plexspaces

import "errors"

var errNilDest = errors.New("nil dest pointer")

// rawJSONDecoder matches encoding/json.Unmarshaler without importing it, so a dest type can
// decode itself with the WasmJSON* helpers.
type rawJSONDecoder interface {
	UnmarshalJSON(data []byte) error
}

// decodeKVJSON stores raw into dest. dest must be *string or *[]byte (raw JSON text), or
// implement UnmarshalJSON. Any other type, or a nil *string / *[]byte, is an error, never a
// panic or silent partial decode. Raw dests store the text unvalidated (no encoding/json here).
func decodeKVJSON(raw string, dest interface{}) error {
	switch d := dest.(type) {
	case *string:
		if d == nil {
			return errNilDest
		}
		*d = raw
	case *[]byte:
		if d == nil {
			return errNilDest
		}
		*d = []byte(raw)
	case rawJSONDecoder:
		return d.UnmarshalJSON([]byte(raw))
	default:
		return errors.New("unsupported dest; use *string, *[]byte or a type with UnmarshalJSON")
	}
	return nil
}
