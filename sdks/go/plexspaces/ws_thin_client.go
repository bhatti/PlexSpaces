// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// WsThinClient — Go thin-node WebSocket client.

//go:build !wasm

// Design (mirrors sdks/rust/plexspaces-sdk/src/ws_thin_client.rs):
//   - A thin node cannot accept inbound connections, so the node routes tells and asks to it
//     through the one WebSocket it opened. Every binary message is one proto WsFrame
//     (proto/plexspaces/v1/transport/websocket.proto), encoded with the generated types.
//   - One reader goroutine owns Read and resolves pending asks/pings by request id; writes are
//     serialized by a mutex, so a caller never races another on the socket.
//   - Pending entries are removed on answer, on timeout and when the session ends: every waiter
//     gets an error, never a hang.
//   - coder/websocket (not gorilla): context-aware Read/Write, so cancellation and timeouts need
//     no extra plumbing. The file is excluded from TinyGo WASM builds, which cannot dial sockets.
//   - The server answers a ping with its own resource hints whatever node id is asked, hence
//     PingServer and not a ping of an arbitrary node.

package plexspaces

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"runtime"
	"strings"
	"sync"
	"time"

	actorv1 "github.com/bhatti/PlexSpaces/sdks/go/plexspaces/proto/plexspaces/v1/actors"
	nodev1 "github.com/bhatti/PlexSpaces/sdks/go/plexspaces/proto/plexspaces/v1/node"
	wsv1 "github.com/bhatti/PlexSpaces/sdks/go/plexspaces/proto/plexspaces/v1/transport"
	"github.com/coder/websocket"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/durationpb"
)

const (
	wsRegistrationTimeout = 10 * time.Second
	wsHeartbeatInterval   = 25 * time.Second
	wsPingTimeout         = 5 * time.Second
	wsDefaultAskTimeout   = 30 * time.Second
	// The server's default frame limit is far below the library's 32 KiB read default.
	wsReadLimit = 16 << 20
)

// WsThinClientOptions configures a thin-node WebSocket connection.
type WsThinClientOptions struct {
	// WebSocket URL, e.g. "ws://localhost:8091/ws"
	WsURL string
	// JWT Bearer token. Sent percent-encoded as ?token=<jwt> if non-empty.
	JwtToken string
	// ULID preferred. Server assigns one if empty or collision detected.
	NodeID string
	// Sent as capabilities["tenant"] and as the x-tenant-id upgrade header (the tenant of the session when the node runs without authentication).
	Tenant string
	// Sent as capabilities["namespace"]; the default namespace of LocalActorID.
	Namespace string
}

// ThinNodePingResult carries resource hints from a PingResponse.
// Corresponds to proto fields 9–11 of PingResponse in node.proto.
type ThinNodePingResult struct {
	NodeID            string
	CPUPercent        float32
	MemoryAvailableMB uint64
	AvailableCores    uint32
}

// WsThinClient is a thin-node WebSocket client. Create it with NewWsThinClient, then Connect.
type WsThinClient struct {
	opts WsThinClientOptions

	mu      sync.Mutex // guards the fields below
	conn    *websocket.Conn
	nodeID  string
	handler func(actorID, msgType string, payload any)
	asks    map[string]chan wsAnswer
	pings   map[string]chan wsAnswer
	closed  bool

	writeMu sync.Mutex // serializes socket writes
	cancel  context.CancelFunc
	done    chan struct{} // closed when the reader and heartbeat goroutines have ended
}

// wsAnswer is the outcome delivered to a waiting Ask or ping.
type wsAnswer struct {
	value any
	err   error
}

// NewWsThinClient returns a WsThinClient configured with opts; it does not connect.
func NewWsThinClient(opts WsThinClientOptions) *WsThinClient {
	return &WsThinClient{
		opts:  opts,
		asks:  map[string]chan wsAnswer{},
		pings: map[string]chan wsAnswer{},
	}
}

