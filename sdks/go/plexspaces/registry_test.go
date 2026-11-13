// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors

//go:build !wasm

package plexspaces

import (
	"encoding/hex"
	"encoding/json"
	"errors"
	"os"
	"testing"
)

// goldenFields is the language-neutral field set of sdks/testdata/registry_golden.json;
// keys a vector omits keep their proto default.
type goldenFields struct {
	ObjectID        string         `json:"object_id"`
	ObjectType      string         `json:"object_type"`
	TenantID        string         `json:"tenant_id"`
	Namespace       string         `json:"namespace"`
	GRPCAddress     string         `json:"grpc_address"`
	ObjectCategory  string         `json:"object_category"`
	Capabilities    []string       `json:"capabilities"`
	Labels          []string       `json:"labels"`
	HealthStatus    string         `json:"health_status"`
	Alias           string         `json:"alias"`
	CreatedAtMs     int64          `json:"created_at_ms"`
	UpdatedAtMs     int64          `json:"updated_at_ms"`
	LastHeartbeatMs *int64         `json:"last_heartbeat_ms"`
	HealthStatuses  []string       `json:"health_statuses"`
	PageSize        int32          `json:"page_size"`
	PageToken       string         `json:"page_token"`
	Found           bool           `json:"found"`
	Registration    *goldenFields  `json:"registration"`
	Registrations   []goldenFields `json:"registrations"`
	TotalCount      int64          `json:"total_count"`
	NextPageToken   string         `json:"next_page_token"`
	HasMore         bool           `json:"has_more"`
}

type goldenVector struct {
	Name    string       `json:"name"`
	Message string       `json:"message"`
	Kind    string       `json:"kind"`
	Hex     string       `json:"hex"`
	Fields  goldenFields `json:"fields"`
}

func loadGoldenVectors(t *testing.T) []goldenVector {
	t.Helper()
	raw, err := os.ReadFile("../../testdata/registry_golden.json")
	if err != nil {
		t.Fatal(err)
	}
	var file struct {
		Vectors []goldenVector `json:"vectors"`
	}
	if err := json.Unmarshal(raw, &file); err != nil {
		t.Fatal(err)
	}
	return file.Vectors
}

func goldenObjectType(t *testing.T, name string) int32 {
	t.Helper()
	if name == "" {
		return 0
	}
	v, ok := objectTypeFromString(name)
	if !ok {
		t.Fatalf("golden object_type %q", name)
	}
	return v
}

func equalStrings(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i] != b[i] {
			return false
		}
	}
	return true
}

func assertRegistration(t *testing.T, got ObjectRegistration, want goldenFields) {
	t.Helper()
	alias := ""
	if got.Alias != nil {
		alias = *got.Alias
	}
	if got.ObjectID != want.ObjectID || got.ObjectType != want.ObjectType || got.TenantID != want.TenantID ||
		got.Namespace != want.Namespace || got.GRPCAddress != want.GRPCAddress ||
		got.ObjectCategory != want.ObjectCategory || got.HealthStatus != want.HealthStatus ||
		alias != want.Alias || !equalStrings(got.Capabilities, want.Capabilities) ||
		!equalStrings(got.Labels, want.Labels) ||
		got.CreatedAtMs != want.CreatedAtMs || got.UpdatedAtMs != want.UpdatedAtMs ||
		(got.LastHeartbeatMs == nil) != (want.LastHeartbeatMs == nil) ||
		(got.LastHeartbeatMs != nil && *got.LastHeartbeatMs != *want.LastHeartbeatMs) {
		t.Fatalf("registration: got %+v want %+v", got, want)
	}
}

