// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Object Registry stubs for native Go builds. They decode the same protobuf requests the
// WASM host receives and answer like the host does (registrations keyed by tenant,
// namespace, type and id; results ordered by that key; opaque page tokens), so tests of
// code built on Registry exercise the real codecs and paging contract.

//go:build !wasm

package plexspaces

import (
	"encoding/hex"
	"errors"
	"sort"
	"strconv"
	"strings"
)

// registryKey is the host's registry key; its ordering is the order Discover returns.
type registryKey struct {
	tenantID   string
	namespace  string
	objectType int32
	objectID   string
}

func (k registryKey) less(o registryKey) bool {
	if k.tenantID != o.tenantID {
		return k.tenantID < o.tenantID
	}
	if k.namespace != o.namespace {
		return k.namespace < o.namespace
	}
	if k.objectType != o.objectType {
		return k.objectType < o.objectType
	}
	return k.objectID < o.objectID
}

const (
	stubDefaultPageSize = 100
	stubMaxPageSize     = 1000
	stubPageTokenPrefix = "v1."
)

// stubPageToken encodes the last key of a page; the next page starts after it.
func stubPageToken(k registryKey) string {
	raw := k.tenantID + "\x00" + k.namespace + "\x00" + strconv.Itoa(int(k.objectType)) + "\x00" + k.objectID
	return stubPageTokenPrefix + hex.EncodeToString([]byte(raw))
}

func parseStubPageToken(token string) (registryKey, error) {
	raw, err := hex.DecodeString(strings.TrimPrefix(token, stubPageTokenPrefix))
	parts := strings.SplitN(string(raw), "\x00", 4)
	if err != nil || !strings.HasPrefix(token, stubPageTokenPrefix) || len(parts) != 4 {
		return registryKey{}, errors.New("registry: invalid page_token")
	}
	objectType, err := strconv.Atoi(parts[2])
	if err != nil {
		return registryKey{}, errors.New("registry: invalid page_token")
	}
	return registryKey{parts[0], parts[1], int32(objectType), parts[3]}, nil
}

// registryKeyRequest holds the fields Unregister, Lookup and Heartbeat requests share.
type registryKeyRequest struct {
	objectID   string
	objectType int32
	tenantID   string
	namespace  string
	alias      string
}

func parseRegistryKeyRequest(b []byte) (registryKeyRequest, error) {
	var req registryKeyRequest
	pos := 0
	for pos < len(b) {
		tag, n, err := readVarint(b, pos)
		if err != nil {
			return req, err
		}
		pos += n
		fn, wt := tag>>3, tag&7
		switch {
		case wt == 2 && (fn == 2 || fn == 4 || fn == 5 || fn == 6):
			var raw []byte
			if raw, pos, err = readLengthDelimited(b, pos); err != nil {
				return req, err
			}
			switch fn {
			case 2:
				req.objectID = string(raw)
			case 4:
				req.tenantID = string(raw)
			case 5:
				req.namespace = string(raw)
			case 6:
				req.alias = string(raw)
			}
		case fn == 3 && wt == 0:
			v, m, err := readVarint(b, pos)
			if err != nil {
				return req, err
			}
			pos += m
			req.objectType = enumValue(v)
		default:
			if pos, err = skipField(b, pos, wt); err != nil {
				return req, err
			}
		}
	}
	return req, nil
}

func (r registryKeyRequest) key() (registryKey, error) {
	if err := validateObjectType(r.objectType); err != nil {
		return registryKey{}, err
	}
	return registryKey{r.tenantID, r.namespace, r.objectType, r.objectID}, nil
}

// discoverRequest is the decoded DiscoverRequest.
type discoverRequest struct {
	objectType     int32
	objectCategory string
	tenantID       string
	namespace      string
	capabilities   []string
	labels         []string
	healthStatuses map[int32]bool
	pageSize       int32
	pageToken      string
}

