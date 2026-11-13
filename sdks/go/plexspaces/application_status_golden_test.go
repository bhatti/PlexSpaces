// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors

//go:build !wasm

package plexspaces

import (
	"encoding/hex"
	"encoding/json"
	"os"
	"reflect"
	"testing"
)

// statusGoldenMetrics is the language-neutral ApplicationMetrics of a vector; keys it omits keep
// their proto default.
type statusGoldenMetrics struct {
	ActorCounts     map[string]uint64 `json:"actor_counts"`
	SupervisorCount uint64            `json:"supervisor_count"`
	UptimeSeconds   uint64            `json:"uptime_seconds"`
	MessageCount    uint64            `json:"message_count"`
	ErrorCount      uint64            `json:"error_count"`
	CounterMetrics  map[string]uint64 `json:"counter_metrics"`
	LatencyTotalsMs map[string]uint64 `json:"latency_totals_ms"`
	LatencyMaxMs    map[string]uint64 `json:"latency_max_ms"`
	LatencySamples  map[string]uint64 `json:"latency_samples"`
}

type statusGoldenApplication struct {
	ApplicationID string               `json:"application_id"`
	Name          string               `json:"name"`
	TenantID      string               `json:"tenant_id"`
	Version       string               `json:"version"`
	Status        string               `json:"status"`
	Namespace     string               `json:"namespace"`
	Metrics       *statusGoldenMetrics `json:"metrics"`
}

type statusGoldenFields struct {
	Application *statusGoldenApplication `json:"application"`
	Error       string                   `json:"error"`
	NodeID      string                   `json:"node_id"`
	NodeAddress string                   `json:"node_address"`
}

type statusGoldenVector struct {
	Name   string             `json:"name"`
	Hex    string             `json:"hex"`
	Fields statusGoldenFields `json:"fields"`
}

func loadStatusGoldenVectors(t *testing.T) []statusGoldenVector {
	t.Helper()
	raw, err := os.ReadFile("../../testdata/application_status_golden.json")
	if err != nil {
		t.Fatal(err)
	}
	var file struct {
		Vectors []statusGoldenVector `json:"vectors"`
	}
	if err := json.Unmarshal(raw, &file); err != nil {
		t.Fatal(err)
	}
	return file.Vectors
}

func statusGoldenVectorNamed(t *testing.T, name string) statusGoldenVector {
	t.Helper()
	for _, v := range loadStatusGoldenVectors(t) {
		if v.Name == name {
			return v
		}
	}
	t.Fatalf("no golden vector %q", name)
	return statusGoldenVector{}
}

func statusGoldenBytes(t *testing.T, v statusGoldenVector) []byte {
	t.Helper()
	data, err := hex.DecodeString(v.Hex)
	if err != nil {
		t.Fatal(err)
	}
	return data
}

// nonNil returns m, or an empty map for nil: an absent map and an empty map are the same proto value.
func nonNil(m map[string]uint64) map[string]uint64 {
	if m == nil {
		return map[string]uint64{}
	}
	return m
}

