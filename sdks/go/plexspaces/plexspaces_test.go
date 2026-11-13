// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Unit tests for the PlexSpaces Go SDK.
// Tests cover: Actor interface, BaseActor, Host functions, ActorRouter,
// marshalPayload, error handling, and actor registration.

package plexspaces

import (
	"encoding/json"
	"strings"
	"testing"
)

// ========================================================================
// Test Actor Implementations
// ========================================================================

// CounterActor is a simple actor for testing.
type CounterActor struct {
	BaseActor
	Value int    `json:"value"`
	Name  string `json:"name"`
}

func newCounterActor() *CounterActor {
	a := &CounterActor{Name: "counter"}
	a.SetSelf(a)
	return a
}

func (c *CounterActor) Handle(from, msgType, payloadJSON string) string {
	switch msgType {
	case "increment":
		c.Value++
		data, _ := json.Marshal(map[string]any{"value": c.Value})
		return string(data)
	case "get":
		data, _ := json.Marshal(map[string]any{"value": c.Value})
		return string(data)
	case "echo":
		return payloadJSON
	default:
		return `{"error":"unknown"}`
	}
}

// EchoActor simply echoes messages back.
type EchoActor struct {
	BaseActor
	LastMsg string `json:"last_msg"`
}

func newEchoActor() *EchoActor {
	a := &EchoActor{}
	a.SetSelf(a)
	return a
}

func (e *EchoActor) Init(configJSON string) string {
	e.LastMsg = "initialized"
	return ""
}

func (e *EchoActor) Handle(from, msgType, payloadJSON string) string {
	e.LastMsg = msgType
	return payloadJSON
}

type WorkflowTestActor struct {
	BaseActor
	Status  string   `json:"status"`
	Signals []string `json:"signals"`
}

func newWorkflowTestActor() *WorkflowTestActor {
	a := &WorkflowTestActor{Status: "pending", Signals: []string{}}
	a.SetSelf(a)
	return a
}

func (w *WorkflowTestActor) Handle(from, msgType, payloadJSON string) string {
	return `{"error":"unexpected"}`
}

func (w *WorkflowTestActor) Run(payloadJSON string) string {
	w.Status = "running:o-1"
	return `{"status":"running:o-1"}`
}

func (w *WorkflowTestActor) Signal(name, payloadJSON string) {
	w.Signals = append(w.Signals, "cancel:user")
	w.Status = "cancelled"
}

func (w *WorkflowTestActor) Query(name, payloadJSON string) string {
	return `{"status":"cancelled","signals":["cancel:user"]}`
}

// ========================================================================
// Actor Interface Tests
// ========================================================================

func TestActorInterface(t *testing.T) {
	counter := newCounterActor()

	// Test that CounterActor implements Actor
	var _ Actor = counter

	// Test default Init (from BaseActor)
	result := counter.Init("{}")
	if result != "" {
		t.Errorf("Init should return empty string, got %q", result)
	}
}

func TestBaseActorGetState(t *testing.T) {
	counter := newCounterActor()
	counter.Value = 42
	counter.Name = "test"
	counter.SetRuntimeMetadata("ns//app::actor@node")

	state := counter.GetState()
	var envelope map[string]any
	if err := json.Unmarshal([]byte(state), &envelope); err != nil {
		t.Fatalf("GetState should return valid JSON: %v", err)
	}

	// State envelope wraps actor state under "_state" and metadata under "_meta"
	stateRaw, ok := envelope["_state"]
	if !ok {
		t.Fatal("GetState envelope missing _state key")
	}
	parsed := stateRaw.(map[string]any)
	if parsed["value"].(float64) != 42 {
		t.Errorf("expected value=42, got %v", parsed["value"])
	}
	if parsed["name"].(string) != "test" {
		t.Errorf("expected name=test, got %v", parsed["name"])
	}

	// Verify metadata is included
	meta, ok := envelope["_meta"]
	if !ok {
		t.Fatal("GetState envelope missing _meta key")
	}
	metaMap := meta.(map[string]any)
	if metaMap["actor_id"].(string) != "ns//app::actor@node" {
		t.Errorf("expected actor_id in meta, got %v", metaMap["actor_id"])
	}
}

func TestBaseActorSetState(t *testing.T) {
	counter := newCounterActor()
	// Legacy bare JSON (backward compatible)
	err := counter.SetState(`{"value":99,"name":"restored"}`)
	if err != "" {
		t.Errorf("SetState should return empty string on success, got %q", err)
	}

	if counter.Value != 99 {
		t.Errorf("expected value=99 after SetState, got %d", counter.Value)
	}
	if counter.Name != "restored" {
		t.Errorf("expected name=restored after SetState, got %q", counter.Name)
	}
}

func TestBaseActorStateRoundTrip(t *testing.T) {
	// Verify GetState/SetState round-trip preserves both state AND metadata.
	// This is the re-instantiation path: init() sets metadata once, then
	// every handle() cycle does get_state → re-instantiate → set_state.
	counter := newCounterActor()
	counter.SetRuntimeMetadata("tenant//app::counter@node-1")
	counter.Value = 77
	counter.Name = "roundtrip"

	state := counter.GetState()

	// Simulate re-instantiation: fresh actor, no init() call
	fresh := newCounterActor()
	if errMsg := fresh.SetState(state); errMsg != "" {
		t.Fatalf("SetState failed: %s", errMsg)
	}

	if fresh.Value != 77 {
		t.Errorf("expected value=77, got %d", fresh.Value)
	}
	if fresh.Name != "roundtrip" {
		t.Errorf("expected name=roundtrip, got %q", fresh.Name)
	}
	if fresh.ActorID() != "tenant//app::counter@node-1" {
		t.Errorf("expected metadata preserved, got actor_id=%q", fresh.ActorID())
	}
	if fresh.ApplicationID() != "counter" {
		t.Errorf("expected application_id=counter, got %q", fresh.ApplicationID())
	}
}

func TestBaseActorSetStateInvalidJSON(t *testing.T) {
	counter := newCounterActor()
	result := counter.SetState("not json")
	if !strings.HasPrefix(result, "ERROR:") {
		t.Errorf("SetState with invalid JSON should return ERROR:, got %q", result)
	}
}

func TestBaseActorGetStateWithoutSelf(t *testing.T) {
	// BaseActor without SetSelf should return "{}"
	actor := &BaseActor{}
	state := actor.GetState()
	if state != "{}" {
		t.Errorf("GetState without self should return {}, got %q", state)
	}
}

func TestBaseActorRuntimeMetadata(t *testing.T) {
	actor := &BaseActor{}
	actor.SetRuntimeMetadata("01KM1SX3YM67ZK3PCRGTSNRAYZ//worker::parameter-server-go@test-node-8093")

	if got := actor.ActorID(); got != "01KM1SX3YM67ZK3PCRGTSNRAYZ//worker::parameter-server-go@test-node-8093" {
		t.Fatalf("ActorID() = %q", got)
	}
	if got := actor.ApplicationID(); got != "parameter-server-go" {
		t.Fatalf("ApplicationID() = %q, want parameter-server-go", got)
	}
}

func TestHandle(t *testing.T) {
	counter := newCounterActor()

	result := counter.Handle("sender", "increment", "{}")
	var parsed map[string]any
	json.Unmarshal([]byte(result), &parsed)
	if parsed["value"].(float64) != 1 {
		t.Errorf("expected value=1 after increment, got %v", parsed["value"])
	}

	result = counter.Handle("sender", "increment", "{}")
	json.Unmarshal([]byte(result), &parsed)
	if parsed["value"].(float64) != 2 {
		t.Errorf("expected value=2 after second increment, got %v", parsed["value"])
	}

	result = counter.Handle("sender", "get", "{}")
	json.Unmarshal([]byte(result), &parsed)
	if parsed["value"].(float64) != 2 {
		t.Errorf("expected value=2 on get, got %v", parsed["value"])
	}
}

