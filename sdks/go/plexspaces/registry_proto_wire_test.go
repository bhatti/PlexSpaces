// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors

package plexspaces

import (
	"bytes"
	"testing"
)

func TestRegistryEncodersRejectMissingOrUnknownObjectType(t *testing.T) {
	if _, err := encodeRegisterRequest(ObjectRegistration{ObjectID: "a"}); err == nil {
		t.Fatal("register without object_type must fail")
	}
	if _, err := encodeRegisterRequest(ObjectRegistration{ObjectID: "a", ObjectType: "actr"}); err == nil {
		t.Fatal("register with unknown object_type must fail")
	}
	for _, bad := range []int32{0, 9, -1} {
		if _, err := encodeUnregisterRequest("a", bad, "", ""); err == nil {
			t.Fatalf("unregister type %d must fail", bad)
		}
		if _, err := encodeLookupRequest("a", bad, "", "", ""); err == nil {
			t.Fatalf("lookup type %d must fail", bad)
		}
		if _, err := encodeHeartbeatRequest("a", bad, "", ""); err == nil {
			t.Fatalf("heartbeat type %d must fail", bad)
		}
	}
	if _, err := encodeDiscoverRequest(DiscoverOptions{ObjectType: 9}); err == nil {
		t.Fatal("discover with unknown type must fail")
	}
	if _, err := encodeDiscoverRequest(DiscoverOptions{ObjectCategory: "x"}); err != nil {
		t.Fatalf("discover without type is an unfiltered query: %v", err)
	}
}

func TestRegistryRequestFieldNumbers(t *testing.T) {
	got, err := encodeRegisterRequest(ObjectRegistration{ObjectID: "a", ObjectType: "actor", ObjectCategory: "c"})
	if err != nil {
		t.Fatal(err)
	}
	// RegisterRequest.registration = 2; ObjectRegistration object_id=1, object_type=3, object_category=9.
	want := []byte{0x12, 0x08, 0x0a, 0x01, 'a', 0x18, 0x01, 0x4a, 0x01, 'c'}
	if !bytes.Equal(got, want) {
		t.Fatalf("register: got %x want %x", got, want)
	}

	// object_id=2, object_type=3, tenant_id=4, namespace=5.
	want = []byte{0x12, 0x01, 'a', 0x18, 0x01, 0x22, 0x01, 't', 0x2a, 0x01, 'n'}
	if got, _ = encodeUnregisterRequest("a", 1, "t", "n"); !bytes.Equal(got, want) {
		t.Fatalf("unregister: got %x want %x", got, want)
	}
	if got, _ = encodeHeartbeatRequest("a", 1, "t", "n"); !bytes.Equal(got, want) {
		t.Fatalf("heartbeat: got %x want %x", got, want)
	}

	// object_id=2, object_type=3, alias=6.
	want = []byte{0x12, 0x01, 'a', 0x18, 0x03, 0x32, 0x01, 'z'}
	if got, _ = encodeLookupRequest("a", 3, "", "", "z"); !bytes.Equal(got, want) {
		t.Fatalf("lookup: got %x want %x", got, want)
	}

	// object_type=2, object_category=3, capabilities=7, labels=8, page_size=11.
	want = []byte{0x10, 0x01, 0x1a, 0x01, 'c', 0x3a, 0x01, 'p', 0x42, 0x01, 'l', 0x58, 0x05}
	opts := DiscoverOptions{ObjectType: 1, ObjectCategory: "c", Capabilities: []string{"p"}, Labels: []string{"l"}, PageSize: 5}
	if got, _ = encodeDiscoverRequest(opts); !bytes.Equal(got, want) {
		t.Fatalf("discover: got %x want %x", got, want)
	}
}

func TestRegistryResponsesDecode(t *testing.T) {
	reg := []byte{0x0a, 0x01, 'a', 0x18, 0x01, 0x4a, 0x01, 'c'}
	// LookupResponse: request_id=1, registration=2, found=3.
	lookup := append([]byte{0x0a, 0x01, 'r', 0x12, byte(len(reg))}, reg...)
	lookup = append(lookup, 0x18, 0x01)
	got, err := decodeLookupResponse(lookup)
	if err != nil || got == nil || got.ObjectID != "a" || got.ObjectType != "actor" || got.ObjectCategory != "c" {
		t.Fatalf("lookup decode: %+v %v", got, err)
	}
	if got, err = decodeLookupResponse(nil); got != nil || err != nil {
		t.Fatal("empty lookup response is not found")
	}

	// DiscoverResponse: registrations=2 (repeated), total_count=3.
	disc := append([]byte{0x12, byte(len(reg))}, reg...)
	disc = append(disc, 0x12, byte(len(reg)))
	disc = append(disc, reg...)
	disc = append(disc, 0x18, 0x02)
	if page, err := decodeDiscoverResponse(disc); err != nil || len(page.Registrations) != 2 ||
		page.Registrations[1].ObjectID != "a" || page.TotalCount != 2 {
		t.Fatalf("discover decode: %+v %v", page, err)
	}
}