func parseDiscoverRequest(b []byte) (discoverRequest, error) {
	req := discoverRequest{healthStatuses: map[int32]bool{}}
	pos := 0
	for pos < len(b) {
		tag, n, err := readVarint(b, pos)
		if err != nil {
			return req, err
		}
		pos += n
		fn, wt := tag>>3, tag&7
		switch {
		case wt == 2 && (fn == 3 || fn == 5 || fn == 6 || fn == 7 || fn == 8 || fn == 12):
			var raw []byte
			if raw, pos, err = readLengthDelimited(b, pos); err != nil {
				return req, err
			}
			switch fn {
			case 3:
				req.objectCategory = string(raw)
			case 5:
				req.tenantID = string(raw)
			case 6:
				req.namespace = string(raw)
			case 7:
				req.capabilities = append(req.capabilities, string(raw))
			case 8:
				req.labels = append(req.labels, string(raw))
			case 12:
				req.pageToken = string(raw)
			}
		case wt == 0 && (fn == 2 || fn == 9 || fn == 11 || fn == 15):
			v, m, err := readVarint(b, pos)
			if err != nil {
				return req, err
			}
			pos += m
			switch fn {
			case 2:
				req.objectType = enumValue(v)
			case 9:
				if v != 0 {
					req.healthStatuses[enumValue(v)] = true
				}
			case 11:
				req.pageSize = enumValue(v)
			case 15:
				req.healthStatuses[enumValue(v)] = true
			}
		case fn == 15 && wt == 2: // packed health_statuses
			var packed []byte
			if packed, pos, err = readLengthDelimited(b, pos); err != nil {
				return req, err
			}
			for p := 0; p < len(packed); {
				v, m, err := readVarint(packed, p)
				if err != nil {
					return req, err
				}
				p += m
				req.healthStatuses[enumValue(v)] = true
			}
		default:
			if pos, err = skipField(b, pos, wt); err != nil {
				return req, err
			}
		}
	}
	return req, nil
}

func (r discoverRequest) matches(k registryKey, reg ObjectRegistration) bool {
	if r.objectType != 0 && k.objectType != r.objectType {
		return false
	}
	if r.objectCategory != "" && reg.ObjectCategory != r.objectCategory {
		return false
	}
	if r.tenantID != "" && k.tenantID != r.tenantID {
		return false
	}
	if r.namespace != "" && k.namespace != r.namespace {
		return false
	}
	for _, want := range r.capabilities {
		if !containsString(reg.Capabilities, want) {
			return false
		}
	}
	if len(r.labels) > 0 {
		hit := false
		for _, want := range r.labels {
			hit = hit || containsString(reg.Labels, want)
		}
		if !hit {
			return false
		}
	}
	if len(r.healthStatuses) > 0 {
		status, _ := healthStatusFromString(reg.HealthStatus)
		if !r.healthStatuses[status] {
			return false
		}
	}
	return true
}

func containsString(list []string, s string) bool {
	for _, v := range list {
		if v == s {
			return true
		}
	}
	return false
}

// sortedRegistryKeys returns the stored keys in host order. The caller holds stubState.mu.
func sortedRegistryKeys() []registryKey {
	keys := make([]registryKey, 0, len(stubState.registryStore))
	for k := range stubState.registryStore {
		keys = append(keys, k)
	}
	sort.Slice(keys, func(i, j int) bool { return keys[i].less(keys[j]) })
	return keys
}

// encodeStoredRegistration is encodeObjectRegistration plus health_status, which only
// responses carry.
func encodeStoredRegistration(reg ObjectRegistration) ([]byte, error) {
	b, err := encodeObjectRegistration(reg)
	if err != nil {
		return nil, err
	}
	if status, ok := healthStatusFromString(reg.HealthStatus); ok {
		b = appendVarintField(b, 12, uint64(status))
	}
	return b, nil
}

// encodeLookupResponse: registration=2, found=3. Not found is the empty message.
func encodeLookupResponse(reg *ObjectRegistration) string {
	if reg == nil {
		return ""
	}
	inner, err := encodeStoredRegistration(*reg)
	if err != nil {
		return errorPrefix + err.Error()
	}
	return string(appendVarintField(appendLengthDelimited(nil, 2, inner), 3, 1))
}