// ========================================================================
// Actor Registration Tests
// ========================================================================

func TestRegisterAndGetActor(t *testing.T) {
	ResetStubs()

	counter := newCounterActor()
	Register(counter)

	got := GetRegisteredActor()
	if got != counter {
		t.Error("GetRegisteredActor should return the registered actor")
	}

	// Clean up
	registeredActor = nil
}

func TestGetRegisteredActorNil(t *testing.T) {
	registeredActor = nil
	got := GetRegisteredActor()
	if got != nil {
		t.Error("GetRegisteredActor should return nil when nothing is registered")
	}
}

func TestActorDefinitionHelpers(t *testing.T) {
	definition := WorkflowActorDefinition(func() Actor {
		return newCounterActor()
	}, "virtual_actor", "durability")

	if definition.BehaviorType != BehaviorWorkflowActor {
		t.Fatalf("BehaviorType = %q", definition.BehaviorType)
	}
	if len(definition.Facets) != 2 || definition.Facets[0] != "virtual_actor" || definition.Facets[1] != "durability" {
		t.Fatalf("Facets = %#v", definition.Facets)
	}
	if definition.Factory == nil {
		t.Fatal("Factory should be set")
	}
}

func TestActorRouterRouteDefinition(t *testing.T) {
	router := NewActorRouter()
	definition := GenServerActor(func() Actor { return newCounterActor() }, "virtual_actor")
	router.RouteDefinition("counter", definition)

	got, ok := router.Definition("counter")
	if !ok {
		t.Fatal("Definition should be registered")
	}
	if got.BehaviorType != BehaviorGenServer {
		t.Fatalf("BehaviorType = %q", got.BehaviorType)
	}
	if len(got.Facets) != 1 || got.Facets[0] != "virtual_actor" {
		t.Fatalf("Facets = %#v", got.Facets)
	}
}

// ========================================================================
// marshalPayload Tests
// ========================================================================

func TestMarshalPayloadNil(t *testing.T) {
	result := marshalPayload(nil)
	if result != "{}" {
		t.Errorf("marshalPayload(nil) should return {}, got %q", result)
	}
}

func TestMarshalPayloadString(t *testing.T) {
	result := marshalPayload(`{"key":"value"}`)
	if result != `{"key":"value"}` {
		t.Errorf("marshalPayload(string) should pass through, got %q", result)
	}
}

func TestMarshalPayloadMap(t *testing.T) {
	result := marshalPayload(map[string]any{"count": 42})
	var parsed map[string]any
	if err := json.Unmarshal([]byte(result), &parsed); err != nil {
		t.Fatalf("marshalPayload should return valid JSON: %v", err)
	}
	if parsed["count"].(float64) != 42 {
		t.Errorf("expected count=42, got %v", parsed["count"])
	}
}

func TestMarshalPayloadStruct(t *testing.T) {
	type payload struct {
		Name  string `json:"name"`
		Value int    `json:"value"`
	}
	result := marshalPayload(payload{Name: "test", Value: 10})
	if !strings.Contains(result, `"name":"test"`) {
		t.Errorf("expected name:test in result, got %q", result)
	}
}

func TestMarshalPayloadUnmarshalableReturnsError(t *testing.T) {
	// Channels cannot be JSON-marshaled
	result := marshalPayload(make(chan int))
	if !strings.Contains(result, "error") {
		t.Errorf("marshalPayload of chan should return error JSON, got %q", result)
	}
}

// ========================================================================
// Error Handling Tests
// ========================================================================

func TestIsHostError(t *testing.T) {
	tests := []struct {
		input    string
		expected bool
	}{
		{"ERROR: something went wrong", true},
		{"ERROR:", true},
		{"ERROR:timeout", true},
		{"", false},
		{"success", false},
		{"ERRORS are not errors", false},
	}

	for _, tt := range tests {
		got := isHostError(tt.input)
		if got != tt.expected {
			t.Errorf("isHostError(%q) = %v, want %v", tt.input, got, tt.expected)
		}
	}
}

func TestHostCreateShardGroup(t *testing.T) {
	ResetStubs()
	host := NewHost()
	out, err := host.CreateShardGroup(CreateShardGroupRequest{
		GroupID:    "group-a",
		ActorType:  "worker",
		ShardCount: 1,
	})
	if err != nil {
		t.Fatalf("CreateShardGroup returned error: %v", err)
	}
	if out.GroupID != "mock-group" {
		t.Fatalf("expected mock-group, got %v", out.GroupID)
	}
}

func TestHostApplicationGetStatus(t *testing.T) {
	ResetStubs()
	host := NewHost()
	out, err := host.ApplicationGetStatus("app-a", "node-a")
	if err != nil {
		t.Fatalf("ApplicationGetStatus returned error: %v", err)
	}
	if out.NodeID != "node-a" {
		t.Fatalf("expected node-a, got %v", out.NodeID)
	}
}

func TestHostApplicationMetricsAdd(t *testing.T) {
	ResetStubs()
	h := NewHost()
	out, err := h.ApplicationMetricsAdd("app-a", map[string]any{
		"message_count": float64(7),
		"counter_metrics": map[string]any{
			"tuple_operations": float64(42),
		},
	})
	if err != nil {
		t.Fatalf("ApplicationMetricsAdd returned error: %v", err)
	}
	if out.MessageCount != 7 {
		t.Fatalf("expected message_count 7, got %v", out.MessageCount)
	}
}

func TestHostApplicationGetMetrics(t *testing.T) {
	ResetStubs()
	h := NewHost()
	out, err := h.ApplicationGetMetrics("app-a", "node-a")
	if err != nil {
		t.Fatalf("ApplicationGetMetrics returned error: %v", err)
	}
	if out.MessageCount != 0 {
		t.Fatalf("expected message_count 0, got %v", out.MessageCount)
	}
}

func TestCheckError(t *testing.T) {
	err := checkError("")
	if err != nil {
		t.Error("checkError('') should return nil")
	}

	err = checkError("success")
	if err != nil {
		t.Error("checkError('success') should return nil")
	}

	err = checkError("ERROR: timeout")
	if err == nil {
		t.Error("checkError('ERROR: timeout') should return error")
	}
	if err.Error() != "ERROR: timeout" {
		t.Errorf("expected 'ERROR: timeout', got %q", err.Error())
	}
}

func TestHostError(t *testing.T) {
	err := &HostError{Message: "ERROR: test"}
	if err.Error() != "ERROR: test" {
		t.Errorf("HostError.Error() should return message, got %q", err.Error())
	}
}

// ========================================================================
// Host Function Tests (using stubs)
// ========================================================================

func TestHostSend(t *testing.T) {
	ResetStubs()
	h := NewHost()
	h.Send("target-actor", "ping", map[string]any{"data": "hello"})

	msgs := GetStubSentMessages()
	if len(msgs) != 1 {
		t.Fatalf("expected 1 sent message, got %d", len(msgs))
	}
	if msgs[0].To != "target-actor" {
		t.Errorf("expected to=target-actor, got %q", msgs[0].To)
	}
	if msgs[0].MsgType != "ping" {
		t.Errorf("expected msgType=ping, got %q", msgs[0].MsgType)
	}
}

func TestHostAsk(t *testing.T) {
	h := NewHost()
	result, err := h.Ask("target", "query", nil, 5000)
	if err != nil {
		t.Fatalf("Ask should not return error: %v", err)
	}
	if result == nil {
		t.Error("Ask should return non-nil result")
	}
}

func TestHostSelfID(t *testing.T) {
	ResetStubs()
	SetStubSelfID("my-actor:ns@node")
	h := NewHost()
	id := h.SelfID()
	if id != "my-actor:ns@node" {
		t.Errorf("expected my-actor:ns@node, got %q", id)
	}
}

