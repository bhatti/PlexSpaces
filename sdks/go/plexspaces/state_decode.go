// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Reflection-free JSON reading for actor state snapshots.
//
// The snapshot code that cmd/plexspaces-statefile generates reads state back with these
// functions. They avoid encoding/json, which cannot decode actor state in a TinyGo WASM build
// (see actor_state_wasm.go), and are plain Go so native tests cover them.

package plexspaces

import (
	"strconv"
	"strings"
	"unicode/utf8"
)

// StateDecode parses a JSON document into nil, bool, int64 (an integer that fits), uint64 (an
// integer above the int64 range), float64, string, []any or map[string]any. A malformed
// document, or text after the value, gives nil, which every StateXxx reader turns into the
// zero value.
func StateDecode(text string) any {
	p := stateParser{text: text}
	p.skipSpace()
	value, ok := p.valueAt(0)
	p.skipSpace()
	if !ok || p.pos != len(p.text) {
		return nil
	}
	return value
}

// StateString returns v as a string, or "" when it is not one.
func StateString(v any) string {
	s, _ := v.(string)
	return s
}

// StateBool returns v as a bool, or false when it is not one.
func StateBool(v any) bool {
	b, _ := v.(bool)
	return b
}

// StateInt64 returns v as an int64: integers as they are, floats truncated, anything else 0.
func StateInt64(v any) int64 {
	switch n := v.(type) {
	case int64:
		return n
	case uint64:
		return int64(n)
	case float64:
		return int64(n)
	}
	return 0
}

// StateUint64 returns v as a uint64: non-negative integers and floats, anything else 0.
func StateUint64(v any) uint64 {
	switch n := v.(type) {
	case int64:
		if n > 0 {
			return uint64(n)
		}
	case uint64:
		return n
	case float64:
		if n > 0 {
			return uint64(n)
		}
	}
	return 0
}

// StateFloat64 returns v as a float64: any number, anything else 0.
func StateFloat64(v any) float64 {
	switch n := v.(type) {
	case int64:
		return float64(n)
	case uint64:
		return float64(n)
	case float64:
		return n
	}
	return 0
}

// StateSlice returns v as a slice, or nil when it is not an array.
func StateSlice(v any) []any {
	s, _ := v.([]any)
	return s
}

// StateMap returns v as an object, or nil when it is not one.
func StateMap(v any) map[string]any {
	m, _ := v.(map[string]any)
	return m
}

// stateParser is a recursive-descent JSON reader over one string.
type stateParser struct {
	text string
	pos  int
}

// stateMaxDepth bounds nesting so a hostile snapshot cannot exhaust the guest stack.
const stateMaxDepth = 64

func (p *stateParser) skipSpace() {
	for p.pos < len(p.text) {
		switch p.text[p.pos] {
		case ' ', '\t', '\n', '\r':
			p.pos++
		default:
			return
		}
	}
}

func (p *stateParser) valueAt(depth int) (any, bool) {
	if depth > stateMaxDepth || p.pos >= len(p.text) {
		return nil, false
	}
	switch c := p.text[p.pos]; {
	case c == '{':
		return p.object(depth)
	case c == '[':
		return p.array(depth)
	case c == '"':
		return p.str()
	case c == '-' || (c >= '0' && c <= '9'):
		return p.number()
	case strings.HasPrefix(p.text[p.pos:], "true"):
		p.pos += 4
		return true, true
	case strings.HasPrefix(p.text[p.pos:], "false"):
		p.pos += 5
		return false, true
	case strings.HasPrefix(p.text[p.pos:], "null"):
		p.pos += 4
		return nil, true
	}
	return nil, false
}