func TestRegistryGoldenVectors(t *testing.T) {
	for _, v := range loadGoldenVectors(t) {
		t.Run(v.Name, func(t *testing.T) {
			f := v.Fields
			if v.Kind == "request" {
				var got []byte
				var err error
				switch v.Message {
				case "RegisterRequest":
					alias := f.Alias
					got, err = encodeRegisterRequest(ObjectRegistration{
						ObjectID: f.ObjectID, ObjectType: f.ObjectType, TenantID: f.TenantID, Namespace: f.Namespace,
						GRPCAddress: f.GRPCAddress, ObjectCategory: f.ObjectCategory,
						Capabilities: f.Capabilities, Labels: f.Labels, Alias: &alias,
					})
				case "UnregisterRequest":
					got, err = encodeUnregisterRequest(f.ObjectID, goldenObjectType(t, f.ObjectType), f.TenantID, f.Namespace)
				case "HeartbeatRequest":
					got, err = encodeHeartbeatRequest(f.ObjectID, goldenObjectType(t, f.ObjectType), f.TenantID, f.Namespace)
				case "LookupRequest":
					got, err = encodeLookupRequest(f.ObjectID, goldenObjectType(t, f.ObjectType), f.TenantID, f.Namespace, f.Alias)
				case "DiscoverRequest":
					got, err = encodeDiscoverRequest(DiscoverOptions{
						ObjectType: goldenObjectType(t, f.ObjectType), ObjectCategory: f.ObjectCategory,
						TenantID: f.TenantID, Namespace: f.Namespace, Capabilities: f.Capabilities, Labels: f.Labels,
						HealthStatus: f.HealthStatus, HealthStatuses: f.HealthStatuses,
						PageSize: f.PageSize, PageToken: f.PageToken,
					})
				default:
					t.Fatalf("unknown request message %s", v.Message)
				}
				if err != nil {
					t.Fatal(err)
				}
				if hex.EncodeToString(got) != v.Hex {
					t.Fatalf("got %x want %s", got, v.Hex)
				}
				return
			}

			data, err := hex.DecodeString(v.Hex)
			if err != nil {
				t.Fatal(err)
			}
			if v.Message == "LookupResponse" {
				got, err := decodeLookupResponse(data)
				if err != nil {
					t.Fatal(err)
				}
				if !f.Found {
					if got != nil {
						t.Fatalf("want not found, got %+v", got)
					}
					return
				}
				assertRegistration(t, *got, *f.Registration)
				return
			}
			page, err := decodeDiscoverResponse(data)
			if err != nil {
				t.Fatal(err)
			}
			if page.TotalCount != f.TotalCount || page.NextPageToken != f.NextPageToken || page.HasMore != f.HasMore ||
				len(page.Registrations) != len(f.Registrations) {
				t.Fatalf("page: got %+v want %+v", page, f)
			}
			for i, want := range f.Registrations {
				assertRegistration(t, page.Registrations[i], want)
			}
		})
	}
}

func registerStub(t *testing.T, reg ObjectRegistration) {
	t.Helper()
	if err := (&Registry{}).Register(reg); err != nil {
		t.Fatal(err)
	}
}

func objectIDs(regs []ObjectRegistration) []string {
	ids := make([]string, len(regs))
	for i, r := range regs {
		ids[i] = r.ObjectID
	}
	return ids
}

func TestDiscoverPagesInKeyOrderAndDiscoverAllFollowsTokens(t *testing.T) {
	ResetStubs()
	r := &Registry{}
	for _, id := range []string{"e", "b", "d", "a", "c"} {
		registerStub(t, ObjectRegistration{ObjectID: id, ObjectType: "actor", ObjectCategory: "w"})
	}
	registerStub(t, ObjectRegistration{ObjectID: "svc", ObjectType: "service"})

	first, err := r.Discover(DiscoverOptions{ObjectType: ObjectType.ACTOR, PageSize: 2})
	if err != nil {
		t.Fatal(err)
	}
	if !equalStrings(objectIDs(first.Registrations), []string{"a", "b"}) || !first.HasMore ||
		first.TotalCount != 2 || first.NextPageToken == "" {
		t.Fatalf("first page: %+v", first)
	}
	second, err := r.Discover(DiscoverOptions{ObjectType: ObjectType.ACTOR, PageSize: 2, PageToken: first.NextPageToken})
	if err != nil || !equalStrings(objectIDs(second.Registrations), []string{"c", "d"}) {
		t.Fatalf("second page: %+v %v", second, err)
	}

	all, err := r.DiscoverAll(DiscoverOptions{ObjectType: ObjectType.ACTOR, PageSize: 2}, 0)
	if err != nil || !equalStrings(objectIDs(all), []string{"a", "b", "c", "d", "e"}) {
		t.Fatalf("DiscoverAll: %v %v", objectIDs(all), err)
	}
	// Without a type filter the service registration follows the actors of the same tenant and namespace.
	if everything, err := r.DiscoverAll(DiscoverOptions{PageSize: 4}, 0); err != nil || len(everything) != 6 {
		t.Fatalf("unfiltered DiscoverAll: %v %v", objectIDs(everything), err)
	}
}