func TestHostSpawn(t *testing.T) {
	h := NewHost()
	id, err := h.Spawn("counter-module", "counter-1", "", nil)
	if err != nil {
		t.Fatalf("Spawn should not return error: %v", err)
	}
	if id != "counter-1" {
		t.Errorf("expected counter-1, got %q", id)
	}
}

func TestHostSpawnAutoID(t *testing.T) {
	h := NewHost()
	id, err := h.Spawn("counter-module", "", "", nil)
	if err != nil {
		t.Fatalf("Spawn should not return error: %v", err)
	}
	if !strings.Contains(id, "counter-module") {
		t.Errorf("auto-generated ID should contain module name, got %q", id)
	}
}

func TestHostLog(t *testing.T) {
	ResetStubs()
	h := NewHost()
	h.Info("test info message")
	h.Debug("test debug message")
	h.Warn("test warn")
	h.Error("test error")

	logs := GetStubLogs()
	if len(logs) != 4 {
		t.Fatalf("expected 4 log messages, got %d", len(logs))
	}
	if logs[0].Level != "info" || logs[0].Message != "test info message" {
		t.Errorf("expected info/test info message, got %s/%s", logs[0].Level, logs[0].Message)
	}
}

func TestHostNowMs(t *testing.T) {
	ResetStubs()
	h := NewHost()
	now := h.NowMs()
	if now == 0 {
		t.Error("NowMs should return non-zero timestamp")
	}

	SetStubNowMs(12345)
	now = h.NowMs()
	if now != 12345 {
		t.Errorf("expected 12345, got %d", now)
	}
}

func TestHostKV(t *testing.T) {
	ResetStubs()
	h := NewHost()

	if err := h.KV().Put("key1", "value1"); err != nil {
		t.Fatalf("KV().Put() error = %v", err)
	}
	got, err := h.KV().Get("key1")
	if err != nil {
		t.Fatalf("KV().Get() error = %v", err)
	}
	if got != "value1" {
		t.Errorf("expected value1, got %q", got)
	}

	if err := h.KV().Delete("key1"); err != nil {
		t.Fatalf("KV().Delete() error = %v", err)
	}
	got, err = h.KV().Get("key1")
	if err != nil {
		t.Fatalf("KV().Get() error = %v", err)
	}
	if got != "" {
		t.Errorf("expected empty after delete, got %q", got)
	}
}

func TestHostPGMembers(t *testing.T) {
	ResetStubs()
	h := NewHost()
	if err := h.PG().Join("workers"); err != nil {
		t.Fatalf("PG.Join should not return error: %v", err)
	}
	members, err := h.PG().Members("workers")
	if err != nil {
		t.Fatalf("PG.Members should not return error: %v", err)
	}
	if len(members) != 1 {
		t.Errorf("expected 1 member, got %d", len(members))
	}
}

func TestHostMonitor(t *testing.T) {
	h := NewHost()
	ref, err := h.Monitor("target-actor")
	if err != nil {
		t.Fatalf("Monitor should not return error: %v", err)
	}
	if ref == "" {
		t.Error("Monitor should return non-empty reference")
	}
}

func TestHostSendAfter(t *testing.T) {
	h := NewHost()
	timerID, err := h.Actor().SendAfter(1000, "tick", nil)
	if err != nil {
		t.Fatalf("SendAfter() error = %v", err)
	}
	if timerID == "" {
		t.Error("SendAfter should return non-empty timer ID")
	}
}

// ========================================================================
// ActorRouter Tests
// ========================================================================

func TestActorRouterDispatchByActorType(t *testing.T) {
	router := NewActorRouter()
	counterCreated := false
	echoCreated := false
	router.Route("Counter", func() Actor { counterCreated = true; return newCounterActor() })
	router.Route("Echo", func() Actor { echoCreated = true; return newEchoActor() })

	result := router.Init(`{"actor_id":"c1//Counter::ns@node","actor_type":"Counter","args":{}}`)
	if result != "" {
		t.Errorf("router Init should return empty on success, got %q", result)
	}
	if !counterCreated {
		t.Fatal("actor_type='Counter' should select Counter factory")
	}
	if echoCreated {
		t.Fatal("Echo factory should not be called")
	}
}

func TestActorRouterActorTypeWinsOverRole(t *testing.T) {
	router := NewActorRouter()
	counterCreated := false
	router.Route("Counter", func() Actor { counterCreated = true; return newCounterActor() })
	router.Route("some_role", func() Actor { return newEchoActor() })

	// actor_type present and registered — role is not consulted
	result := router.Init(`{"actor_type":"Counter","role":"some_role"}`)
	if result != "" {
		t.Fatalf("expected success, got %q", result)
	}
	if !counterCreated {
		t.Fatal("actor_type should win over role")
	}
}

func TestActorRouterRoleFallbackForSameClassDispatch(t *testing.T) {
	// Same actor type, multiple role names — canonical same-class multi-instance case
	ephemeralCreated := false
	router := NewActorRouter()
	router.Route("AbstractionsActor", func() Actor { return newCounterActor() })
	router.Route("ephemeral", func() Actor { ephemeralCreated = true; return newCounterActor() })

	// actor_type matches directly
	result := router.Init(`{"actor_type":"AbstractionsActor","role":"ephemeral"}`)
	if result != "" {
		t.Fatalf("expected success, got %q", result)
	}
	// role-only dispatch
	router2 := NewActorRouter()
	router2.Route("ephemeral", func() Actor { ephemeralCreated = true; return newCounterActor() })
	result2 := router2.Init(`{"role":"ephemeral"}`)
	if result2 != "" {
		t.Fatalf("role-only dispatch should succeed, got %q", result2)
	}
	if !ephemeralCreated {
		t.Fatal("role 'ephemeral' should select its factory")
	}
}

func TestActorRouterNoMatch(t *testing.T) {
	router := NewActorRouter()
	router.Route("Counter", func() Actor { return newCounterActor() })

	result := router.Init(`{"actor_type":"Unknown","role":"also_unknown"}`)
	if !strings.HasPrefix(result, "ERROR:") {
		t.Errorf("expected ERROR for unknown actor_type, got %q", result)
	}
}

func TestActorRouterEmptyActorTypeAndRoleErrors(t *testing.T) {
	router := NewActorRouter()
	router.Route("Counter", func() Actor { return newCounterActor() })

	result := router.Init(`{"actor_id":"c1//Counter::ns@node"}`)
	if !strings.HasPrefix(result, "ERROR:") {
		t.Errorf("expected ERROR when actor_type and role absent, got %q", result)
	}
}

func TestActorRouterHandleDelegates(t *testing.T) {
	router := NewActorRouter()
	router.Route("Counter", func() Actor { return newCounterActor() })
	router.Init(`{"actor_type":"Counter","actor_id":"c1//Counter::ns@node"}`)

	result := router.Handle("sender", "increment", "{}")
	var parsed map[string]any
	json.Unmarshal([]byte(result), &parsed)
	if parsed["value"].(float64) != 1 {
		t.Errorf("expected value=1, got %v", parsed["value"])
	}
}

func TestActorRouterHandleWithoutInit(t *testing.T) {
	router := NewActorRouter()
	result := router.Handle("sender", "test", "{}")
	if !strings.Contains(result, "no active actor") {
		t.Errorf("expected no active actor error, got %q", result)
	}
}

func TestActorRouterGetStateDelegates(t *testing.T) {
	router := NewActorRouter()
	router.Route("Counter", func() Actor { return newCounterActor() })
	router.Init(`{"actor_type":"Counter","actor_id":"c1//Counter::ns@node"}`)

	router.Handle("sender", "increment", "{}")

	state := router.GetState()
	var envelope map[string]any
	json.Unmarshal([]byte(state), &envelope)
	if envelope["_factory_key"].(string) != "Counter" {
		t.Errorf("expected factory_key=Counter, got %v", envelope["_factory_key"])
	}
	// Actor state is nested under _actor_state (which itself is the BaseActor envelope)
	actorStateRaw := envelope["_actor_state"].(map[string]any)
	// The actor's GetState returns its own envelope with _meta and _state
	innerState := actorStateRaw["_state"].(map[string]any)
	if innerState["value"].(float64) != 1 {
		t.Errorf("expected value=1 in state, got %v", innerState["value"])
	}
}

