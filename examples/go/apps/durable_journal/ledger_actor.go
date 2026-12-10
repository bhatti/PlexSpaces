// SPDX-License-Identifier: AGPL-3.0-or-later
// Durable journal (Go WASM): an order ledger that charges a payment gateway once per order
// (replay-safe side effect) and keeps an audit trail in the actor's own event log.

package main

import (
	"encoding/json"
	"fmt"

	"github.com/bhatti/PlexSpaces/sdks/go/plexspaces"
)

var host = plexspaces.NewHost()

// Ledger charges orders and records each charge in the actor's event log.
type Ledger struct {
	plexspaces.BaseActor

	// GatewayCalls counts real gateway calls: a replayed charge does not add to it.
	GatewayCalls int `json:"gateway_calls"`
}

func NewLedger() *Ledger {
	a := &Ledger{}
	a.SetSelf(a)
	return a
}

func (l *Ledger) Init(configJSON string) string {
	var config struct {
		ActorID string `json:"actor_id"`
	}
	_ = json.Unmarshal([]byte(configJSON), &config)
	if config.ActorID != "" {
		l.SetRuntimeMetadata(config.ActorID)
	}
	return ""
}

func (l *Ledger) Handle(from, msgType, payloadJSON string) string {
	switch msgType {
	case "charge":
		return l.charge(payloadJSON)
	case "history":
		return l.history(payloadJSON)
	case "compact":
		return l.compact(payloadJSON)
	case "status":
		return l.status()
	default:
		return marshal(map[string]any{"error": "unknown operation", "op": msgType})
	}
}

// charge calls the (simulated) gateway through a side effect, so a message replayed after a
// crash gets the journaled receipt instead of charging the customer again.
func (l *Ledger) charge(payloadJSON string) string {
	var req struct {
		OrderID string `json:"order_id"`
		Cents   int    `json:"cents"`
	}
	if err := json.Unmarshal([]byte(payloadJSON), &req); err != nil || req.OrderID == "" {
		return marshal(map[string]any{"error": "order_id required"})
	}
	receipt, err := host.Durability().RunSideEffect("gateway-charge", func() ([]byte, error) {
		l.GatewayCalls++
		return []byte(marshal(map[string]any{
			"charge_id": fmt.Sprintf("ch-%s", req.OrderID),
			"cents":     req.Cents,
		})), nil
	})
	if err != nil {
		return marshal(map[string]any{"error": err.Error()})
	}
	seq, err := host.Durability().Append("charged", receipt)
	if err != nil {
		return marshal(map[string]any{"error": err.Error()})
	}
	return marshal(map[string]any{
		"ok":            true,
		"sequence":      seq,
		"receipt":       json.RawMessage(receipt),
		"gateway_calls": l.GatewayCalls,
	})
}

func (l *Ledger) history(payloadJSON string) string {
	var req struct {
		From  uint64 `json:"from"`
		Limit uint32 `json:"limit"`
	}
	_ = json.Unmarshal([]byte(payloadJSON), &req)
	if req.Limit == 0 {
		req.Limit = 100
	}
	page, err := host.Durability().Read(req.From, req.Limit)
	if err != nil {
		return marshal(map[string]any{"error": err.Error()})
	}
	events := make([]map[string]any, 0, len(page.Events))
	for _, e := range page.Events {
		events = append(events, map[string]any{
			"sequence":   e.Sequence,
			"event_type": e.EventType,
			"data":       string(e.EventData),
		})
	}
	return marshal(map[string]any{"events": events, "next_sequence": page.NextSequence})
}

func (l *Ledger) compact(payloadJSON string) string {
	var req struct {
		Through uint64 `json:"through"`
	}
	if err := json.Unmarshal([]byte(payloadJSON), &req); err != nil {
		return marshal(map[string]any{"error": "invalid payload"})
	}
	deleted, err := host.Durability().Compact(req.Through)
	if err != nil {
		return marshal(map[string]any{"error": err.Error()})
	}
	return marshal(map[string]any{"deleted": deleted})
}

func (l *Ledger) status() string {
	last, err := host.Durability().LastSequence()
	if err != nil {
		return marshal(map[string]any{"error": err.Error()})
	}
	return marshal(map[string]any{
		"last_sequence": last,
		"is_replaying":  host.Durability().IsReplaying(),
		"gateway_calls": l.GatewayCalls,
	})
}

func marshal(v any) string {
	data, err := json.Marshal(v)
	if err != nil {
		return `{"error":"marshal failed"}`
	}
	return string(data)
}

func init() {
	plexspaces.Register(NewLedger())
}

func main() {}
