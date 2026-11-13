// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Protobuf wire encoding/decoding for plexspaces.object_registry.v1 request/response
// messages used by WASM host imports. Hand-coded to avoid importing generated proto
// packages in TinyGo WASM builds. Matches prost output in crates/wasm-runtime.
//
// Field numbers are taken directly from proto/plexspaces/v1/registry/object_registry.proto.

package plexspaces

import "errors"

// ObjectType names the ObjectType proto enum values accepted by the registry.
// The host refuses an unspecified or unknown type, so the SDK rejects it first.
var ObjectType = struct {
	ACTOR         int32
	TUPLESPACE    int32
	SERVICE       int32
	VM            int32
	APPLICATION   int32
	WORKFLOW      int32
	NODE          int32
	PROCESS_GROUP int32
}{1, 2, 3, 4, 5, 6, 7, 8}

var (
	errObjectTypeRequired = errors.New("registry: object_type is required")
	errObjectTypeUnknown  = errors.New("registry: unknown object_type")
)

// validateObjectType accepts only concrete ObjectType enum values (1..8).
func validateObjectType(n int32) error {
	if n == 0 {
		return errObjectTypeRequired
	}
	if n < 1 || n > 8 {
		return errObjectTypeUnknown
	}
	return nil
}

// ============================================================================
// ObjectRegistration encoder
// Field numbers: object_id=1, object_name=2, object_type=3, tenant_id=5,
//                namespace=6, grpc_address=8, object_category=9,
//                capabilities=10 (repeated string), labels=13 (repeated string),
//                alias=18
// ============================================================================

func encodeObjectRegistration(reg ObjectRegistration) ([]byte, error) {
	if reg.ObjectType == "" {
		return nil, errObjectTypeRequired
	}
	ot, ok := objectTypeFromString(reg.ObjectType)
	if !ok {
		return nil, errors.New("registry: unknown object_type " + reg.ObjectType)
	}
	var b []byte
	b = appendStringField(b, 1, reg.ObjectID)
	b = appendVarintField(b, 3, uint64(ot))
	if reg.TenantID != "" {
		b = appendStringField(b, 5, reg.TenantID)
	}
	if reg.Namespace != "" {
		b = appendStringField(b, 6, reg.Namespace)
	}
	if reg.GRPCAddress != "" {
		b = appendStringField(b, 8, reg.GRPCAddress)
	}
	if reg.ObjectCategory != "" {
		b = appendStringField(b, 9, reg.ObjectCategory)
	}
	for _, cap := range reg.Capabilities {
		b = appendStringField(b, 10, cap)
	}
	for _, lbl := range reg.Labels {
		b = appendStringField(b, 13, lbl)
	}
	if reg.Alias != nil && *reg.Alias != "" {
		b = appendStringField(b, 18, *reg.Alias)
	}
	return b, nil
}

// objectTypeFromString maps an ObjectRegistration.ObjectType name to its proto enum value; ok is false for
// empty or unknown names.
func objectTypeFromString(s string) (int32, bool) {
	switch s {
	case "actor", "OBJECT_TYPE_ACTOR":
		return 1, true
	case "tuplespace", "OBJECT_TYPE_TUPLESPACE":
		return 2, true
	case "service", "OBJECT_TYPE_SERVICE":
		return 3, true
	case "vm", "OBJECT_TYPE_VM":
		return 4, true
	case "application", "OBJECT_TYPE_APPLICATION":
		return 5, true
	case "workflow", "OBJECT_TYPE_WORKFLOW":
		return 6, true
	case "node", "OBJECT_TYPE_NODE":
		return 7, true
	case "process_group", "OBJECT_TYPE_PROCESS_GROUP":
		return 8, true
	}
	return 0, false
}

func objectTypeToString(n int32) string {
	switch n {
	case 1:
		return "actor"
	case 2:
		return "tuplespace"
	case 3:
		return "service"
	case 4:
		return "vm"
	case 5:
		return "application"
	case 6:
		return "workflow"
	case 7:
		return "node"
	case 8:
		return "process_group"
	}
	return ""
}

// ============================================================================
// RegisterRequest: request_id=1, registration=2 (message)
// ============================================================================

