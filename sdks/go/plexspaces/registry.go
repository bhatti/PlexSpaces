// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Object Registry client API. Shared by the native (host.go) and TinyGo WASM
// (host_wasm.go) builds: the request/response codecs live in registry_proto_wire.go and
// the host imports (hostRegistry*) are provided per build, so there is one copy of the
// API for both targets.

package plexspaces

import "errors"

// DefaultMaxDiscoverPages bounds DiscoverAll when the caller passes no limit.
const DefaultMaxDiscoverPages = 100

// ObjectRegistration holds metadata for a registered object.
//
// ObjectType is the lowercase name ("actor", "tuplespace", "service", "vm", "application",
// "workflow", "node", "process_group") or the exact proto name ("OBJECT_TYPE_ACTOR", ...).
// Registrations returned by the host always carry the lowercase name.
//
// CreatedAtMs, UpdatedAtMs and LastHeartbeatMs are Unix epoch milliseconds, the unit every
// SDK time field uses (like AgentStep.StartedAtMs); a plain integer instead of time.Time keeps
// the TinyGo WASM build free of the time package. They are set by the host, never sent on
// Register, and 0 / nil mean the host reported no value (LastHeartbeatMs is nil until the
// object has sent a heartbeat).
type ObjectRegistration struct {
	ObjectID        string   `json:"object_id"`
	ObjectType      string   `json:"object_type"`
	GRPCAddress     string   `json:"grpc_address"`
	ObjectCategory  string   `json:"object_category"`
	TenantID        string   `json:"tenant_id,omitempty"`
	Namespace       string   `json:"namespace,omitempty"`
	Capabilities    []string `json:"capabilities"`
	Labels          []string `json:"labels"`
	HealthStatus    string   `json:"health_status"`
	CreatedAtMs     int64    `json:"created_at_ms"`
	UpdatedAtMs     int64    `json:"updated_at_ms"`
	LastHeartbeatMs *int64   `json:"last_heartbeat_ms,omitempty"`
	Alias           *string  `json:"alias,omitempty"`
}

// Registry provides access to object registry operations.
type Registry struct{}

// Register registers an object in the registry.
func (r *Registry) Register(reg ObjectRegistration) error {
	reqBytes, err := encodeRegisterRequest(reg)
	if err != nil {
		return err
	}
	return checkError(hostRegistryRegister(string(reqBytes)))
}

// Unregister removes an object from the registry.
func (r *Registry) Unregister(objectID string, objectType int32, tenantID, namespace string) error {
	reqBytes, err := encodeUnregisterRequest(objectID, objectType, tenantID, namespace)
	if err != nil {
		return err
	}
	return checkError(hostRegistryUnregister(string(reqBytes)))
}

// Lookup finds an object by ID. Returns nil if not found.
func (r *Registry) Lookup(objectID string, objectType int32, tenantID, namespace string) (*ObjectRegistration, error) {
	reqBytes, err := encodeLookupRequest(objectID, objectType, tenantID, namespace, "")
	if err != nil {
		return nil, err
	}
	result := hostRegistryLookup(string(reqBytes))
	if isHostError(result) {
		return nil, &HostError{result}
	}
	if result == "" {
		return nil, nil
	}
	return decodeLookupResponse([]byte(result))
}

// LookupByAlias finds an object by alias. Returns nil if not found.
// Alias format: "{actor_type}:{name}:{namespace}:{tenant_id}"
func (r *Registry) LookupByAlias(alias string) (*ObjectRegistration, error) {
	result := hostRegistryLookupByAlias(alias)
	if isHostError(result) {
		return nil, &HostError{result}
	}
	if result == "" {
		return nil, nil
	}
	return decodeLookupResponse([]byte(result))
}

// DiscoverOptions holds filter criteria and the paging position for Discover.
//
// ObjectType 0 means no type filter. HealthStatus and HealthStatuses take the lowercase
// names ("healthy", "degraded", "dead", "starting", "stopping", "unknown") or the exact
// proto names ("HEALTH_STATUS_HEALTHY", ...); an object matches if its status is in their
// union. PageSize 0 selects the host default (100; the host clamps a larger value to 1000).
// PageToken is the NextPageToken of the previous page.
type DiscoverOptions struct {
	ObjectType     int32
	ObjectCategory string
	TenantID       string
	Namespace      string
	Capabilities   []string
	Labels         []string
	HealthStatus   string
	HealthStatuses []string
	PageSize       int32
	PageToken      string
}

// DiscoverPage is one page of a Discover result. When HasMore is true the host holds more
// matches than this page returned, so a caller that ignores it silently drops results;
// NextPageToken fetches the next page. TotalCount is the number of registrations in this
// page, not of all matches (the host does not count the rest).
type DiscoverPage struct {
	Registrations []ObjectRegistration
	NextPageToken string
	HasMore       bool
	TotalCount    int64
}

// Discover returns one page of the objects matching opts. Use DiscoverAll to collect
// every match.
func (r *Registry) Discover(opts DiscoverOptions) (DiscoverPage, error) {
	reqBytes, err := encodeDiscoverRequest(opts)
	if err != nil {
		return DiscoverPage{}, err
	}
	result := hostRegistryDiscover(string(reqBytes))
	if isHostError(result) {
		return DiscoverPage{}, &HostError{result}
	}
	return decodeDiscoverResponse([]byte(result))
}

// DiscoverAll collects every object matching opts by following NextPageToken until the
// host reports none. opts.PageSize is the size of each page and opts.PageToken must be
// empty. It returns an error rather than a truncated list when more than maxPages pages
// remain (0 selects DefaultMaxDiscoverPages), which bounds a runaway or looping host.
func (r *Registry) DiscoverAll(opts DiscoverOptions, maxPages int) ([]ObjectRegistration, error) {
	if opts.PageToken != "" {
		return nil, errors.New("registry: DiscoverAll manages PageToken itself")
	}
	if maxPages <= 0 {
		maxPages = DefaultMaxDiscoverPages
	}
	var all []ObjectRegistration
	for i := 0; i < maxPages; i++ {
		page, err := r.Discover(opts)
		if err != nil {
			return nil, err
		}
		all = append(all, page.Registrations...)
		if page.NextPageToken == "" {
			if page.HasMore {
				return nil, errors.New("registry: has_more set without a next_page_token")
			}
			return all, nil
		}
		opts.PageToken = page.NextPageToken
	}
	return nil, errors.New("registry: DiscoverAll exceeded the page limit; narrow the filters")
}

// Heartbeat updates the heartbeat for a registered object.
func (r *Registry) Heartbeat(objectID string, objectType int32, tenantID, namespace string) error {
	reqBytes, err := encodeHeartbeatRequest(objectID, objectType, tenantID, namespace)
	if err != nil {
		return err
	}
	return checkError(hostRegistryHeartbeat(string(reqBytes)))
}
