// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors

package main

import (
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// writePackage creates a package directory holding the given files.
func writePackage(t *testing.T, files map[string]string) string {
	t.Helper()
	dir := t.TempDir()
	for name, body := range files {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return dir
}

const counterSource = `package demo

import "github.com/bhatti/PlexSpaces/sdks/go/plexspaces"

type counter struct {
	plexspaces.BaseActor

	Name    string   ` + "`json:\"name\"`" + `
	Count   int      ` + "`json:\"count\"`" + `
	Small   uint8    ` + "`json:\"small\"`" + `
	Ratio   float64  ` + "`json:\"ratio\"`" + `
	Active  bool     ` + "`json:\"active\"`" + `
	Seen    []string ` + "`json:\"seen,omitempty\"`" + `
	Skipped string   ` + "`json:\"-\"`" + `
	Plain   int
	private int
}
`

func TestGenerateWritesMarshalAndUnmarshalForEveryTaggedField(t *testing.T) {
	dir := writePackage(t, map[string]string{"counter.go": counterSource})

	source, err := Generate(dir)
	if err != nil {
		t.Fatal(err)
	}
	text := strings.Join(strings.Fields(string(source)), " ") // gofmt aligns map values
	for _, want := range []string{
		"//go:build wasm",
		"func (a *counter) MarshalStateWASM() string",
		`"name": a.Name,`,
		`"count": int64(a.Count),`,
		`"small": uint64(a.Small),`,
		`"ratio": float64(a.Ratio),`,
		`"active": a.Active,`,
		`"seen": stateEnc_Slice_string(a.Seen),`,
		`"Plain": int64(a.Plain),`,
		`a.Name = plexspaces.StateString(m["name"])`,
		`a.Count = int(plexspaces.StateInt64(m["count"]))`,
		`a.Small = uint8(plexspaces.StateUint64(m["small"]))`,
		`a.Ratio = float64(plexspaces.StateFloat64(m["ratio"]))`,
		`a.Active = plexspaces.StateBool(m["active"])`,
		`a.Seen = stateDec_Slice_string(m["seen"])`,
	} {
		if !strings.Contains(text, strings.Join(strings.Fields(want), " ")) {
			t.Errorf("generated source lacks %q:\n%s", want, text)
		}
	}
	for _, unwanted := range []string{"Skipped", "private"} {
		if strings.Contains(text, unwanted) {
			t.Errorf("generated source must not mention %q", unwanted)
		}
	}
	if _, err := parser.ParseFile(token.NewFileSet(), "out.go", source, 0); err != nil {
		t.Fatalf("generated source does not parse: %v", err)
	}
}

func TestGenerateIsDeterministicAndIgnoresItsOwnOutputAndTests(t *testing.T) {
	dir := writePackage(t, map[string]string{
		"counter.go":               counterSource,
		"counter_test.go":          "package demo\n\ntype fromTest struct{ plexspaces.BaseActor }\n",
		"plexspaces_state_wasm.go": "package demo\n\nthis is stale and not even Go",
	})
	first, err := Generate(dir)
	if err != nil {
		t.Fatal(err)
	}
	second, _ := Generate(dir)
	if string(first) != string(second) {
		t.Fatal("two runs differ")
	}
	if strings.Contains(string(first), "fromTest") {
		t.Fatal("a type from a test file was generated")
	}
}

func TestGenerateLeavesTypesWithTheirOwnSnapshotAlone(t *testing.T) {
	dir := writePackage(t, map[string]string{"own.go": `package demo

import "github.com/bhatti/PlexSpaces/sdks/go/plexspaces"

type own struct{ plexspaces.BaseActor; N int }

func (o *own) MarshalStateWASM() string { return "{}" }
func (o *own) UnmarshalStateWASM(string) bool { return true }

type viaGetState struct{ plexspaces.BaseActor; N int }

func (v *viaGetState) GetState() string { return "{}" }
`})
	source, err := Generate(dir)
	if err != nil || source != nil {
		t.Fatalf("got %q, %v; want nothing to generate", source, err)
	}
}

func TestGenerateNamesAnUnsupportedField(t *testing.T) {
	dir := writePackage(t, map[string]string{"bad.go": `package demo

import "github.com/bhatti/PlexSpaces/sdks/go/plexspaces"

type bad struct {
	plexspaces.BaseActor
	Table chan int ` + "`json:\"table\"`" + `
}
`})
	_, err := Generate(dir)
	if err == nil || !strings.Contains(err.Error(), "bad.Table") || !strings.Contains(err.Error(), "chan int") {
		t.Fatalf("got %v, want an error naming bad.Table and its type", err)
	}
}

func TestGenerateIgnoresStructsWithoutBaseActor(t *testing.T) {
	dir := writePackage(t, map[string]string{"plain.go": "package demo\n\ntype plain struct{ N int }\n"})
	source, err := Generate(dir)
	if err != nil || source != nil {
		t.Fatalf("got %q, %v; want nothing", source, err)
	}
}

const nestedSource = `package demo

import (
	"time"

	"github.com/bhatti/PlexSpaces/sdks/go/plexspaces"
)

type Status string

type Item struct {
	ID    string            ` + "`json:\"id\"`" + `
	Tags  map[string]string ` + "`json:\"tags\"`" + `
	Next  *Item             ` + "`json:\"next\"`" + `
	State Status            ` + "`json:\"state\"`" + `
}

type queue struct {
	plexspaces.BaseActor
	Items   []Item           ` + "`json:\"items\"`" + `
	ByName  map[string]*Item ` + "`json:\"by_name\"`" + `
	Extra   any              ` + "`json:\"extra\"`" + `
	Started time.Time        ` + "`json:\"started\"`" + `
	Wait    time.Duration    ` + "`json:\"wait\"`" + `
}
`

func TestGenerateHandlesNestedRecursiveNamedAndTimeTypes(t *testing.T) {
	dir := writePackage(t, map[string]string{"queue.go": nestedSource})
	source, err := Generate(dir)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := parser.ParseFile(token.NewFileSet(), "out.go", source, 0); err != nil {
		t.Fatalf("generated source does not parse: %v\n%s", err, source)
	}
	text := string(source)
	for _, want := range []string{
		"func stateEnc_Slice_Item(", "func stateDec_Slice_Item(",
		"func stateEnc_Item(", "func stateEnc_Ptr_Item(", "func stateDec_Ptr_Item(",
		"func stateEnc_Status(", "func stateDec_map_string_Ptr_Item(",
		"func stateEnc_time_Time(", "func stateDec_time_Duration(", `"time"`,
	} {
		if !strings.Contains(text, want) {
			t.Errorf("generated source lacks %q:\n%s", want, text)
		}
	}
}

func TestGenerateNamesTheFieldOfAnUnsupportedNestedType(t *testing.T) {
	dir := writePackage(t, map[string]string{"bad.go": `package demo

import "github.com/bhatti/PlexSpaces/sdks/go/plexspaces"

type bad struct {
	plexspaces.BaseActor
	Pair [n]string
}
`})
	_, err := Generate(dir)
	if err == nil || !strings.Contains(err.Error(), "bad.Pair") {
		t.Fatalf("got %v, want an error naming bad.Pair", err)
	}
}

func TestGenerateFixedLengthArraysRoundTripAsLists(t *testing.T) {
	dir := writePackage(t, map[string]string{"pair.go": `package demo

import "github.com/bhatti/PlexSpaces/sdks/go/plexspaces"

type pairs struct {
	plexspaces.BaseActor
	Top [][2]any
}
`})
	source, err := Generate(dir)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(source), "i < len(items) && i < len(out)") {
		t.Fatalf("a fixed array must decode within its length:\n%s", source)
	}
}