func encodeRegisterRequest(reg ObjectRegistration) ([]byte, error) {
	inner, err := encodeObjectRegistration(reg)
	if err != nil {
		return nil, err
	}
	return appendLengthDelimited(nil, 2, inner), nil
}

// ============================================================================
// UnregisterRequest: request_id=1, object_id=2, object_type=3, tenant_id=4, namespace=5
// ============================================================================

func encodeUnregisterRequest(objectID string, objectType int32, tenantID, namespace string) ([]byte, error) {
	if err := validateObjectType(objectType); err != nil {
		return nil, err
	}
	var b []byte
	b = appendStringField(b, 2, objectID)
	b = appendVarintField(b, 3, uint64(objectType))
	if tenantID != "" {
		b = appendStringField(b, 4, tenantID)
	}
	if namespace != "" {
		b = appendStringField(b, 5, namespace)
	}
	return b, nil
}

// ============================================================================
// LookupRequest: request_id=1, object_id=2, object_type=3, tenant_id=4, namespace=5, alias=6
// ============================================================================

func encodeLookupRequest(objectID string, objectType int32, tenantID, namespace, alias string) ([]byte, error) {
	// The host resolves an alias without an object type; an id lookup needs one.
	if alias == "" || objectType != 0 {
		if err := validateObjectType(objectType); err != nil {
			return nil, err
		}
	}
	var b []byte
	if objectID != "" {
		b = appendStringField(b, 2, objectID)
	}
	if objectType != 0 {
		b = appendVarintField(b, 3, uint64(objectType))
	}
	if tenantID != "" {
		b = appendStringField(b, 4, tenantID)
	}
	if namespace != "" {
		b = appendStringField(b, 5, namespace)
	}
	if alias != "" {
		b = appendStringField(b, 6, alias)
	}
	return b, nil
}

// ============================================================================
// DiscoverRequest: request_id=1, object_type=2, object_category=3, tenant_id=5,
//                  namespace=6, capabilities=7, labels=8, health_status=9,
//                  page_size=11, page_token=12, health_statuses=15 (packed)
// ObjectType 0 means no type filter.
//
// HealthStatus is equivalent to a one-element HealthStatuses. UNKNOWN is 0 and a zero
// scalar is not sent, so it travels in the packed set.
// ============================================================================

func encodeDiscoverRequest(opts DiscoverOptions) ([]byte, error) {
	if opts.ObjectType != 0 {
		if err := validateObjectType(opts.ObjectType); err != nil {
			return nil, err
		}
	}
	var statuses []byte
	for _, name := range opts.HealthStatuses {
		v, ok := healthStatusFromString(name)
		if !ok {
			return nil, errors.New("registry: unknown health_status " + name)
		}
		statuses = appendVarint(statuses, uint64(v))
	}
	single := int32(0)
	if opts.HealthStatus != "" {
		v, ok := healthStatusFromString(opts.HealthStatus)
		if !ok {
			return nil, errors.New("registry: unknown health_status " + opts.HealthStatus)
		}
		single = v
		if v == 0 {
			statuses = appendVarint(statuses, 0)
		}
	}
	var b []byte
	if opts.ObjectType != 0 {
		b = appendVarintField(b, 2, uint64(opts.ObjectType))
	}
	if opts.ObjectCategory != "" {
		b = appendStringField(b, 3, opts.ObjectCategory)
	}
	if opts.TenantID != "" {
		b = appendStringField(b, 5, opts.TenantID)
	}
	if opts.Namespace != "" {
		b = appendStringField(b, 6, opts.Namespace)
	}
	for _, cap := range opts.Capabilities {
		b = appendStringField(b, 7, cap)
	}
	for _, lbl := range opts.Labels {
		b = appendStringField(b, 8, lbl)
	}
	if single != 0 {
		b = appendVarintField(b, 9, uint64(single))
	}
	if opts.PageSize > 0 {
		b = appendVarintField(b, 11, uint64(opts.PageSize))
	}
	if opts.PageToken != "" {
		b = appendStringField(b, 12, opts.PageToken)
	}
	if len(statuses) > 0 {
		b = appendLengthDelimited(b, 15, statuses)
	}
	return b, nil
}

// ============================================================================
// HeartbeatRequest: request_id=1, object_id=2, object_type=3, tenant_id=4, namespace=5
// ============================================================================