func hostRegistryRegister(request string) string {
	b := []byte(request)
	var regBytes []byte
	for pos := 0; pos < len(b); {
		tag, n, err := readVarint(b, pos)
		if err != nil {
			return errorPrefix + err.Error()
		}
		pos += n
		if tag>>3 == 2 && tag&7 == 2 {
			if regBytes, pos, err = readLengthDelimited(b, pos); err != nil {
				return errorPrefix + err.Error()
			}
		} else if pos, err = skipField(b, pos, tag&7); err != nil {
			return errorPrefix + err.Error()
		}
	}
	reg, err := decodeObjectRegistration(regBytes)
	if err != nil {
		return errorPrefix + err.Error()
	}
	objectType, ok := objectTypeFromString(reg.ObjectType)
	if !ok {
		return errorPrefix + errObjectTypeRequired.Error()
	}
	reg.HealthStatus = "healthy"
	stubState.mu.Lock()
	defer stubState.mu.Unlock()
	stubState.registryStore[registryKey{reg.TenantID, reg.Namespace, objectType, reg.ObjectID}] = reg
	return ""
}

func hostRegistryUnregister(request string) string {
	req, err := parseRegistryKeyRequest([]byte(request))
	if err != nil {
		return errorPrefix + err.Error()
	}
	key, err := req.key()
	if err != nil {
		return errorPrefix + err.Error()
	}
	stubState.mu.Lock()
	defer stubState.mu.Unlock()
	delete(stubState.registryStore, key)
	return ""
}

func hostRegistryLookup(request string) string {
	req, err := parseRegistryKeyRequest([]byte(request))
	if err != nil {
		return errorPrefix + err.Error()
	}
	stubState.mu.Lock()
	defer stubState.mu.Unlock()
	if req.objectID == "" {
		return lookupAliasLocked(req.alias, req.tenantID, req.namespace)
	}
	key, err := req.key()
	if err != nil {
		return errorPrefix + err.Error()
	}
	reg, ok := stubState.registryStore[key]
	if !ok {
		return encodeLookupResponse(nil)
	}
	return encodeLookupResponse(&reg)
}

func hostRegistryLookupByAlias(alias string) string {
	stubState.mu.Lock()
	defer stubState.mu.Unlock()
	return lookupAliasLocked(alias, "", "")
}

// lookupAliasLocked resolves an alias, optionally scoped to a tenant and namespace.
func lookupAliasLocked(alias, tenantID, namespace string) string {
	if alias == "" {
		return errorPrefix + "registry: object_id or alias is required"
	}
	for _, k := range sortedRegistryKeys() {
		reg := stubState.registryStore[k]
		if reg.Alias == nil || *reg.Alias != alias {
			continue
		}
		if (tenantID == "" || k.tenantID == tenantID) && (namespace == "" || k.namespace == namespace) {
			return encodeLookupResponse(&reg)
		}
	}
	return encodeLookupResponse(nil)
}

func hostRegistryDiscover(request string) string {
	req, err := parseDiscoverRequest([]byte(request))
	if err != nil {
		return errorPrefix + err.Error()
	}
	// Like the host: a page size of zero or less selects the default and a larger one is
	// clamped to the maximum.
	pageSize := int(req.pageSize)
	if pageSize <= 0 {
		pageSize = stubDefaultPageSize
	}
	pageSize = min(pageSize, stubMaxPageSize)

	stubState.mu.Lock()
	defer stubState.mu.Unlock()
	var matches []registryKey
	for _, k := range sortedRegistryKeys() {
		if req.matches(k, stubState.registryStore[k]) {
			matches = append(matches, k)
		}
	}
	start := 0
	if req.pageToken != "" {
		after, err := parseStubPageToken(req.pageToken)
		if err != nil {
			return errorPrefix + err.Error()
		}
		start = sort.Search(len(matches), func(i int) bool { return after.less(matches[i]) })
	}
	end := min(start+pageSize, len(matches))

	var out []byte
	for _, k := range matches[start:end] {
		inner, err := encodeStoredRegistration(stubState.registryStore[k])
		if err != nil {
			return errorPrefix + err.Error()
		}
		out = appendLengthDelimited(out, 2, inner)
	}
	// total_count is the size of this page, like the host's, not of all matches.
	out = appendVarintField(out, 3, uint64(end-start))
	if end < len(matches) {
		out = appendStringField(out, 4, stubPageToken(matches[end-1]))
		out = appendVarintField(out, 5, 1)
	}
	return string(out)
}

func hostRegistryHeartbeat(request string) string {
	return ""
}
