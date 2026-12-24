// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// WsThinClient tests against an in-process server speaking the thin-node protocol, the same
// scenarios as the Rust client's tests (sdks/rust/plexspaces-sdk/src/ws_thin_client.rs).

//go:build !wasm

package plexspaces

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	actorv1 "github.com/bhatti/PlexSpaces/sdks/go/plexspaces/proto/plexspaces/v1/actors"
	nodev1 "github.com/bhatti/PlexSpaces/sdks/go/plexspaces/proto/plexspaces/v1/node"
	wsv1 "github.com/bhatti/PlexSpaces/sdks/go/plexspaces/proto/plexspaces/v1/transport"
	"github.com/coder/websocket"
	"google.golang.org/protobuf/proto"
)

const room = "room//ChatRoom::chat@server-node"

// onAsk is what the test server does with the first ask it receives.
type onAsk int

const (
	answer onAsk = iota
	fail
	ignore
	closeConn // drops the connection without answering
)

// testServer is a one-session server; frames it receives come back on seen. It pushes one
// incoming tell for every heartbeat it receives.
func testServer(t *testing.T, mode onAsk, accept bool) (url string, seen chan *wsv1.WsFrame) {
	t.Helper()
	seen = make(chan *wsv1.WsFrame, 64)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer conn.CloseNow()
		for {
			_, data, err := conn.Read(r.Context())
			if err != nil {
				return
			}
			var frame wsv1.WsFrame
			if proto.Unmarshal(data, &frame) != nil {
				return
			}
			seen <- &frame
			reply := func(p *wsv1.WsFrame) {
				p.RequestId = frame.RequestId
				out, _ := proto.Marshal(p)
				_ = conn.Write(r.Context(), websocket.MessageBinary, out)
			}
			switch p := frame.Payload.(type) {
			case *wsv1.WsFrame_NodeRegister:
				msg := ""
				if !accept {
					msg = "full"
				}
				reply(&wsv1.WsFrame{Payload: &wsv1.WsFrame_NodeRegisterAck{NodeRegisterAck: &wsv1.WsNodeRegisterAck{
					Success: accept, AssignedNodeId: "assigned-1", ErrorMessage: msg}}})
			case *wsv1.WsFrame_Ask:
				switch mode {
				case answer:
					reply(&wsv1.WsFrame{Payload: &wsv1.WsFrame_AskResponse{AskResponse: &actorv1.AskReplyResponse{
						RequestId: p.Ask.RequestId, Success: true, Payload: []byte(`{"echo":"pong"}`)}}})
				case fail:
					reply(&wsv1.WsFrame{Payload: &wsv1.WsFrame_Error{Error: &wsv1.WsError{
						RequestId: p.Ask.RequestId, Code: 5, Message: "no such actor"}}})
				case closeConn:
					return
				}
			case *wsv1.WsFrame_Heartbeat:
				reply(&wsv1.WsFrame{Payload: &wsv1.WsFrame_Tell{Tell: &actorv1.SendMessageRequest{
					ActorType: "me//Client::chat@assigned-1", MessageType: "notice", Payload: []byte(`{"n":1}`)}}})
			case *wsv1.WsFrame_NodePing:
				reply(&wsv1.WsFrame{Payload: &wsv1.WsFrame_NodePingResponse{NodePingResponse: &nodev1.PingResponse{
					RequestId: p.NodePing.RequestId, NodeId: "server-node",
					Resources: &nodev1.NodeResourceHints{CpuPercent: 12.5, MemoryAvailableMb: 2048, AvailableCores: 8}}}})
			}
		}
	}))
	t.Cleanup(srv.Close)
	return "ws" + strings.TrimPrefix(srv.URL, "http") + "/ws", seen
}

func connect(t *testing.T, url string) *WsThinClient {
	t.Helper()
	c := NewWsThinClient(WsThinClientOptions{WsURL: url, Tenant: "acme", Namespace: "chat"})
	if _, err := c.Connect(context.Background()); err != nil {
		t.Fatalf("connect: %v", err)
	}
	t.Cleanup(func() { _ = c.Disconnect() })
	return c
}

func TestConnectRegistersAsThinNodeAndTakesAssignedID(t *testing.T) {
	url, seen := testServer(t, answer, true)
	c := connect(t, url)

	if c.NodeID() != "assigned-1" {
		t.Fatalf("node id = %q", c.NodeID())
	}
	reg := (<-seen).GetNodeRegister()
	if reg.GetNodeRole() != nodev1.NodeRole_NODE_ROLE_THIN || reg.Capabilities["tenant"] != "acme" || reg.Capabilities["namespace"] != "chat" {
		t.Fatalf("registration = %v", reg)
	}
	if got := c.LocalActorID("me", "Client", ""); got != "me//Client::chat@assigned-1" {
		t.Fatalf("local id = %q", got)
	}
}

func TestRefusedRegistrationFailsConnectWithReason(t *testing.T) {
	url, _ := testServer(t, answer, false)
	_, err := NewWsThinClient(WsThinClientOptions{WsURL: url}).Connect(context.Background())
	if err == nil || !strings.Contains(err.Error(), "registration failed: full") {
		t.Fatalf("err = %v", err)
	}
}