func encodeHeartbeatRequest(objectID string, objectType int32, tenantID, namespace string) ([]byte, error) {
	if err := validateObjectType(objectType); err != nil {
		return nil, err
	}
	var b []byte
	b = appendStringField(b, 2, objectID)
	b = appendVarintField(b, 3, uint64(objectType))
	if tenantID != "" {
		b = appendStringField(b, 4, tenantID)
	}
	if namespace != "" {
		b = appendStringField(b, 5, namespace)
	}
	return b, nil
}

// ============================================================================
// LookupResponse decoder: request_id=1, registration=2 (message), found=3 (bool)
// Returns (nil, nil) when the host reports the object as not found.
// ============================================================================

func decodeLookupResponse(data []byte) (*ObjectRegistration, error) {
	pos := 0
	var regBytes []byte
	found := false
	for pos < len(data) {
		tag, n, err := readVarint(data, pos)
		if err != nil {
			return nil, err
		}
		pos += n
		fn := tag >> 3
		wt := tag & 7
		switch {
		case fn == 2 && wt == 2: // registration message
			regBytes, pos, err = readLengthDelimited(data, pos)
			if err != nil {
				return nil, err
			}
		case fn == 3 && wt == 0: // found bool
			v, m, err := readVarint(data, pos)
			if err != nil {
				return nil, err
			}
			pos += m
			found = v != 0
		default:
			pos, err = skipField(data, pos, wt)
			if err != nil {
				return nil, err
			}
		}
	}
	if !found || len(regBytes) == 0 {
		return nil, nil
	}
	reg, err := decodeObjectRegistration(regBytes)
	if err != nil {
		return nil, err
	}
	return &reg, nil
}

// ============================================================================
// DiscoverResponse decoder: request_id=1, registrations=2 (repeated message),
// total_count=3, next_page_token=4, has_more=5
// ============================================================================

func decodeDiscoverResponse(data []byte) (DiscoverPage, error) {
	var page DiscoverPage
	pos := 0
	for pos < len(data) {
		tag, n, err := readVarint(data, pos)
		if err != nil {
			return DiscoverPage{}, err
		}
		pos += n
		fn := tag >> 3
		wt := tag & 7
		switch {
		case fn == 2 && wt == 2:
			var chunk []byte
			chunk, pos, err = readLengthDelimited(data, pos)
			if err != nil {
				return DiscoverPage{}, err
			}
			reg, err := decodeObjectRegistration(chunk)
			if err != nil {
				return DiscoverPage{}, err
			}
			page.Registrations = append(page.Registrations, reg)
		case fn == 3 && wt == 0:
			v, m, err := readVarint(data, pos)
			if err != nil {
				return DiscoverPage{}, err
			}
			pos += m
			page.TotalCount = int64(v)
		case fn == 4 && wt == 2:
			var chunk []byte
			chunk, pos, err = readLengthDelimited(data, pos)
			if err != nil {
				return DiscoverPage{}, err
			}
			page.NextPageToken = string(chunk)
		case fn == 5 && wt == 0:
			v, m, err := readVarint(data, pos)
			if err != nil {
				return DiscoverPage{}, err
			}
			pos += m
			page.HasMore = v != 0
		default:
			pos, err = skipField(data, pos, wt)
			if err != nil {
				return DiscoverPage{}, err
			}
		}
	}
	return page, nil
}

// ============================================================================
// ObjectRegistration decoder
// ============================================================================