// Connect opens the WebSocket and completes the NodeRegistration handshake.
// Returns the server-assigned node_id on success.
func (c *WsThinClient) Connect(ctx context.Context) (string, error) {
	// The node reads the tenant of a session from this header when authentication is off.
	var dial *websocket.DialOptions
	if c.opts.Tenant != "" {
		dial = &websocket.DialOptions{HTTPHeader: http.Header{"X-Tenant-Id": []string{c.opts.Tenant}}}
	}
	conn, _, err := websocket.Dial(ctx, urlWithToken(c.opts.WsURL, c.opts.JwtToken), dial)
	if err != nil {
		return "", fmt.Errorf("WebSocket connect failed: %w", err)
	}
	conn.SetReadLimit(wsReadLimit)

	requested := c.opts.NodeID
	if requested == "" {
		requested = newULID()
	}
	regCtx, stop := context.WithTimeout(ctx, wsRegistrationTimeout)
	defer stop()
	if err := writeFrame(regCtx, conn, c.registrationFrame(requested)); err != nil {
		conn.CloseNow()
		return "", fmt.Errorf("sending the registration failed: %w", err)
	}
	nodeID, err := registrationAck(regCtx, conn)
	if err != nil {
		conn.CloseNow()
		return "", err
	}

	runCtx, cancel := context.WithCancel(context.Background())
	c.mu.Lock()
	c.conn, c.nodeID, c.cancel, c.closed = conn, nodeID, cancel, false
	c.done = make(chan struct{})
	c.mu.Unlock()

	var wg sync.WaitGroup
	wg.Add(2)
	go func() { defer wg.Done(); c.readLoop(runCtx, conn) }()
	go func() { defer wg.Done(); c.heartbeatLoop(runCtx) }()
	go func() { wg.Wait(); close(c.done) }()
	return nodeID, nil
}

// Tell sends a fire-and-forget message to a canonical actor ID; payload is sent as JSON.
func (c *WsThinClient) Tell(actorID, msgType string, payload any) error {
	namespace, err := namespaceOf(actorID)
	if err != nil {
		return err
	}
	body, err := json.Marshal(payload)
	if err != nil {
		return err
	}
	return c.send(&wsv1.WsFrame{
		RequestId: newULID(),
		Payload: &wsv1.WsFrame_Tell{Tell: &actorv1.SendMessageRequest{
			Namespace: namespace, ActorType: actorID, MessageType: msgType, Payload: body,
		}},
	})
}

// Ask sends a request-reply message and returns the response payload decoded from JSON. It
// fails when the server answers with an error, when the session ends, or when ctx ends; a ctx
// without a deadline gets a 30 s one.
func (c *WsThinClient) Ask(ctx context.Context, actorID, msgType string, payload any) (any, error) {
	namespace, err := namespaceOf(actorID)
	if err != nil {
		return nil, err
	}
	body, err := json.Marshal(payload)
	if err != nil {
		return nil, err
	}
	if _, ok := ctx.Deadline(); !ok {
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, wsDefaultAskTimeout)
		defer cancel()
	}
	timeout := time.Until(mustDeadline(ctx))

	id := newULID()
	waiter := c.register(c.asks, id)
	defer c.forget(c.asks, id)
	err = c.send(&wsv1.WsFrame{
		RequestId: id,
		Payload: &wsv1.WsFrame_Ask{Ask: &actorv1.AskReplyRequest{
			RequestId: id, Namespace: namespace, ActorType: actorID, MessageType: msgType,
			// POST makes the server pass the payload bytes through unchanged.
			HttpMethod: "POST", Payload: body, Timeout: durationpb.New(timeout),
		}},
	})
	if err != nil {
		return nil, err
	}
	select {
	case answer := <-waiter:
		return answer.value, answer.err
	case <-ctx.Done():
		return nil, fmt.Errorf("ask timeout after %s for %s: %w", timeout.Round(time.Millisecond), actorID, ctx.Err())
	}
}

// OnMessage registers a handler for incoming tell frames addressed to this thin node. It
// replaces an earlier handler and runs on the reader goroutine, so it must not block.
func (c *WsThinClient) OnMessage(handler func(actorID, msgType string, payload any)) {
	c.mu.Lock()
	c.handler = handler
	c.mu.Unlock()
}

// NodeID returns the server-assigned node_id (empty before Connect).
func (c *WsThinClient) NodeID() string {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.nodeID
}

// LocalActorID builds a canonical actor ID on this thin node.
// Format: {name}//{type}::{namespace}@{nodeId}; an empty namespace uses the option's.
func (c *WsThinClient) LocalActorID(name, actorType, namespace string) string {
	if namespace == "" {
		namespace = c.opts.Namespace
	}
	return name + "//" + actorType + "::" + namespace + "@" + c.NodeID()
}

