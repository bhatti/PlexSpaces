// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// plexspaces-statefile writes the WASM state snapshot code of the actors in one package.
//
// The runtime keeps one instance per actor for its whole life and reads GetState/SetState only
// for a checkpoint or a restore (durability, migration), not between messages. In a WASM build the SDK's BaseActor serializes only what an actor lists in
// MarshalStateWASM/UnmarshalStateWASM, because encoding/json cannot be used there. This tool
// writes that pair from the json-tagged fields of every struct that embeds plexspaces.BaseActor,
// so the field list lives in one place: the struct.
//
// Usage, in the package of the actors:
//
//	//go:generate go run github.com/bhatti/PlexSpaces/sdks/go/cmd/plexspaces-statefile
//
// The output is plexspaces_state_wasm.go (build tag wasm). Types that define MarshalStateWASM
// or GetState themselves are left alone. A field of an unsupported type (a channel, a func, a
// map with non-string keys, a type from another package other than time.Time and
// time.Duration) stops generation with Type.Field named: tag the field `json:"-"` or give the
// actor its own MarshalStateWASM.

package main

import (
	"flag"
	"fmt"
	"os"
	"path/filepath"
)

const outputName = "plexspaces_state_wasm.go"

func main() {
	dir := flag.String("dir", ".", "package directory of the actors")
	dryRun := flag.Bool("n", false, "check that the package can be generated and write nothing")
	flag.Parse()

	source, err := Generate(*dir)
	if err != nil {
		fmt.Fprintln(os.Stderr, "plexspaces-statefile:", err)
		os.Exit(1)
	}
	if *dryRun {
		return
	}
	out := filepath.Join(*dir, outputName)
	if source == nil {
		// No actor needs a snapshot: remove a stale file so the build matches the structs.
		if err := os.Remove(out); err != nil && !os.IsNotExist(err) {
			fmt.Fprintln(os.Stderr, "plexspaces-statefile:", err)
			os.Exit(1)
		}
		return
	}
	if err := os.WriteFile(out, source, 0o644); err != nil {
		fmt.Fprintln(os.Stderr, "plexspaces-statefile:", err)
		os.Exit(1)
	}
}