func decodeObjectRegistration(data []byte) (ObjectRegistration, error) {
	var reg ObjectRegistration
	pos := 0
	for pos < len(data) {
		tag, n, err := readVarint(data, pos)
		if err != nil {
			return reg, err
		}
		pos += n
		fn := tag >> 3
		wt := tag & 7
		switch wt {
		case 2: // length-delimited (string, bytes, embedded message)
			var raw []byte
			raw, pos, err = readLengthDelimited(data, pos)
			if err != nil {
				return reg, err
			}
			chunk := string(raw)
			switch fn {
			case 1:
				reg.ObjectID = chunk
			case 5:
				reg.TenantID = chunk
			case 6:
				reg.Namespace = chunk
			case 8:
				reg.GRPCAddress = chunk
			case 9:
				reg.ObjectCategory = chunk
			case 10:
				reg.Capabilities = append(reg.Capabilities, chunk)
			case 13:
				reg.Labels = append(reg.Labels, chunk)
			case 15, 16, 17:
				ms, err := decodeTimestampMs(raw)
				if err != nil {
					return reg, err
				}
				switch fn {
				case 15:
					reg.LastHeartbeatMs = &ms
				case 16:
					reg.CreatedAtMs = ms
				default:
					reg.UpdatedAtMs = ms
				}
			case 18:
				alias := chunk
				reg.Alias = &alias
			}
		case 0: // varint
			v, m, err := readVarint(data, pos)
			if err != nil {
				return reg, err
			}
			pos += m
			switch fn {
			case 3: // object_type enum
				reg.ObjectType = objectTypeToString(enumValue(v))
			case 12: // health_status enum
				reg.HealthStatus = healthStatusToString(enumValue(v))
			}
		default:
			pos, err = skipField(data, pos, wt)
			if err != nil {
				return reg, err
			}
		}
	}
	return reg, nil
}

// decodeTimestampMs reads a google.protobuf.Timestamp (seconds=1, nanos=2) as Unix epoch
// milliseconds, the unit every SDK time field uses; sub-millisecond nanos are truncated.
func decodeTimestampMs(data []byte) (int64, error) {
	var seconds int64
	var nanos int32
	pos := 0
	for pos < len(data) {
		tag, n, err := readVarint(data, pos)
		if err != nil {
			return 0, err
		}
		pos += n
		fn, wt := tag>>3, tag&7
		if wt != 0 {
			if pos, err = skipField(data, pos, wt); err != nil {
				return 0, err
			}
			continue
		}
		v, m, err := readVarint(data, pos)
		if err != nil {
			return 0, err
		}
		pos += m
		switch fn {
		case 1:
			seconds = int64(v)
		case 2:
			nanos = int32(v)
		}
	}
	return seconds*1000 + int64(nanos)/1_000_000, nil
}

// enumValue narrows a wire varint to an int32 enum value. An out-of-range value would wrap
// into a valid one under a plain int32 conversion, so it becomes -1, which no enum maps.
func enumValue(v uint64) int32 {
	if v > 0x7fffffff {
		return -1
	}
	return int32(v)
}

// healthStatusFromString maps a health status name ("healthy" or "HEALTH_STATUS_HEALTHY")
// to its proto enum value; ok is false for unknown names.
func healthStatusFromString(s string) (int32, bool) {
	switch s {
	case "unknown", "HEALTH_STATUS_UNKNOWN":
		return 0, true
	case "healthy", "HEALTH_STATUS_HEALTHY":
		return 1, true
	case "degraded", "HEALTH_STATUS_DEGRADED":
		return 2, true
	case "dead", "HEALTH_STATUS_DEAD":
		return 3, true
	case "starting", "HEALTH_STATUS_STARTING":
		return 4, true
	case "stopping", "HEALTH_STATUS_STOPPING":
		return 5, true
	}
	return 0, false
}

// healthStatusToString maps the HealthStatus proto enum to the lowercase names
// used by the other SDKs; unknown values map to "".
func healthStatusToString(n int32) string {
	switch n {
	case 0:
		return "unknown"
	case 1:
		return "healthy"
	case 2:
		return "degraded"
	case 3:
		return "dead"
	case 4:
		return "starting"
	case 5:
		return "stopping"
	}
	return ""
}

// ============================================================================
// Low-level proto encoding helpers (wire format)
// appendVarint/appendLengthDelimited defined in tuplespace_proto_wire.go
// ============================================================================

func appendStringField(buf []byte, fieldNum int, s string) []byte {
	tag := uint64(fieldNum<<3 | 2) // wire type 2 = length-delimited
	buf = appendVarint(buf, tag)
	buf = appendVarint(buf, uint64(len(s)))
	return append(buf, s...)
}

func appendVarintField(buf []byte, fieldNum int, v uint64) []byte {
	tag := uint64(fieldNum << 3) // wire type 0 = varint
	buf = appendVarint(buf, tag)
	return appendVarint(buf, v)
}