// PingServer pings the node this session is connected to and returns the resource hints of its
// answer.
func (c *WsThinClient) PingServer(ctx context.Context) (ThinNodePingResult, error) {
	ctx, cancel := context.WithTimeout(ctx, wsPingTimeout)
	defer cancel()
	id := newULID()
	waiter := c.register(c.pings, id)
	defer c.forget(c.pings, id)
	err := c.send(&wsv1.WsFrame{
		RequestId: id,
		Payload: &wsv1.WsFrame_NodePing{NodePing: &nodev1.PingRequest{
			RequestId: id, SourceNodeId: c.NodeID(),
		}},
	})
	if err != nil {
		return ThinNodePingResult{}, err
	}
	select {
	case answer := <-waiter:
		if answer.err != nil {
			return ThinNodePingResult{}, answer.err
		}
		return answer.value.(ThinNodePingResult), nil
	case <-ctx.Done():
		return ThinNodePingResult{}, errors.New("ping timeout")
	}
}

// Heartbeat sends a heartbeat frame to keep the WS session alive.
func (c *WsThinClient) Heartbeat() error { return c.send(c.heartbeatFrame()) }

// Disconnect closes the session: pending asks fail with "disconnected", and the goroutines
// have ended when it returns. Safe to call twice.
func (c *WsThinClient) Disconnect() error {
	c.mu.Lock()
	conn, cancel, done := c.conn, c.cancel, c.done
	c.mu.Unlock()
	if conn == nil {
		return nil
	}
	err := conn.Close(websocket.StatusNormalClosure, "")
	cancel()
	<-done
	c.failAll("disconnected")
	if websocket.CloseStatus(err) == websocket.StatusNormalClosure {
		return nil
	}
	return err
}

func (c *WsThinClient) send(frame *wsv1.WsFrame) error {
	c.mu.Lock()
	conn, closed := c.conn, c.closed
	c.mu.Unlock()
	if conn == nil || closed {
		return errors.New("WsThinClient: not connected")
	}
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	ctx, cancel := context.WithTimeout(context.Background(), wsRegistrationTimeout)
	defer cancel()
	return writeFrame(ctx, conn, frame)
}

// register adds a waiter, or hands back one that is already failed when the session is over, so
// a late caller never waits for an answer that cannot come.
func (c *WsThinClient) register(set map[string]chan wsAnswer, id string) chan wsAnswer {
	waiter := make(chan wsAnswer, 1)
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.closed {
		waiter <- wsAnswer{err: errors.New("WebSocket closed")}
	} else {
		set[id] = waiter
	}
	return waiter
}

func (c *WsThinClient) forget(set map[string]chan wsAnswer, id string) {
	c.mu.Lock()
	delete(set, id)
	c.mu.Unlock()
}

// failAll marks the session over and fails every waiter.
func (c *WsThinClient) failAll(reason string) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.closed = true
	for _, set := range []map[string]chan wsAnswer{c.asks, c.pings} {
		for id, waiter := range set {
			waiter <- wsAnswer{err: errors.New(reason)}
			delete(set, id)
		}
	}
}

func (c *WsThinClient) readLoop(ctx context.Context, conn *websocket.Conn) {
	defer c.failAll("WebSocket closed")
	for {
		kind, data, err := conn.Read(ctx)
		if err != nil {
			return
		}
		if kind == websocket.MessageBinary {
			c.dispatch(data)
		}
	}
}

func (c *WsThinClient) heartbeatLoop(ctx context.Context) {
	tick := time.NewTicker(wsHeartbeatInterval)
	defer tick.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-tick.C:
			if c.Heartbeat() != nil {
				return
			}
		}
	}
}

// dispatch routes one received frame to its waiter or the message handler; an undecodable or
// unknown frame is skipped (forward compatible).
func (c *WsThinClient) dispatch(data []byte) {
	var frame wsv1.WsFrame
	if proto.Unmarshal(data, &frame) != nil {
		return
	}
	switch p := frame.Payload.(type) {
	case *wsv1.WsFrame_AskResponse:
		r := p.AskResponse
		answer := wsAnswer{value: jsonOf(r.Payload)}
		if !r.Success {
			answer = wsAnswer{err: errors.New(orDefault(r.ErrorMessage, "ask failed"))}
		}
		c.resolve(c.asks, orDefault(r.RequestId, frame.RequestId), answer)
	case *wsv1.WsFrame_NodePingResponse:
		r := p.NodePingResponse
		hints := r.GetResources()
		c.resolve(c.pings, orDefault(r.RequestId, frame.RequestId), wsAnswer{value: ThinNodePingResult{
			NodeID: r.NodeId, CPUPercent: hints.GetCpuPercent(),
			MemoryAvailableMB: hints.GetMemoryAvailableMb(), AvailableCores: hints.GetAvailableCores(),
		}})
	case *wsv1.WsFrame_Tell:
		c.mu.Lock()
		handler := c.handler
		c.mu.Unlock()
		if handler != nil {
			handler(p.Tell.ActorType, p.Tell.MessageType, jsonOf(p.Tell.Payload))
		}
	case *wsv1.WsFrame_Error:
		failure := wsAnswer{err: fmt.Errorf("server error %d: %s", p.Error.Code, p.Error.Message)}
		if !c.resolve(c.asks, p.Error.RequestId, failure) {
			c.resolve(c.pings, p.Error.RequestId, failure)
		}
	}
}