func TestActorRouterSetStateDelegates(t *testing.T) {
	router := NewActorRouter()
	router.Route("Counter", func() Actor { return newCounterActor() })
	router.Init(`{"actor_type":"Counter","actor_id":"c1//Counter::ns@node"}`)

	// Use router envelope format for SetState
	result := router.SetState(`{"_factory_key":"Counter","_actor_id":"c1//Counter::ns@node","_actor_state":{"_meta":{"actor_id":"c1//Counter::ns@node","application_id":""},"_state":{"value":99,"name":"restored"}}}`)
	if result != "" {
		t.Errorf("SetState should return empty on success, got %q", result)
	}

	state := router.GetState()
	if !strings.Contains(state, `"value":99`) {
		t.Errorf("expected value=99 in state, got %q", state)
	}
}

func TestActorRouterRestoreWithoutInit(t *testing.T) {
	// Simulates WASM re-instantiation: fresh router, NO init() call, only set_state.
	// The router envelope's _factory_key identifies which factory to use.
	router := NewActorRouter()
	router.Route("Counter", func() Actor { return newCounterActor() })

	// Router state envelope as produced by GetState after init+handle
	stateJSON := `{"_factory_key":"Counter","_actor_id":"ns//Counter::app@node","_actor_state":{"_meta":{"actor_id":"ns//Counter::app@node","application_id":"Counter"},"_state":{"value":55,"name":"restored-no-init"}}}`

	result := router.SetState(stateJSON)
	if result != "" {
		t.Fatalf("SetState (restore without init) should succeed, got %q", result)
	}

	// Actor should be active and handle messages
	reply := router.Handle("test", "increment", "{}")
	if !strings.Contains(reply, `"value":56`) {
		t.Errorf("expected value=56 after increment, got %q", reply)
	}

	// Factory key and actor_id should be preserved in GetState
	state := router.GetState()
	if !strings.Contains(state, `"_factory_key":"Counter"`) {
		t.Errorf("expected factory_key in state, got %q", state)
	}
}

func TestActorRouterWorkflowDelegates(t *testing.T) {
	router := NewActorRouter()
	router.Route("WorkflowActor", func() Actor { return newWorkflowTestActor() })
	result := router.Init(`{"actor_type":"WorkflowActor","actor_id":"w1//WorkflowActor::ns@node"}`)
	if result != "" {
		t.Fatalf("Init() = %q", result)
	}

	runResult := router.Run(`{"order_id":"o-1"}`)
	if runResult != `{"status":"running:o-1"}` {
		t.Fatalf("Run() = %q", runResult)
	}

	router.Signal("cancel", `{"reason":"user"}`)
	queryResult := router.Query("status", `{}`)
	if queryResult != `{"status":"cancelled","signals":["cancel:user"]}` {
		t.Fatalf("Query() = %q", queryResult)
	}
}

func TestActorRouterWorkflowWithoutWorkflowBehavior(t *testing.T) {
	router := NewActorRouter()
	router.Route("Counter", func() Actor { return newCounterActor() })
	result := router.Init(`{"actor_type":"Counter","actor_id":"c1//Counter::ns@node"}`)
	if result != "" {
		t.Fatalf("Init() = %q", result)
	}

	if got := router.Run(`{}`); !strings.Contains(got, "does not implement workflow behavior") {
		t.Fatalf("Run() = %q", got)
	}
	if got := router.Query("status", `{}`); !strings.Contains(got, "does not implement workflow behavior") {
		t.Fatalf("Query() = %q", got)
	}
}

func TestActorRouterInvalidConfigJSON(t *testing.T) {
	router := NewActorRouter()
	router.Route("counter", func() Actor { return newCounterActor() })

	result := router.Init("not json")
	if !strings.HasPrefix(result, "ERROR:") {
		t.Errorf("expected ERROR for invalid JSON, got %q", result)
	}
}

// ========================================================================
// initConfig Tests
// ========================================================================

func TestInitConfigParsing(t *testing.T) {
	var config initConfig
	err := json.Unmarshal([]byte(`{"actor_id":"test:ns@node","actor_type":"shared_wasm","role":"counter","args":{"key":"value"}}`), &config)
	if err != nil {
		t.Fatalf("failed to parse config: %v", err)
	}
	if config.ActorID != "test:ns@node" {
		t.Errorf("expected test:ns@node, got %q", config.ActorID)
	}
	if config.ActorType != "shared_wasm" {
		t.Errorf("expected shared_wasm, got %q", config.ActorType)
	}
	if config.Role != "counter" {
		t.Errorf("expected counter role, got %q", config.Role)
	}
	if config.Args == nil {
		t.Error("Args should not be nil")
	}
}

func TestInitConfigWithoutArgs(t *testing.T) {
	var config initConfig
	err := json.Unmarshal([]byte(`{"actor_id":"test:ns@node"}`), &config)
	if err != nil {
		t.Fatalf("failed to parse config: %v", err)
	}
	if config.ActorID != "test:ns@node" {
		t.Errorf("expected test:ns@node, got %q", config.ActorID)
	}
}

// ========================================================================
// State Round-Trip Tests
// ========================================================================

func TestStateRoundTrip(t *testing.T) {
	original := newCounterActor()
	original.Value = 42
	original.Name = "round-trip"

	state := original.GetState()

	restored := newCounterActor()
	result := restored.SetState(state)
	if result != "" {
		t.Fatalf("SetState failed: %s", result)
	}

	if restored.Value != 42 || restored.Name != "round-trip" {
		t.Errorf("state round-trip failed: value=%d, name=%q", restored.Value, restored.Name)
	}
}

// ========================================================================
// Additional Host Function Coverage Tests
// ========================================================================

func TestHostStop(t *testing.T) {
	h := NewHost()
	err := h.Stop("some-actor")
	if err != nil {
		t.Errorf("Stop should not return error: %v", err)
	}
}

func TestHostLink(t *testing.T) {
	h := NewHost()
	err := h.Link("other-actor")
	if err != nil {
		t.Errorf("Link should not return error: %v", err)
	}
}

func TestHostUnlink(t *testing.T) {
	h := NewHost()
	err := h.Unlink("other-actor")
	if err != nil {
		t.Errorf("Unlink should not return error: %v", err)
	}
}

func TestHostDemonitor(t *testing.T) {
	h := NewHost()
	err := h.Demonitor("monitor-ref")
	if err != nil {
		t.Errorf("Demonitor should not return error: %v", err)
	}
}

func TestHostTupleSpace(t *testing.T) {
	ResetStubs()
	h := NewHost()
	result := h.TSWrite(`["task","worker-1",123]`)
	if isHostError(result) {
		t.Errorf("TSWrite should succeed, got %q", result)
	}
	result = h.TSRead(`["task","*",null]`)
	if result != `["task","worker-1",123]` {
		t.Errorf("TSRead should return stored tuple, got %q", result)
	}
	result = h.TSTake(`["task","*",null]`)
	if result != `["task","worker-1",123]` {
		t.Errorf("TSTake should return stored tuple, got %q", result)
	}
	result = h.TSReadAll(`["task","*",null]`)
	if result != "[]" {
		t.Errorf("TSReadAll should return [], got %q", result)
	}
}