func TestDiscoverAllRefusesToTruncate(t *testing.T) {
	ResetStubs()
	r := &Registry{}
	for _, id := range []string{"a", "b", "c"} {
		registerStub(t, ObjectRegistration{ObjectID: id, ObjectType: "actor"})
	}
	if _, err := r.DiscoverAll(DiscoverOptions{PageSize: 1}, 2); err == nil {
		t.Fatal("DiscoverAll must fail when pages remain after maxPages")
	}
	if _, err := r.DiscoverAll(DiscoverOptions{PageToken: "x"}, 0); err == nil {
		t.Fatal("DiscoverAll must reject a caller-supplied PageToken")
	}
	if all, err := r.DiscoverAll(DiscoverOptions{PageSize: 1}, 3); err != nil || len(all) != 3 {
		t.Fatalf("exactly maxPages pages must succeed: %v %v", objectIDs(all), err)
	}
}

func TestDiscoverSurfacesHostErrors(t *testing.T) {
	ResetStubs()
	r := &Registry{}
	var hostErr *HostError
	if _, err := r.Discover(DiscoverOptions{PageToken: "not-a-token"}); !errors.As(err, &hostErr) {
		t.Fatalf("invalid page token must surface as HostError, got %v", err)
	}
}

func TestDiscoverClampsOversizedPage(t *testing.T) {
	ResetStubs()
	r := &Registry{}
	registerStub(t, ObjectRegistration{ObjectID: "a", ObjectType: "actor"})
	registerStub(t, ObjectRegistration{ObjectID: "b", ObjectType: "actor"})
	// The host clamps page_size to 1000 instead of rejecting a larger one.
	page, err := r.Discover(DiscoverOptions{PageSize: 1001})
	if err != nil || len(page.Registrations) != 2 || page.TotalCount != 2 || page.HasMore {
		t.Fatalf("oversized page must be clamped, got %+v %v", page, err)
	}
}

func TestStubRegistryKeysByTenantNamespaceAndType(t *testing.T) {
	ResetStubs()
	r := &Registry{}
	registerStub(t, ObjectRegistration{ObjectID: "x", ObjectType: "actor", TenantID: "t1", Namespace: "n"})
	registerStub(t, ObjectRegistration{ObjectID: "x", ObjectType: "actor", TenantID: "t2", Namespace: "n"})
	registerStub(t, ObjectRegistration{ObjectID: "x", ObjectType: "service", TenantID: "t1", Namespace: "n"})

	page, err := r.Discover(DiscoverOptions{TenantID: "t1"})
	if err != nil || len(page.Registrations) != 2 || page.TotalCount != 2 {
		t.Fatalf("tenant filter: %+v %v", page, err)
	}
	if got, err := r.Lookup("x", ObjectType.SERVICE, "t1", "n"); err != nil || got == nil || got.ObjectType != "service" {
		t.Fatalf("lookup by full key: %+v %v", got, err)
	}
	if got, err := r.Lookup("x", ObjectType.SERVICE, "t2", "n"); err != nil || got != nil {
		t.Fatalf("a key in another tenant must not match: %+v %v", got, err)
	}
	if err := r.Unregister("x", ObjectType.ACTOR, "t1", "n"); err != nil {
		t.Fatal(err)
	}
	if page, _ = r.Discover(DiscoverOptions{}); len(page.Registrations) != 2 {
		t.Fatalf("unregister must remove only its own key: %+v", page)
	}
}

