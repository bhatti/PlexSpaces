// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Manual protobuf wire decoding of plexspaces.journaling.v1.JournalReadResponse (the payload
// of the host-durability journal-read call), reusing the wire helpers of the other codecs.

package plexspaces

import (
	"fmt"
	"time"
)

// decodeJournalReadResponseWire parses JournalReadResponse: events (1), next_sequence (2).
func decodeJournalReadResponseWire(data []byte) (*JournalReadResponse, error) {
	out := &JournalReadResponse{}
	pos := 0
	for pos < len(data) {
		fn, wt, np, err := readTag(data, pos)
		if err != nil {
			return nil, err
		}
		pos = np
		switch {
		case fn == 1 && wt == 2:
			sl, np, err := readLengthDelimited(data, pos)
			if err != nil {
				return nil, err
			}
			pos = np
			ev, err := decodeActorEventWire(sl)
			if err != nil {
				return nil, err
			}
			out.Events = append(out.Events, ev)
		case fn == 2 && wt == 0:
			v, n, err := readVarint(data, pos)
			if err != nil {
				return nil, err
			}
			pos += n
			out.NextSequence = v
		default:
			if pos, err = skipField(data, pos, wt); err != nil {
				return nil, err
			}
		}
	}
	return out, nil
}

// decodeActorEventWire parses ActorEvent (fields 1-8).
func decodeActorEventWire(data []byte) (ActorEvent, error) {
	var ev ActorEvent
	pos := 0
	for pos < len(data) {
		fn, wt, np, err := readTag(data, pos)
		if err != nil {
			return ev, err
		}
		pos = np
		if wt == 0 && fn == 3 {
			v, n, err := readVarint(data, pos)
			if err != nil {
				return ev, err
			}
			pos += n
			ev.Sequence = v
			continue
		}
		if wt != 2 || fn < 1 || fn > 8 || fn == 3 {
			if pos, err = skipField(data, pos, wt); err != nil {
				return ev, err
			}
			continue
		}
		sl, np, err := readLengthDelimited(data, pos)
		if err != nil {
			return ev, err
		}
		pos = np
		switch fn {
		case 1:
			ev.ID = string(sl)
		case 2:
			ev.ActorID = string(sl)
		case 4:
			ev.EventType = string(sl)
		case 5:
			ev.EventData = append([]byte{}, sl...)
		case 6:
			if ev.Timestamp, err = decodeTimestampWire(sl); err != nil {
				return ev, err
			}
		case 7:
			ev.CausedBy = string(sl)
		case 8:
			k, v, err := parseStringStringMapEntry(sl)
			if err != nil {
				return ev, err
			}
			if ev.Metadata == nil {
				ev.Metadata = map[string]string{}
			}
			ev.Metadata[k] = v
		}
	}
	return ev, nil
}

// decodeTimestampWire parses google.protobuf.Timestamp: seconds (1), nanos (2).
func decodeTimestampWire(data []byte) (time.Time, error) {
	var sec, nanos int64
	pos := 0
	for pos < len(data) {
		fn, wt, np, err := readTag(data, pos)
		if err != nil {
			return time.Time{}, err
		}
		pos = np
		if wt == 0 && (fn == 1 || fn == 2) {
			v, n, err := readVarint(data, pos)
			if err != nil {
				return time.Time{}, err
			}
			pos += n
			if fn == 1 {
				sec = int64(v)
			} else {
				nanos = int64(int32(v))
			}
			continue
		}
		if pos, err = skipField(data, pos, wt); err != nil {
			return time.Time{}, err
		}
	}
	return time.Unix(sec, nanos), nil
}

func readTag(data []byte, pos int) (field int, wireType uint64, next int, err error) {
	tag, n, err := readVarint(data, pos)
	if err != nil {
		return 0, 0, pos, fmt.Errorf("journal wire: %w", err)
	}
	return int(tag >> 3), tag & 7, pos + n, nil
}