func TestHostTupleSpaceHelper(t *testing.T) {
	ResetStubs()
	h := NewHost()
	ts := h.TS()
	if ts == nil {
		t.Fatal("TS() should return non-nil")
	}
	// Write: list-in (stub returns success)
	errStr := ts.Write([]any{"job", "j1", "task", "t0", 1})
	if isHostError(errStr) {
		t.Errorf("TS().Write should succeed, got %q", errStr)
	}
	// Take should return the stored tuple
	tuple, ok := ts.Take([]any{"job", "j1", "task", nil, nil})
	if !ok || len(tuple) != 5 {
		t.Errorf("TS().Take should return stored tuple, got (%v, %v)", tuple, ok)
	}
	// ReadAll: tuple was taken, so the collection is empty
	all := ts.ReadAll([]any{"job", nil, nil, nil, nil})
	if all == nil || len(all) != 0 {
		t.Errorf("TS().ReadAll should return empty slice, got %v", all)
	}
}

func TestHostLocks(t *testing.T) {
	h := NewHost()
	result, err := h.Locks().Acquire("holder", "lock-1", 30, 5000)
	if err != nil {
		t.Errorf("Acquire should succeed, got error %v", err)
	}
	if !strings.Contains(string(result), "lock_key") {
		t.Errorf("Acquire should return lock details, got %q", string(result))
	}

	if err := h.Locks().Release("test-lock", "holder", "v1"); err != nil {
		t.Errorf("Release should succeed, got error %v", err)
	}

	renewResult, err := h.Locks().Renew("test-lock", "holder", "v1", 30)
	if err != nil {
		t.Errorf("Renew should succeed, got error %v", err)
	}
	_ = renewResult
}

func TestHostBlobs(t *testing.T) {
	ResetStubs()
	h := NewHost()
	_, err := h.Blob().Upload("blob-1", []byte("aGVsbG8="), "text/plain")
	if err != nil {
		t.Errorf("Blob().Upload should succeed, got error %v", err)
	}

	_, _ = h.Blob().Download("blob-1")
	_ = h.Blob().Delete("blob-1")

	list, err := h.Blob().List("blob")
	if err != nil {
		t.Errorf("Blob().List error: %v", err)
	}
	if len(list) != 0 {
		t.Errorf("Blob().List stub should return empty slice after delete, got %v", list)
	}
}

func TestHostPGJoinLeave(t *testing.T) {
	h := NewHost()
	pg := h.PG()

	if err := pg.Join("workers"); err != nil {
		t.Errorf("PG.Join should not return error: %v", err)
	}
	if err := pg.Leave("workers"); err != nil {
		t.Errorf("PG.Leave should not return error: %v", err)
	}
}

func TestHostPGBroadcast(t *testing.T) {
	h := NewHost()
	err := h.PG().Broadcast("workers", "status", map[string]any{"active": true})
	if err != nil {
		t.Errorf("PG.Broadcast should not return error: %v", err)
	}
}

func TestHostKVList(t *testing.T) {
	ResetStubs()
	h := NewHost()
	_ = h.KV().Put("user:1", "alice")
	_ = h.KV().Put("user:2", "bob")
	_ = h.KV().Put("order:1", "item")

	keys, err := h.KV().List("user:")
	if err != nil {
		t.Fatalf("KV().List() error = %v", err)
	}
	if len(keys) != 2 {
		t.Errorf("expected 2 keys with prefix 'user:', got %d", len(keys))
	}
}

func TestHostSendWithNilPayload(t *testing.T) {
	ResetStubs()
	h := NewHost()
	h.Send("target", "ping", nil)

	msgs := GetStubSentMessages()
	if len(msgs) != 1 {
		t.Fatalf("expected 1 message, got %d", len(msgs))
	}
	if msgs[0].Payload != "{}" {
		t.Errorf("nil payload should be sent as {}, got %q", msgs[0].Payload)
	}
}

func TestHostSendWithStringPayload(t *testing.T) {
	ResetStubs()
	h := NewHost()
	h.Send("target", "data", `{"custom":"json"}`)

	msgs := GetStubSentMessages()
	if msgs[0].Payload != `{"custom":"json"}` {
		t.Errorf("string payload should pass through, got %q", msgs[0].Payload)
	}
}

// ========================================================================
// Router Edge Cases
// ========================================================================

func TestActorRouterGetStateWithoutInit(t *testing.T) {
	router := NewActorRouter()
	state := router.GetState()
	if state != "{}" {
		t.Errorf("GetState without init should return {}, got %q", state)
	}
}

func TestActorRouterSetStateWithoutInit(t *testing.T) {
	router := NewActorRouter()
	result := router.SetState(`{"value":1}`)
	if !strings.HasPrefix(result, "ERROR:") {
		t.Errorf("SetState without init should return ERROR, got %q", result)
	}
}

func TestActorRouterInitWithEmptyActorTypeAndRole(t *testing.T) {
	router := NewActorRouter()
	router.Route("Counter", func() Actor { return newCounterActor() })

	// No actor_type, no role — must error
	result := router.Init(`{"actor_id":"c1//Counter::ns@node"}`)
	if !strings.HasPrefix(result, "ERROR:") {
		t.Errorf("expected ERROR when actor_type and role absent, got %q", result)
	}
}

func TestNormalizeRoleActorID(t *testing.T) {
	tests := []struct {
		name  string
		input string
		want  string
	}{
		{
			name:  "bare",
			input: "worker",
			want:  "worker",
		},
		{
			name:  "child style",
			input: "worker-0:parameter-server-go@test-node-8093",
			want:  "worker-0",
		},
		{
			name:  "canonical",
			input: "01KM1SX3YM67ZK3PCRGTSNRAYZ//leader::parameter-server-go@test-node-8091",
			want:  "leader",
		},
		{
			name:  "canonical prefix",
			input: "01KM1SX3YM67ZK3PCRGTSNRAYZ//worker-3::parameter-server-go@test-node-8093",
			want:  "worker-3",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if got := normalizeRoleActorID(tt.input); got != tt.want {
				t.Fatalf("normalizeRoleActorID(%q) = %q, want %q", tt.input, got, tt.want)
			}
		})
	}
}

// ========================================================================
// Collective / Parallel Host Operation Tests
// ========================================================================

func TestHostBroadcastShardGroup(t *testing.T) {
	ResetStubs()
	h := NewHost()
	out, err := h.BroadcastShardGroup(BroadcastShardGroupRequest{
		GroupID: "workers",
		Message: map[string]any{"op": "reset"},
		MinAcks: 1,
	})
	if err != nil {
		t.Fatalf("BroadcastShardGroup returned error: %v", err)
	}
	stats, ok := out["stats"].(map[string]any)
	if !ok {
		t.Fatal("expected stats in response")
	}
	if _, exists := stats["shards_queried"]; !exists {
		t.Error("expected shards_queried in stats")
	}
}

func TestHostReduceShardGroup(t *testing.T) {
	ResetStubs()
	h := NewHost()
	out, err := h.ReduceShardGroup(ReduceShardGroupRequest{
		GroupID:      "workers",
		MapFunction:  map[string]any{"action": "get_count"},
		Reduction:    ReductionSum,
		MinResponses: 1,
	})
	if err != nil {
		t.Fatalf("ReduceShardGroup returned error: %v", err)
	}
	if _, exists := out["stats"]; !exists {
		t.Error("expected stats in response")
	}
	if _, exists := out["shard_responses"]; !exists {
		t.Error("expected shard_responses in response")
	}
}

func TestHostAllReduceShardGroup(t *testing.T) {
	ResetStubs()
	h := NewHost()
	out, err := h.AllReduceShardGroup(ReduceShardGroupRequest{
		GroupID:      "workers",
		MapFunction:  map[string]any{"action": "sum"},
		Reduction:    ReductionSum,
		MinResponses: 1,
	})
	if err != nil {
		t.Fatalf("AllReduceShardGroup returned error: %v", err)
	}
	if _, exists := out["stats"]; !exists {
		t.Error("expected stats in response")
	}
}