func TestStubRegistryHonoursHealthAndOtherFilters(t *testing.T) {
	ResetStubs()
	r := &Registry{}
	registerStub(t, ObjectRegistration{ObjectID: "a", ObjectType: "actor", Capabilities: []string{"p", "q"}, Labels: []string{"l1"}})
	registerStub(t, ObjectRegistration{ObjectID: "b", ObjectType: "actor", Capabilities: []string{"p"}, Labels: []string{"l2"}})
	stubState.mu.Lock()
	key := registryKey{"", "", 1, "b"}
	dead := stubState.registryStore[key]
	dead.HealthStatus = "dead"
	stubState.registryStore[key] = dead
	stubState.mu.Unlock()

	cases := []struct {
		name string
		opts DiscoverOptions
		want []string
	}{
		{"healthy only", DiscoverOptions{HealthStatus: "healthy"}, []string{"a"}},
		{"dead only", DiscoverOptions{HealthStatuses: []string{"HEALTH_STATUS_DEAD"}}, []string{"b"}},
		{"union of both", DiscoverOptions{HealthStatus: "healthy", HealthStatuses: []string{"dead"}}, []string{"a", "b"}},
		{"unknown matches neither", DiscoverOptions{HealthStatus: "unknown"}, nil},
		{"all capabilities", DiscoverOptions{Capabilities: []string{"p", "q"}}, []string{"a"}},
		{"any label", DiscoverOptions{Labels: []string{"l2", "zz"}}, []string{"b"}},
	}
	for _, c := range cases {
		page, err := r.Discover(c.opts)
		if err != nil || !equalStrings(objectIDs(page.Registrations), c.want) {
			t.Errorf("%s: got %v %v want %v", c.name, objectIDs(page.Registrations), err, c.want)
		}
	}
	if got, err := r.Lookup("b", ObjectType.ACTOR, "", ""); err != nil || got.HealthStatus != "dead" {
		t.Fatalf("lookup must report stored health: %+v %v", got, err)
	}
}

func TestStubRegistryAliasLookup(t *testing.T) {
	ResetStubs()
	r := &Registry{}
	alias := "Counter:c1:ns:t1"
	registerStub(t, ObjectRegistration{ObjectID: "c1", ObjectType: "actor", TenantID: "t1", Namespace: "ns", Alias: &alias})
	if got, err := r.LookupByAlias(alias); err != nil || got == nil || got.ObjectID != "c1" {
		t.Fatalf("alias lookup: %+v %v", got, err)
	}
	if got, err := r.LookupByAlias("missing"); err != nil || got != nil {
		t.Fatalf("missing alias: %+v %v", got, err)
	}
	req, err := encodeLookupRequest("", 0, "t1", "ns", alias)
	if err != nil {
		t.Fatal(err)
	}
	if got, err := decodeLookupResponse([]byte(hostRegistryLookup(string(req)))); err != nil || got == nil || got.ObjectID != "c1" {
		t.Fatalf("alias lookup request: %+v %v", got, err)
	}
	if req, _ = encodeLookupRequest("", 0, "other", "ns", alias); hostRegistryLookup(string(req)) != "" {
		t.Fatal("an alias in another tenant must not match")
	}
}

// Hostile bytes must produce an ERROR result, never a panic or a hang.
func TestStubRegistryRejectsMalformedRequests(t *testing.T) {
	ResetStubs()
	huge := []byte{0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01}
	bad := [][]byte{
		{0x0f},                        // unknown wire type
		{0x12, 0x05, 'a'},             // string longer than the message
		append([]byte{0x12}, huge...), // overflowing length
		{0x18, 0x80},                  // truncated varint
		{0x1a, 0x05, 'a'},             // truncated category
		{0x7a, 0x02, 0x80},            // truncated packed health_statuses
		append([]byte{0x2a}, huge...), // overflowing skipped length
	}
	calls := map[string]func(string) string{
		"register":   hostRegistryRegister,
		"unregister": hostRegistryUnregister,
		"lookup":     hostRegistryLookup,
		"discover":   hostRegistryDiscover,
	}
	for name, call := range calls {
		for i, b := range bad {
			if !isHostError(call(string(b))) {
				t.Errorf("%s case %d: want ERROR result", name, i)
			}
		}
	}
	if !isHostError(hostRegistryLookup("")) {
		t.Error("lookup without object_id or alias must be an error")
	}
	if isHostError(hostRegistryDiscover(string(appendVarintField(nil, 11, 1001)))) {
		t.Error("page_size over the cap is clamped, not an error")
	}
	if !isHostError(hostRegistryRegister("")) {
		t.Error("register without an object type must be an error")
	}
}

func TestStubPageTokenRoundTrip(t *testing.T) {
	want := registryKey{"t", "n", 3, "id"}
	got, err := parseStubPageToken(stubPageToken(want))
	if err != nil || got != want {
		t.Fatalf("got %+v %v", got, err)
	}
	for _, bad := range []string{"", "v1.", "v1.zz", "v2." + hex.EncodeToString([]byte("a\x00b\x001\x00c")),
		"v1." + hex.EncodeToString([]byte("a\x00b\x00x\x00c")), "v1." + hex.EncodeToString([]byte("only"))} {
		if _, err := parseStubPageToken(bad); err == nil {
			t.Errorf("token %q must be rejected", bad)
		}
	}
}