func (p *stateParser) object(depth int) (any, bool) {
	p.pos++ // {
	out := map[string]any{}
	p.skipSpace()
	if p.pos < len(p.text) && p.text[p.pos] == '}' {
		p.pos++
		return out, true
	}
	for {
		p.skipSpace()
		if p.pos >= len(p.text) || p.text[p.pos] != '"' {
			return nil, false
		}
		key, ok := p.str()
		if !ok {
			return nil, false
		}
		p.skipSpace()
		if p.pos >= len(p.text) || p.text[p.pos] != ':' {
			return nil, false
		}
		p.pos++
		p.skipSpace()
		value, ok := p.valueAt(depth + 1)
		if !ok {
			return nil, false
		}
		out[key.(string)] = value
		p.skipSpace()
		if p.pos >= len(p.text) {
			return nil, false
		}
		switch p.text[p.pos] {
		case ',':
			p.pos++
		case '}':
			p.pos++
			return out, true
		default:
			return nil, false
		}
	}
}

func (p *stateParser) array(depth int) (any, bool) {
	p.pos++ // [
	out := []any{}
	p.skipSpace()
	if p.pos < len(p.text) && p.text[p.pos] == ']' {
		p.pos++
		return out, true
	}
	for {
		p.skipSpace()
		value, ok := p.valueAt(depth + 1)
		if !ok {
			return nil, false
		}
		out = append(out, value)
		p.skipSpace()
		if p.pos >= len(p.text) {
			return nil, false
		}
		switch p.text[p.pos] {
		case ',':
			p.pos++
		case ']':
			p.pos++
			return out, true
		default:
			return nil, false
		}
	}
}

func (p *stateParser) str() (any, bool) {
	p.pos++ // opening quote
	var sb strings.Builder
	for p.pos < len(p.text) {
		c := p.text[p.pos]
		switch {
		case c == '"':
			p.pos++
			return sb.String(), true
		case c == '\\':
			if p.pos+1 >= len(p.text) {
				return nil, false
			}
			p.pos++
			switch e := p.text[p.pos]; e {
			case '"', '\\', '/':
				sb.WriteByte(e)
			case 'b':
				sb.WriteByte('\b')
			case 'f':
				sb.WriteByte('\f')
			case 'n':
				sb.WriteByte('\n')
			case 'r':
				sb.WriteByte('\r')
			case 't':
				sb.WriteByte('\t')
			case 'u':
				r, ok := p.unicode()
				if !ok {
					return nil, false
				}
				sb.WriteRune(r)
				continue
			default:
				return nil, false
			}
			p.pos++
		default:
			sb.WriteByte(c)
			p.pos++
		}
	}
	return nil, false
}

// unicode reads \uXXXX (p.pos is on the 'u'), joining a surrogate pair into one rune.
func (p *stateParser) unicode() (rune, bool) {
	r, ok := p.hex4()
	if !ok {
		return 0, false
	}
	if r >= 0xD800 && r < 0xDC00 && strings.HasPrefix(p.text[p.pos:], "\\u") {
		save := p.pos
		p.pos++ // on the 'u'
		low, ok := p.hex4()
		if ok && low >= 0xDC00 && low < 0xE000 {
			return 0x10000 + (r-0xD800)<<10 + (low - 0xDC00), true
		}
		p.pos = save
	}
	if !utf8.ValidRune(r) {
		return utf8.RuneError, true
	}
	return r, true
}

// hex4 reads the four hex digits after the 'u' at p.pos and leaves p.pos after them.
func (p *stateParser) hex4() (rune, bool) {
	if p.pos+5 > len(p.text) {
		return 0, false
	}
	n, err := strconv.ParseUint(p.text[p.pos+1:p.pos+5], 16, 32)
	if err != nil {
		return 0, false
	}
	p.pos += 5
	return rune(n), true
}

func (p *stateParser) number() (any, bool) {
	start := p.pos
	isFloat := false
	for p.pos < len(p.text) {
		switch c := p.text[p.pos]; {
		case c >= '0' && c <= '9', c == '-', c == '+':
		case c == '.', c == 'e', c == 'E':
			isFloat = true
		default:
			goto done
		}
		p.pos++
	}
done:
	token := p.text[start:p.pos]
	if !isFloat {
		if n, err := strconv.ParseInt(token, 10, 64); err == nil {
			return n, true
		}
		if n, err := strconv.ParseUint(token, 10, 64); err == nil {
			return n, true
		}
	}
	f, err := strconv.ParseFloat(token, 64)
	if err != nil {
		return nil, false
	}
	return f, true
}