func TestHostBarrierShardGroup(t *testing.T) {
	ResetStubs()
	h := NewHost()
	out, err := h.BarrierShardGroup(BarrierShardGroupRequest{
		GroupID:   "workers",
		BarrierID: "round-1",
		Round:     1,
		MinAcks:   1,
	})
	if err != nil {
		t.Fatalf("BarrierShardGroup returned error: %v", err)
	}
	if _, exists := out["stats"]; !exists {
		t.Error("expected stats in response")
	}
	if round, _ := out["round"].(float64); round != 1 {
		t.Errorf("round: got %v, want 1", out["round"])
	}
	if _, exists := out["arrived_shards"]; !exists {
		t.Error("expected arrived_shards in response")
	}
	if missing, ok := out["missing_shard_ids"].([]any); !ok || len(missing) != 0 {
		t.Errorf("missing_shard_ids: got %v, want empty list", out["missing_shard_ids"])
	}
}

func TestHostSpawnActors(t *testing.T) {
	ResetStubs()
	h := NewHost()
	out, err := h.SpawnActors(map[string]any{
		"requests": []any{
			map[string]any{"actor_type": "counter", "actor_id": "c-0"},
			map[string]any{"actor_type": "counter", "actor_id": "c-1"},
		},
	})
	if err != nil {
		t.Fatalf("SpawnActors returned error: %v", err)
	}
	results, ok := out["results"].([]any)
	if !ok {
		t.Fatal("expected results array in response")
	}
	if len(results) != 2 {
		t.Fatalf("expected 2 results, got %d", len(results))
	}
	for i, r := range results {
		result := r.(map[string]any)
		if result["success"] != true {
			t.Errorf("result[%d] should be success", i)
		}
	}
}

func TestHostSpawnActorsEmpty(t *testing.T) {
	ResetStubs()
	h := NewHost()
	out, err := h.SpawnActors(map[string]any{
		"requests": []any{},
	})
	if err != nil {
		t.Fatalf("SpawnActors returned error: %v", err)
	}
	results, ok := out["results"].([]any)
	if !ok {
		t.Fatal("expected results array in response")
	}
	if len(results) != 0 {
		t.Fatalf("expected 0 results for empty request, got %d", len(results))
	}
}

func TestHostSpawnActorsWithInstancesCount(t *testing.T) {
	ResetStubs()
	h := NewHost()
	out, err := h.SpawnActors(map[string]any{
		"requests": []any{
			map[string]any{
				"actor_type":      "worker",
				"actor_id":        "w",
				"instances_count": 3,
			},
		},
	})
	if err != nil {
		t.Fatalf("SpawnActors returned error: %v", err)
	}
	if _, exists := out["results"]; !exists {
		t.Error("expected results in response")
	}
}

func TestHostBulkUpdateShardGroup(t *testing.T) {
	ResetStubs()
	h := NewHost()
	out, err := h.BulkUpdateShardGroup(BulkUpdateShardGroupRequest{
		GroupID: "workers",
		Updates: map[string]map[string]any{"key1": {"payload": "data"}},
	})
	if err != nil {
		t.Fatalf("BulkUpdateShardGroup returned error: %v", err)
	}
	if _, exists := out["updates_sent"]; !exists {
		t.Error("expected updates_sent in response")
	}
}

func TestHostMapShardGroup(t *testing.T) {
	ResetStubs()
	h := NewHost()
	out, err := h.MapShardGroup(MapShardGroupRequest{
		GroupID:     "workers",
		MapFunction: map[string]any{"action": "status"},
	})
	if err != nil {
		t.Fatalf("MapShardGroup returned error: %v", err)
	}
	if _, exists := out["results"]; !exists {
		t.Error("expected results in response")
	}
}

func TestHostScatterGather(t *testing.T) {
	ResetStubs()
	h := NewHost()
	out, err := h.ScatterGather(ScatterGatherRequest{
		GroupID: "workers",
		Query:   map[string]any{"action": "get_all"},
	})
	if err != nil {
		t.Fatalf("ScatterGather returned error: %v", err)
	}
	if out.Stats == nil {
		t.Error("expected non-nil stats in response")
	}
	if out.ShardResponses == nil {
		t.Error("expected non-nil shard_responses in response")
	}
}

func TestHostHTTPFetch(t *testing.T) {
	h := NewHost()
	resp, err := h.HTTPFetch("test-link", "GET", "/v1/items", nil, nil)
	if err != nil {
		t.Fatalf("HTTPFetch failed: %v", err)
	}
	status, ok := resp["status"].(float64)
	if !ok || int(status) != 200 {
		t.Errorf("expected status 200, got %v", resp["status"])
	}
}

func TestHostHTTPFetchWithHeaders(t *testing.T) {
	h := NewHost()
	headers := map[string]string{"Authorization": "Bearer test-token"}
	resp, err := h.HTTPFetch("test-link", "POST", "/v1/items", headers, []byte(`{"name":"test"}`))
	if err != nil {
		t.Fatalf("HTTPFetch failed: %v", err)
	}
	if resp["status"] == nil {
		t.Error("expected status in response")
	}
}

func TestServiceHTTPClientGet(t *testing.T) {
	h := NewHost()
	client := NewServiceHTTPClient(h, "test-api")
	resp, err := client.Get("/v1/items", nil)
	if err != nil {
		t.Fatalf("Get failed: %v", err)
	}
	if resp["status"] == nil {
		t.Error("expected status in response")
	}
}

func TestServiceHTTPClientPost(t *testing.T) {
	h := NewHost()
	client := NewServiceHTTPClient(h, "test-api")
	body, _ := json.Marshal(map[string]string{"name": "test"})
	resp, err := client.Post("/v1/items", body, nil)
	if err != nil {
		t.Fatalf("Post failed: %v", err)
	}
	if resp["status"] == nil {
		t.Error("expected status in response")
	}
}

func TestServiceHTTPClientDelete(t *testing.T) {
	h := NewHost()
	client := NewServiceHTTPClient(h, "test-api")
	resp, err := client.Delete("/v1/items/1", nil)
	if err != nil {
		t.Fatalf("Delete failed: %v", err)
	}
	if resp["status"] == nil {
		t.Error("expected status in response")
	}
}

func TestActorRouterEchoActorInit(t *testing.T) {
	router := NewActorRouter()
	router.Route("EchoActor", func() Actor { return newEchoActor() })

	result := router.Init(`{"actor_type":"EchoActor","actor_id":"e1//EchoActor::ns@node"}`)
	if result != "" {
		t.Errorf("expected success, got %q", result)
	}

	state := router.GetState()
	if !strings.Contains(state, "initialized") {
		t.Errorf("expected state to contain 'initialized', got %q", state)
	}
}

// ========================================================================
// EventLog
// ========================================================================

func TestEventLogAppendAndPoll(t *testing.T) {
	ResetStubs()
	h := NewHost()
	var el EventLog

	seq, err := el.Append(h, "audit:", map[string]any{"action": "login"})
	if err != nil || seq != 1 {
		t.Fatalf("Append: seq=%d err=%v", seq, err)
	}
	seq, err = el.Append(h, "audit:", map[string]any{"action": "logout"})
	if err != nil || seq != 2 {
		t.Fatalf("Append: seq=%d err=%v", seq, err)
	}

	events, cursor, err := el.Poll(h, "audit:", "consumer-1", 10)
	if err != nil {
		t.Fatalf("Poll: %v", err)
	}
	if len(events) != 2 || cursor != 2 {
		t.Errorf("expected 2 events cursor=2, got %d cursor=%d", len(events), cursor)
	}
}

func TestEventLogPollIdempotent(t *testing.T) {
	ResetStubs()
	h := NewHost()
	var el EventLog
	_, _ = el.Append(h, "ev:", map[string]any{"x": 1})

	events, cursor, _ := el.Poll(h, "ev:", "c1", 10)
	if len(events) != 1 || cursor != 1 {
		t.Fatalf("first poll: events=%d cursor=%d", len(events), cursor)
	}
	// second poll: cursor is now at watermark, returns nothing new
	events, cursor, _ = el.Poll(h, "ev:", "c1", 10)
	if len(events) != 0 {
		t.Errorf("second poll should return 0 events, got %d", len(events))
	}
	if cursor != 1 {
		t.Errorf("cursor should remain 1, got %d", cursor)
	}
}