// resolve delivers answer to the waiter of id, if one is still waiting.
func (c *WsThinClient) resolve(set map[string]chan wsAnswer, id string, answer wsAnswer) bool {
	c.mu.Lock()
	waiter, ok := set[id]
	delete(set, id)
	c.mu.Unlock()
	if ok {
		waiter <- answer // buffered, never blocks
	}
	return ok
}

func (c *WsThinClient) registrationFrame(nodeID string) *wsv1.WsFrame {
	caps := map[string]string{}
	if c.opts.Tenant != "" {
		caps["tenant"] = c.opts.Tenant
	}
	if c.opts.Namespace != "" {
		caps["namespace"] = c.opts.Namespace
	}
	cores := uint32(runtime.NumCPU())
	caps["cpu_cores"] = fmt.Sprint(cores)
	return &wsv1.WsFrame{
		RequestId: newULID(),
		Payload: &wsv1.WsFrame_NodeRegister{NodeRegister: &nodev1.NodeRegistration{
			NodeId: nodeID, Capabilities: caps, NodeRole: nodev1.NodeRole_NODE_ROLE_THIN,
			ResourceHints: &nodev1.NodeResourceHints{AvailableCores: cores},
		}},
	}
}

func (c *WsThinClient) heartbeatFrame() *wsv1.WsFrame {
	id := newULID()
	return &wsv1.WsFrame{
		RequestId: id,
		Payload: &wsv1.WsFrame_Heartbeat{Heartbeat: &nodev1.SendHeartbeatRequest{
			RequestId: id, NodeId: c.NodeID(),
		}},
	}
}

func writeFrame(ctx context.Context, conn *websocket.Conn, frame *wsv1.WsFrame) error {
	data, err := proto.Marshal(frame)
	if err != nil {
		return err
	}
	return conn.Write(ctx, websocket.MessageBinary, data)
}

// registrationAck reads frames until the registration answer; returns the node id given.
func registrationAck(ctx context.Context, conn *websocket.Conn) (string, error) {
	for {
		kind, data, err := conn.Read(ctx)
		if err != nil {
			return "", fmt.Errorf("WebSocket failed during registration: %w", err)
		}
		if kind != websocket.MessageBinary {
			continue
		}
		var frame wsv1.WsFrame
		if err := proto.Unmarshal(data, &frame); err != nil {
			return "", fmt.Errorf("undecodable frame: %w", err)
		}
		switch p := frame.Payload.(type) {
		case *wsv1.WsFrame_NodeRegisterAck:
			if !p.NodeRegisterAck.Success {
				return "", fmt.Errorf("registration failed: %s", p.NodeRegisterAck.ErrorMessage)
			}
			return p.NodeRegisterAck.AssignedNodeId, nil
		case *wsv1.WsFrame_Error:
			return "", fmt.Errorf("registration refused: %s (%d)", p.Error.Message, p.Error.Code)
		}
	}
}

// urlWithToken returns the URL with the token as a percent-encoded query parameter.
func urlWithToken(raw, token string) string {
	if token == "" {
		return raw
	}
	sep := "?"
	if strings.Contains(raw, "?") {
		sep = "&"
	}
	return raw + sep + "token=" + strings.ReplaceAll(url.QueryEscape(token), "+", "%20")
}

// namespaceOf extracts the namespace of a canonical id {name}//{type}::{namespace}@{node}.
func namespaceOf(actorID string) (string, error) {
	_, rest, ok := strings.Cut(actorID, "::")
	if ok {
		if at := strings.LastIndex(rest, "@"); at > 0 {
			return rest[:at], nil
		}
	}
	return "", fmt.Errorf("'%s' is not a canonical actor id (name//type::namespace@node)", actorID)
}

// jsonOf decodes a payload as JSON; text that is not JSON stays a string, empty is nil.
func jsonOf(payload []byte) any {
	if len(payload) == 0 {
		return nil
	}
	var value any
	if json.Unmarshal(payload, &value) != nil {
		return string(payload)
	}
	return value
}

func orDefault(value, fallback string) string {
	if value == "" {
		return fallback
	}
	return value
}

func mustDeadline(ctx context.Context) time.Time {
	deadline, _ := ctx.Deadline()
	return deadline
}