func TestAskReturnsJSONAndCarriesRoutingFields(t *testing.T) {
	url, seen := testServer(t, answer, true)
	c := connect(t, url)

	reply, err := c.Ask(context.Background(), room, "ping", map[string]int{"n": 1})
	if err != nil {
		t.Fatal(err)
	}
	if reply.(map[string]any)["echo"] != "pong" {
		t.Fatalf("reply = %v", reply)
	}
	<-seen // registration
	ask := (<-seen).GetAsk()
	if ask.Namespace != "chat" || ask.ActorType != room || ask.MessageType != "ping" || ask.HttpMethod != "POST" || string(ask.Payload) != `{"n":1}` {
		t.Fatalf("ask = %v", ask)
	}
}

func TestErrorFrameFailsTheAskItNames(t *testing.T) {
	url, _ := testServer(t, fail, true)
	c := connect(t, url)

	_, err := c.Ask(context.Background(), room, "ping", nil)
	if err == nil || !strings.Contains(err.Error(), "server error 5: no such actor") {
		t.Fatalf("err = %v", err)
	}
}

func TestUnansweredAskTimesOutAndLeavesNothingPending(t *testing.T) {
	url, _ := testServer(t, ignore, true)
	c := connect(t, url)
	ctx, cancel := context.WithTimeout(context.Background(), 50*time.Millisecond)
	defer cancel()

	_, err := c.Ask(ctx, room, "ping", nil)

	if err == nil || !strings.Contains(err.Error(), "ask timeout") {
		t.Fatalf("err = %v", err)
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if len(c.asks) != 0 {
		t.Fatalf("pending = %d", len(c.asks))
	}
}

func TestAskToNonCanonicalIDIsRefusedBeforeSending(t *testing.T) {
	url, _ := testServer(t, answer, true)
	c := connect(t, url)

	_, err := c.Ask(context.Background(), "room", "ping", nil)
	if err == nil || !strings.Contains(err.Error(), "not a canonical actor id") {
		t.Fatalf("err = %v", err)
	}
}

func TestPushedTellReachesTheHandler(t *testing.T) {
	url, _ := testServer(t, answer, true)
	c := connect(t, url)
	got := make(chan [3]any, 1)
	c.OnMessage(func(actorID, msgType string, payload any) { got <- [3]any{actorID, msgType, payload} })

	// The server pushes a tell for each heartbeat, so the handler is set before it.
	if err := c.Heartbeat(); err != nil {
		t.Fatal(err)
	}

	select {
	case m := <-got:
		if m[0] != "me//Client::chat@assigned-1" || m[1] != "notice" || m[2].(map[string]any)["n"] != float64(1) {
			t.Fatalf("message = %v", m)
		}
	case <-time.After(30 * time.Second):
		t.Fatal("the pushed tell must arrive")
	}
}

func TestPingServerReturnsResourceHints(t *testing.T) {
	url, _ := testServer(t, answer, true)
	c := connect(t, url)

	got, err := c.PingServer(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	want := ThinNodePingResult{NodeID: "server-node", CPUPercent: 12.5, MemoryAvailableMB: 2048, AvailableCores: 8}
	if got != want {
		t.Fatalf("ping = %+v", got)
	}
}

func TestEndedSessionFailsAsksInFlight(t *testing.T) {
	url, _ := testServer(t, closeConn, true)
	c := connect(t, url)

	_, err := c.Ask(context.Background(), room, "ping", nil)
	if err == nil || err.Error() != "WebSocket closed" {
		t.Fatalf("err = %v", err)
	}
}

func TestOperationsBeforeConnectFailWithNotConnected(t *testing.T) {
	c := NewWsThinClient(WsThinClientOptions{})
	if err := c.Tell(room, "x", nil); err == nil || !strings.Contains(err.Error(), "not connected") {
		t.Fatalf("err = %v", err)
	}
	if err := c.Disconnect(); err != nil {
		t.Fatalf("disconnect before connect: %v", err)
	}
}

func TestTokenIsPercentEncodedIntoTheQuery(t *testing.T) {
	for _, tc := range [][3]string{
		{"ws://h/ws", "", "ws://h/ws"},
		{"ws://h/ws", "a.b-c_d", "ws://h/ws?token=a.b-c_d"},
		{"ws://h/ws?x=1", "a b+", "ws://h/ws?x=1&token=a%20b%2B"},
	} {
		if got := urlWithToken(tc[0], tc[1]); got != tc[2] {
			t.Errorf("urlWithToken(%q,%q) = %q, want %q", tc[0], tc[1], got, tc[2])
		}
	}
}

func TestNamespaceComesFromTheCanonicalID(t *testing.T) {
	if ns, err := namespaceOf(room); err != nil || ns != "chat" {
		t.Fatalf("ns = %q, %v", ns, err)
	}
	for _, bad := range []string{"room", "room//T::@node"} {
		if _, err := namespaceOf(bad); err == nil {
			t.Errorf("%q must be refused", bad)
		}
	}
}

func TestULIDIsTwentySixSortableCharacters(t *testing.T) {
	a := newULID()
	if len(a) != 26 || a == newULID() {
		t.Fatalf("ulid = %q", a)
	}
}

func TestUpgradeCarriesTheTenantHeader(t *testing.T) {
	got := make(chan string, 1)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		got <- r.Header.Get("X-Tenant-Id")
		conn, err := websocket.Accept(w, r, nil)
		if err == nil {
			conn.CloseNow()
		}
	}))
	t.Cleanup(srv.Close)
	c := NewWsThinClient(WsThinClientOptions{WsURL: "ws" + strings.TrimPrefix(srv.URL, "http") + "/ws", Tenant: "acme"})
	_, _ = c.Connect(context.Background()) // the server hangs up; only the upgrade matters
	if tenant := <-got; tenant != "acme" {
		t.Fatalf("x-tenant-id = %q", tenant)
	}
}