func TestRegistryDecodeHealthStatus(t *testing.T) {
	// object_id=1 "a", health_status=12 DEGRADED(2).
	reg := []byte{0x0a, 0x01, 'a', 0x60, 0x02}
	got, err := decodeObjectRegistration(reg)
	if err != nil || got.HealthStatus != "degraded" {
		t.Fatalf("health_status: %+v %v", got, err)
	}
}

func TestRegistryDecodeIgnoresEnumValuesThatWrapInt32(t *testing.T) {
	// object_type = 2^32 + 1 and health_status = 2^32 + 1 would read as ACTOR/HEALTHY
	// under a plain int32 conversion.
	wrapped := []byte{0x81, 0x80, 0x80, 0x80, 0x10}
	reg := append([]byte{0x18}, wrapped...)
	reg = append(reg, 0x60)
	reg = append(reg, wrapped...)
	got, err := decodeObjectRegistration(reg)
	if err != nil || got.ObjectType != "" || got.HealthStatus != "" {
		t.Fatalf("wrapped enums must decode as unknown: %+v %v", got, err)
	}
}

func TestRegistryObjectTypeNamesAreLowercaseOrExactProtoNames(t *testing.T) {
	for _, name := range []string{"actor", "OBJECT_TYPE_ACTOR", "process_group", "OBJECT_TYPE_PROCESS_GROUP"} {
		if _, ok := objectTypeFromString(name); !ok {
			t.Errorf("%q must be accepted", name)
		}
	}
	for _, name := range []string{"", "ACTOR", "Actor", "object_type_actor", "OBJECT_TYPE_UNSPECIFIED"} {
		if _, ok := objectTypeFromString(name); ok {
			t.Errorf("%q must be rejected", name)
		}
	}
}

func TestDiscoverRequestEncodesPagingAndHealthFilters(t *testing.T) {
	got, err := encodeDiscoverRequest(DiscoverOptions{
		HealthStatus: "HEALTH_STATUS_HEALTHY", HealthStatuses: []string{"dead"}, PageToken: "tok"})
	if err != nil {
		t.Fatal(err)
	}
	want := []byte{0x48, 0x01, 0x62, 0x03, 't', 'o', 'k', 0x7a, 0x01, 0x03}
	if !bytes.Equal(got, want) {
		t.Fatalf("got %x want %x", got, want)
	}
	// UNKNOWN is 0 and a zero scalar is not sent, so only the packed set can carry it.
	if got, _ = encodeDiscoverRequest(DiscoverOptions{HealthStatus: "unknown"}); !bytes.Equal(got, []byte{0x7a, 0x01, 0x00}) {
		t.Fatalf("unknown health: got %x", got)
	}
	for _, bad := range []string{"HEALTHY", "Healthy", "sick"} {
		if _, err := encodeDiscoverRequest(DiscoverOptions{HealthStatus: bad}); err == nil {
			t.Errorf("health_status %q must be rejected", bad)
		}
		if _, err := encodeDiscoverRequest(DiscoverOptions{HealthStatuses: []string{bad}}); err == nil {
			t.Errorf("health_statuses %q must be rejected", bad)
		}
	}
}

func TestRegistryDecodersRejectMalformedInput(t *testing.T) {
	huge := []byte{0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01}
	cases := map[string][]byte{
		"truncated registration":  {0x12, 0x05, 0x0a, 0x01},
		"unknown wire type":       {0x0f},
		"truncated varint":        {0x18, 0x80},
		"truncated fixed64":       {0x09, 0x01, 0x02},
		"overflowing length":      append([]byte{0x12}, huge...),
		"overflowing skip length": append([]byte{0x2a}, huge...),
	}
	for name, data := range cases {
		if _, err := decodeLookupResponse(data); err == nil {
			t.Errorf("lookup %s: want error", name)
		}
		if _, err := decodeDiscoverResponse(data); err == nil {
			t.Errorf("discover %s: want error", name)
		}
	}
	if _, err := decodeObjectRegistration([]byte{0x0a, 0x09, 'a'}); err == nil {
		t.Error("registration with truncated string must fail")
	}
	if _, err := decodeObjectRegistration([]byte{0x0f}); err == nil {
		t.Error("registration with unknown wire type must fail")
	}
}