func TestEventLogTwoIndependentConsumers(t *testing.T) {
	ResetStubs()
	h := NewHost()
	var el EventLog
	for i := 0; i < 3; i++ {
		_, _ = el.Append(h, "ev:", map[string]any{"i": i})
	}

	evA, curA, _ := el.Poll(h, "ev:", "consumer-A", 10)
	evB, curB, _ := el.Poll(h, "ev:", "consumer-B", 2)
	if len(evA) != 3 || curA != 3 {
		t.Errorf("consumer-A: events=%d cursor=%d", len(evA), curA)
	}
	if len(evB) != 2 || curB != 2 {
		t.Errorf("consumer-B: events=%d cursor=%d", len(evB), curB)
	}
}

func TestEventLogAppendRollsBackOnError(t *testing.T) {
	ResetStubs()
	h := NewHost()
	var el EventLog
	// chan is unmarshalable — Append should fail and Watermark should stay 0
	err := func() error {
		_, e := el.Append(h, "ev:", make(chan int))
		return e
	}()
	if err == nil {
		t.Fatal("expected error for unmarshalable value")
	}
	if el.Watermark != 0 {
		t.Errorf("watermark should be rolled back to 0, got %d", el.Watermark)
	}
}

// ========================================================================
// PG.First
// ========================================================================

func TestPGFirstReturnsMember(t *testing.T) {
	ResetStubs()
	h := NewHost()
	_ = h.PG().Join("svc:test")
	id, err := h.PG().First("svc:test")
	if err != nil {
		t.Fatalf("expected member, got error: %v", err)
	}
	if id == "" {
		t.Fatal("expected non-empty actor ID")
	}
}

func TestPGFirstErrorWhenEmpty(t *testing.T) {
	ResetStubs()
	h := NewHost()
	_, err := h.PG().First("svc:empty")
	if err == nil {
		t.Fatal("expected error for empty process group")
	}
}

// ========================================================================
// KVGetJSON / KVPutJSON
// ========================================================================

func TestKVPutAndGetJSONRoundTrip(t *testing.T) {
	ResetStubs()
	h := NewHost()

	type task struct {
		Seq  int    `json:"seq"`
		Type string `json:"task_type"`
	}
	original := task{Seq: 42, Type: "summarize"}
	if err := h.KV().PutJSON("test:task:42", original); err != nil {
		t.Fatalf("KVPutJSON: %v", err)
	}

	var restored task
	found, err := h.KV().GetJSON("test:task:42", &restored)
	if err != nil {
		t.Fatalf("KVGetJSON: %v", err)
	}
	if !found {
		t.Fatal("KVGetJSON: key not found after put")
	}
	if restored.Seq != 42 || restored.Type != "summarize" {
		t.Errorf("round-trip mismatch: got %+v", restored)
	}
}

func TestKVGetJSONMissingKey(t *testing.T) {
	ResetStubs()
	h := NewHost()
	var dest map[string]any
	found, err := h.KV().GetJSON("nonexistent:key", &dest)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if found {
		t.Fatal("expected found=false for missing key")
	}
}

func TestKVGetJSONBadJSON(t *testing.T) {
	ResetStubs()
	h := NewHost()
	_ = h.KV().Put("bad:json", "not-json{")
	var dest map[string]any
	found, err := h.KV().GetJSON("bad:json", &dest)
	if err == nil {
		t.Fatal("expected unmarshal error for bad JSON")
	}
	if found {
		t.Fatal("found should be false on unmarshal error")
	}
}

func TestKVPutJSONMarshalError(t *testing.T) {
	ResetStubs()
	h := NewHost()
	ch := make(chan int)
	err := h.KV().PutJSON("bad:val", ch)
	if err == nil {
		t.Fatal("expected marshal error for un-marshalable value")
	}
}

// ========================================================================
// BaseActor.IncrCounter / IncrCounters
// ========================================================================

func TestIncrCounterNoError(t *testing.T) {
	ResetStubs()
	a := &BaseActor{}
	a.SetRuntimeMetadata("counter_test:test@node")
	h := NewHost()
	a.IncrCounter(h, "my_op")
}

func TestIncrCountersMultiple(t *testing.T) {
	ResetStubs()
	a := &BaseActor{}
	a.SetRuntimeMetadata("counter_test:test@node")
	h := NewHost()
	a.IncrCounters(h, map[string]int{
		"cache_hits":   5,
		"cache_misses": 2,
	})
}

// ========================================================================
// Composed: PG.First + KVPutJSON/GetJSON
// ========================================================================

func TestComposedPGFirstAndKVJSON(t *testing.T) {
	ResetStubs()
	h := NewHost()
	_ = h.PG().Join("svc:llm_router")

	routerID, err := h.PG().First("svc:llm_router")
	if err != nil {
		t.Fatalf("PG.First: %v", err)
	}

	entry := map[string]any{"router_id": routerID, "model": "miniclaw-v1"}
	if err := h.KV().PutJSON("routers:first", entry); err != nil {
		t.Fatalf("KVPutJSON: %v", err)
	}

	var restored map[string]any
	found, err := h.KV().GetJSON("routers:first", &restored)
	if err != nil || !found {
		t.Fatalf("KVGetJSON after compose: found=%v err=%v", found, err)
	}
	data, _ := json.Marshal(restored)
	if string(data) == "" {
		t.Fatal("empty restored entry")
	}
}

// ── Channel tests ────────────────────────────────────────────────────────────

func TestChannelSendReceive(t *testing.T) {
	ResetStubs()
	h := NewHost()

	msgID, err := h.Ch().Send("", "tasks:work", "process", map[string]any{"doc": "d1"})
	if err != nil {
		t.Fatalf("Send: %v", err)
	}
	if msgID == "" {
		t.Fatal("Send: expected non-empty message ID")
	}

	msg, ok, err := h.Ch().Receive("", "tasks:work", 0)
	if err != nil {
		t.Fatalf("Receive: %v", err)
	}
	if !ok {
		t.Fatal("Receive: expected message, got empty")
	}
	if msg["id"] != msgID {
		t.Errorf("Receive: expected id=%s got %v", msgID, msg["id"])
	}
}

func TestChannelReceiveEmptyReturnsNotOk(t *testing.T) {
	ResetStubs()
	h := NewHost()

	msg, ok, err := h.Ch().Receive("", "empty:channel", 0)
	if err != nil {
		t.Fatalf("Receive on empty: unexpected error: %v", err)
	}
	if ok || msg != nil {
		t.Fatalf("Receive on empty: expected (nil, false) got (%v, %v)", msg, ok)
	}
}

func TestChannelAckTracked(t *testing.T) {
	ResetStubs()
	h := NewHost()

	msgID, _ := h.Ch().Send("", "q", "x", nil)
	msg, _, _ := h.Ch().Receive("", "q", 0)
	id := msg["id"].(string)

	if err := h.Ch().Ack("", "q", id); err != nil {
		t.Fatalf("Ack: %v", err)
	}
	acked := GetStubChannelAcked()
	if !acked[msgID] {
		t.Errorf("expected %s to be acked, got %v", msgID, acked)
	}
}

func TestChannelNackTracked(t *testing.T) {
	ResetStubs()
	h := NewHost()

	msgID, _ := h.Ch().Send("", "q", "x", nil)
	msg, _, _ := h.Ch().Receive("", "q", 0)
	id := msg["id"].(string)

	if err := h.Ch().Nack("", "q", id, false); err != nil {
		t.Fatalf("Nack: %v", err)
	}
	nacked := GetStubChannelNacked()
	if !nacked[msgID] {
		t.Errorf("expected %s to be nacked, got %v", msgID, nacked)
	}
}

