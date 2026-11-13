// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Protobuf wire decoding for plexspaces.application.v1.GetApplicationStatusResponse and the
// ApplicationInfo / ApplicationMetrics it embeds.
//
// Decision: the parser lives in a file WITHOUT a build tag. The WASM build uses it to read the
// get-application-status host import, and `go test` (a native build) runs the same code against
// sdks/testdata/application_status_golden.json, which the Rust host verifies against prost.
// Rejected alternative: keeping it in the `wasm`-tagged file next to the other host decoders
// (nothing could test it, and it had drifted from the proto unnoticed).
//
// Decision: a truncated field ends the decode with everything before it kept and nothing after
// it, and never fails; the Python and TypeScript SDKs give the same result (the golden file pins
// it). Rejected alternative: failing the whole decode (the status of a running application would
// be lost for one bad trailing field).
//
// The parsers write to struct pointers and local maps only, never to a map parameter, which keeps
// them safe in TinyGo WASM.

package plexspaces

import "fmt"

// parseMapEntryUInt64 decodes one entry of a protobuf `map<string, uint64>` field (field 1 is the
// key, field 2 the value). ok is false for an entry that is truncated or has an empty key; the
// caller then drops the entry. Length-delimited reads use readLengthDelimited, shared with the
// other wire decoders of this package.
func parseMapEntryUInt64(entry []byte) (key string, val uint64, ok bool) {
	pos := 0
	for pos < len(entry) {
		tag, n, err := readVarint(entry, pos)
		if err != nil {
			return "", 0, false
		}
		pos += n
		fn := int(tag >> 3)
		wt := tag & 7
		if fn == 1 && wt == 2 {
			ks, np, err := readLengthDelimited(entry, pos)
			if err != nil {
				return "", 0, false
			}
			key = string(ks)
			pos = np
			continue
		}
		if fn == 2 && wt == 0 {
			v, m, err := readVarint(entry, pos)
			if err != nil {
				return "", 0, false
			}
			pos += m
			val = v
			continue
		}
		pos, err = skipField(entry, pos, wt)
		if err != nil {
			return "", 0, false
		}
	}
	return key, val, key != ""
}

// parseApplicationMetrics decodes an ApplicationMetrics proto message into a typed struct.
// Uses local map[string]uint64 fields: no map[string]any boxing, safe in TinyGo WASM.
func parseApplicationMetrics(data []byte) ApplicationMetrics {
	out := ApplicationMetrics{
		ActorCounts:     map[string]uint64{},
		CounterMetrics:  map[string]uint64{},
		LatencyTotalsMs: map[string]uint64{},
		LatencyMaxMs:    map[string]uint64{},
		LatencySamples:  map[string]uint64{},
	}
	pos := 0
	for pos < len(data) {
		tag, n, err := readVarint(data, pos)
		if err != nil {
			return out
		}
		pos += n
		fn := int(tag >> 3)
		wt := tag & 7
		var target map[string]uint64
		switch fn {
		case 1:
			target = out.ActorCounts
		case 6:
			target = out.CounterMetrics
		case 7:
			target = out.LatencyTotalsMs
		case 8:
			target = out.LatencyMaxMs
		case 9:
			target = out.LatencySamples
		}
		switch {
		case target != nil && wt == 2:
			sl, np, err := readLengthDelimited(data, pos)
			if err != nil {
				return out
			}
			if k, v, ok := parseMapEntryUInt64(sl); ok {
				target[k] = v
			}
			pos = np
		case fn >= 2 && fn <= 5 && wt == 0:
			v, m, err := readVarint(data, pos)
			if err != nil {
				return out
			}
			pos += m
			switch fn {
			case 2:
				out.SupervisorCount = v
			case 3:
				out.UptimeSeconds = v
			case 4:
				out.MessageCount = v
			case 5:
				out.ErrorCount = v
			}
		default:
			pos, err = skipField(data, pos, wt)
			if err != nil {
				return out
			}
		}
	}
	return out
}

// parseApplicationInfoInto fills ApplicationStatus fields from ApplicationInfo proto bytes:
// id, name, tenant_id, version, status (as the enum name, UNSPECIFIED when absent), namespace and
// metrics (supervisor_count included). The deployed_at timestamp is skipped.
// Writes to a struct pointer: safe in TinyGo WASM (no map parameter writes).
func parseApplicationInfoInto(out *ApplicationStatus, data []byte) {
	out.StatusCode = applicationStatusEnumString(0)
	pos := 0
	for pos < len(data) {
		tag, n, err := readVarint(data, pos)
		if err != nil {
			return
		}
		pos += n
		fn := int(tag >> 3)
		wt := tag & 7
		if wt == 2 && (fn <= 4 || fn == 7 || fn == 8) {
			sl, np, err := readLengthDelimited(data, pos)
			if err != nil {
				return
			}
			pos = np
			switch fn {
			case 1:
				out.ApplicationID = string(sl)
			case 2:
				out.ApplicationName = string(sl)
			case 3:
				out.TenantID = string(sl)
			case 4:
				out.ApplicationVersion = string(sl)
			case 7:
				metrics := parseApplicationMetrics(sl)
				out.Metrics = &metrics
			case 8:
				out.Namespace = string(sl)
			}
			continue
		}
		if fn == 5 && wt == 0 {
			v, m, err := readVarint(data, pos)
			if err != nil {
				return
			}
			pos += m
			out.StatusCode = applicationStatusEnumString(v)
			continue
		}
		pos, err = skipField(data, pos, wt)
		if err != nil {
			return
		}
	}
}

// parseApplicationStatus decodes a GetApplicationStatusResponse proto into a typed struct: the
// application (see parseApplicationInfoInto), error, node_id and node_address. request_id, state
// and unknown fields are skipped. Never fails: bytes that end inside a field give the fields
// decoded before it.
// Safe in TinyGo WASM: all writes target struct fields or local maps, never map parameters.
func parseApplicationStatus(data []byte) ApplicationStatus {
	var out ApplicationStatus
	pos := 0
	for pos < len(data) {
		tag, n, err := readVarint(data, pos)
		if err != nil {
			return out
		}
		pos += n
		fn := int(tag >> 3)
		wt := tag & 7
		if wt == 2 && (fn == 2 || fn >= 4 && fn <= 6) {
			sl, np, err := readLengthDelimited(data, pos)
			if err != nil {
				return out
			}
			pos = np
			switch fn {
			case 2:
				parseApplicationInfoInto(&out, sl)
			case 4:
				out.Error = string(sl)
			case 5:
				out.NodeID = string(sl)
			case 6:
				out.NodeAddress = string(sl)
			}
			continue
		}
		pos, err = skipField(data, pos, wt)
		if err != nil {
			return out
		}
	}
	return out
}

func applicationStatusEnumString(v uint64) string {
	switch v {
	case 0:
		return "APPLICATION_STATUS_UNSPECIFIED"
	case 1:
		return "APPLICATION_STATUS_LOADING"
	case 2:
		return "APPLICATION_STATUS_STARTING"
	case 3:
		return "APPLICATION_STATUS_RUNNING"
	case 4:
		return "APPLICATION_STATUS_STOPPING"
	case 5:
		return "APPLICATION_STATUS_STOPPED"
	case 6:
		return "APPLICATION_STATUS_FAILED"
	default:
		return fmt.Sprintf("APPLICATION_STATUS_%d", v)
	}
}
