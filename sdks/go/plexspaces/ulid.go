// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// ULID generator shared by the agent loop and the thin client (also built for TinyGo WASM).

package plexspaces

import (
	"crypto/rand"
	"time"
)

const crockford = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"

// newULID returns a 26-character ULID (48-bit millisecond time + 80 random bits). Request ids
// need only be unique per session, so no monotonic counter is kept.
func newULID() string {
	var out [26]byte
	ms := uint64(time.Now().UnixMilli())
	for i := 9; i >= 0; i-- {
		out[i] = crockford[ms&31]
		ms >>= 5
	}
	var random [10]byte
	_, _ = rand.Read(random[:])
	var bits uint64
	var n, at = 0, 10
	for _, b := range random {
		bits = bits<<8 | uint64(b)
		n += 8
		for n >= 5 {
			out[at] = crockford[(bits>>(n-5))&31]
			at++
			n -= 5
		}
	}
	return string(out[:])
}