func assertStatusMatchesFields(t *testing.T, name string, got ApplicationStatus, want statusGoldenFields) {
	t.Helper()
	if got.Error != want.Error || got.NodeID != want.NodeID || got.NodeAddress != want.NodeAddress {
		t.Errorf("%s: got error=%q node=%q address=%q, want %q %q %q", name,
			got.Error, got.NodeID, got.NodeAddress, want.Error, want.NodeID, want.NodeAddress)
	}
	if want.Application == nil {
		if got.ApplicationID != "" || got.ApplicationName != "" || got.TenantID != "" ||
			got.ApplicationVersion != "" || got.StatusCode != "" || got.Namespace != "" || got.Metrics != nil {
			t.Errorf("%s: no application expected, got %+v", name, got)
		}
		return
	}
	app := want.Application
	status := app.Status
	if status == "" {
		status = "APPLICATION_STATUS_UNSPECIFIED"
	}
	if got.ApplicationID != app.ApplicationID || got.ApplicationName != app.Name ||
		got.TenantID != app.TenantID || got.ApplicationVersion != app.Version ||
		got.StatusCode != status || got.Namespace != app.Namespace {
		t.Errorf("%s: application mismatch: got %+v, want %+v", name, got, *app)
	}
	if (got.Metrics == nil) != (app.Metrics == nil) {
		t.Fatalf("%s: metrics presence: got %v, want %v", name, got.Metrics != nil, app.Metrics != nil)
	}
	if app.Metrics == nil {
		return
	}
	m := *got.Metrics
	if m.SupervisorCount != app.Metrics.SupervisorCount || m.UptimeSeconds != app.Metrics.UptimeSeconds ||
		m.MessageCount != app.Metrics.MessageCount || m.ErrorCount != app.Metrics.ErrorCount {
		t.Errorf("%s: metrics scalars: got %+v, want %+v", name, m, *app.Metrics)
	}
	for field, pair := range map[string][2]map[string]uint64{
		"actor_counts":      {m.ActorCounts, app.Metrics.ActorCounts},
		"counter_metrics":   {m.CounterMetrics, app.Metrics.CounterMetrics},
		"latency_totals_ms": {m.LatencyTotalsMs, app.Metrics.LatencyTotalsMs},
		"latency_max_ms":    {m.LatencyMaxMs, app.Metrics.LatencyMaxMs},
		"latency_samples":   {m.LatencySamples, app.Metrics.LatencySamples},
	} {
		if !reflect.DeepEqual(nonNil(pair[0]), nonNil(pair[1])) {
			t.Errorf("%s: %s: got %v, want %v", name, field, pair[0], pair[1])
		}
	}
}

func TestApplicationStatusGoldenVectorsDecode(t *testing.T) {
	for _, v := range loadStatusGoldenVectors(t) {
		got := parseApplicationStatus(statusGoldenBytes(t, v))
		assertStatusMatchesFields(t, v.Name, got, v.Fields)
	}
}

func TestApplicationStatusCarriesTenantVersionStatusNamespaceAndSupervisorCount(t *testing.T) {
	v := statusGoldenVectorNamed(t, "full_response_with_state")
	got := parseApplicationStatus(statusGoldenBytes(t, v))

	if got.TenantID != "acme" || got.ApplicationVersion != "1.0.0" ||
		got.StatusCode != "APPLICATION_STATUS_RUNNING" || got.Namespace != "app" {
		t.Fatalf("application fields: %+v", got)
	}
	if got.Metrics == nil || got.Metrics.SupervisorCount != 1 || got.Metrics.ActorCounts["worker"] != 2 {
		t.Fatalf("metrics: %+v", got.Metrics)
	}
}

func TestBytesThatPutTheApplicationAtFieldOneDoNotProduceOne(t *testing.T) {
	v := statusGoldenVectorNamed(t, "application_at_field_one_is_not_the_application")
	got := parseApplicationStatus(statusGoldenBytes(t, v))

	if got.ApplicationID != "" || got.ApplicationName != "" || got.StatusCode != "" {
		t.Fatalf("an application was read out of field one: %+v", got)
	}
}

func TestATruncatedFieldKeepsWhatCameBeforeItAndNeverFails(t *testing.T) {
	v := statusGoldenVectorNamed(t, "truncated_field_keeps_the_prefix")
	got := parseApplicationStatus(statusGoldenBytes(t, v))
	if got.Error != "bad" || got.NodeID != "" {
		t.Fatalf("got %+v", got)
	}

	// Every cut of a valid payload decodes without panicking (the parser has no error result).
	full := statusGoldenBytes(t, statusGoldenVectorNamed(t, "full_response_with_state"))
	for cut := 0; cut <= len(full); cut++ {
		_ = parseApplicationStatus(full[:cut])
	}
}