func TestChannelSubscribeUnsubscribe(t *testing.T) {
	ResetStubs()
	h := NewHost()

	subID, err := h.Ch().Subscribe("", "events:login", "")
	if err != nil {
		t.Fatalf("Subscribe: %v", err)
	}
	if subID == "" {
		t.Fatal("Subscribe: expected non-empty subscription ID")
	}

	subs := GetStubChannelSubscriptions()
	if subs[subID] != "events:login" {
		t.Errorf("expected sub %s → events:login, got %v", subID, subs)
	}

	if err := h.Ch().Unsubscribe(subID); err != nil {
		t.Fatalf("Unsubscribe: %v", err)
	}
	subs = GetStubChannelSubscriptions()
	if _, exists := subs[subID]; exists {
		t.Errorf("expected sub %s to be removed after Unsubscribe", subID)
	}
}

func TestChannelSubscribeUniqueIDs(t *testing.T) {
	ResetStubs()
	h := NewHost()

	id1, _ := h.Ch().Subscribe("", "events:a", "")
	id2, _ := h.Ch().Subscribe("", "events:b", "")
	if id1 == id2 {
		t.Errorf("expected unique subscription IDs, got identical: %s", id1)
	}
}

func TestChannelPublish(t *testing.T) {
	ResetStubs()
	h := NewHost()

	msgID, err := h.Ch().Publish("", "events:login", "user_login", map[string]any{"user": "alice"})
	if err != nil {
		t.Fatalf("Publish: %v", err)
	}
	if msgID == "" {
		t.Fatal("Publish: expected non-empty message ID")
	}
}

func TestChannelDepth(t *testing.T) {
	ResetStubs()
	h := NewHost()

	h.Ch().Send("", "tasks:depth", "t", nil)
	h.Ch().Send("", "tasks:depth", "t", nil)

	depth, err := h.Ch().Depth("", "tasks:depth")
	if err != nil {
		t.Fatalf("Depth: %v", err)
	}
	if depth != 2 {
		t.Errorf("expected depth=2 got %d", depth)
	}
}

func TestChannelDepthAfterReceive(t *testing.T) {
	ResetStubs()
	h := NewHost()

	h.Ch().Send("", "tasks:dr", "t", nil)
	h.Ch().Send("", "tasks:dr", "t", nil)
	h.Ch().Receive("", "tasks:dr", 0)

	depth, err := h.Ch().Depth("", "tasks:dr")
	if err != nil {
		t.Fatalf("Depth after receive: %v", err)
	}
	if depth != 1 {
		t.Errorf("expected depth=1 after receive, got %d", depth)
	}
}

func TestChannelCreateDelete(t *testing.T) {
	ResetStubs()
	h := NewHost()

	if err := h.Ch().Create("", "managed:q", 100, 60000); err != nil {
		t.Fatalf("Create: %v", err)
	}
	h.Ch().Send("", "managed:q", "x", nil)

	if err := h.Ch().Delete("", "managed:q"); err != nil {
		t.Fatalf("Delete: %v", err)
	}
	depth, _ := h.Ch().Depth("", "managed:q")
	if depth != 0 {
		t.Errorf("expected depth=0 after delete, got %d", depth)
	}
}

func TestChannelSendWithOptions(t *testing.T) {
	ResetStubs()
	h := NewHost()

	msgID, err := h.Ch().SendWithOptions("", "delayed:q", "work", map[string]any{"n": 1}, 500, 30000, map[string]string{"x-priority": "high"})
	if err != nil {
		t.Fatalf("SendWithOptions: %v", err)
	}
	if msgID == "" {
		t.Fatal("SendWithOptions: expected non-empty message ID")
	}
	depth, _ := h.Ch().Depth("", "delayed:q")
	if depth != 1 {
		t.Errorf("expected depth=1 after SendWithOptions, got %d", depth)
	}
}

// ========================================================================
// SafeMarshal Tests
// ========================================================================

func TestSafeMarshalNestedInt64Slice(t *testing.T) {
	dW1 := [][]int64{{1000000, -2000000, 3000000}, {-4000000, 5000000}}
	result := SafeMarshal(map[string]any{
		"d_w1": dW1,
		"d_w2": []int64{100, 200, 300},
	})
	var parsed map[string]any
	if err := json.Unmarshal([]byte(result), &parsed); err != nil {
		t.Fatalf("SafeMarshal with [][]int64 produced invalid JSON: %v (got %q)", err, result)
	}
	rows, ok := parsed["d_w1"].([]any)
	if !ok || len(rows) != 2 {
		t.Fatalf("expected d_w1 with 2 rows, got %v", parsed["d_w1"])
	}
	row0, ok := rows[0].([]any)
	if !ok || len(row0) != 3 {
		t.Fatalf("expected first row with 3 elements, got %v", rows[0])
	}
	if row0[0].(float64) != 1000000 {
		t.Errorf("expected 1000000, got %v", row0[0])
	}
}

func TestSafeMarshalNestedMapInResponse(t *testing.T) {
	response := map[string]any{
		"status":    "ok",
		"actor_id":  "actor://worker::ns@node1",
		"gradients": map[string]any{"d_w1": [][]int64{{1, 2}, {3, 4}}, "d_w2": []int64{5, 6}},
		"latency_ms": 42,
	}
	result := SafeMarshal(response)
	var parsed map[string]any
	if err := json.Unmarshal([]byte(result), &parsed); err != nil {
		t.Fatalf("SafeMarshal nested map response produced invalid JSON: %v", err)
	}
	gradients, ok := parsed["gradients"].(map[string]any)
	if !ok {
		t.Fatalf("expected gradients as map[string]any, got %T", parsed["gradients"])
	}
	dW1, ok := gradients["d_w1"].([]any)
	if !ok || len(dW1) != 2 {
		t.Fatalf("expected d_w1 as 2-element slice, got %v", gradients["d_w1"])
	}
}

func TestSafeMarshalEmptyNestedInt64Slice(t *testing.T) {
	result := SafeMarshal(map[string]any{"matrix": [][]int64{}})
	if result != `{"matrix":[]}` {
		t.Errorf("expected empty matrix, got %q", result)
	}
}

// ========================================================================
// marshalPayload map path Tests
// ========================================================================

func TestMarshalPayloadMapUsesSafeMarshal(t *testing.T) {
	// marshalPayload on map[string]any must use SafeMarshal (not json.Marshal)
	// to avoid TinyGo WASM fmtsort crash. The result must be valid JSON.
	payload := map[string]any{
		"status":    "ok",
		"gradients": map[string]any{"d_w1": [][]int64{{1, 2}}, "d_w2": []int64{3, 4}},
	}
	result := marshalPayload(payload)
	var parsed map[string]any
	if err := json.Unmarshal([]byte(result), &parsed); err != nil {
		t.Fatalf("marshalPayload(map) must produce valid JSON, got %q: %v", result, err)
	}
	if parsed["status"] != "ok" {
		t.Errorf("expected status=ok, got %v", parsed["status"])
	}
}

func TestMarshalPayloadNestedMapValid(t *testing.T) {
	payload := map[string]any{
		"nodes": map[string]any{
			"node1": map[string]any{"actors": 3, "messages": 100},
		},
		"results": []map[string]any{
			{"iteration": 1, "workers": 4},
		},
	}
	result := marshalPayload(payload)
	var parsed map[string]any
	if err := json.Unmarshal([]byte(result), &parsed); err != nil {
		t.Fatalf("marshalPayload(nested map) produced invalid JSON: %v (got %q)", err, result)
	}
	nodes, ok := parsed["nodes"].(map[string]any)
	if !ok {
		t.Fatalf("expected nodes as map, got %T", parsed["nodes"])
	}
	node1, ok := nodes["node1"].(map[string]any)
	if !ok {
		t.Fatalf("expected node1 as map, got %T", nodes["node1"])
	}
	if node1["actors"].(float64) != 3 {
		t.Errorf("expected actors=3, got %v", node1["actors"])
	}
}
