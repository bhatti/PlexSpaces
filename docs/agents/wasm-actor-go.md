# Recipe: write an actor in Go (WASM) and deploy it

**Goal:** a Go counter actor, compiled to WASM with TinyGo, deployed to a node and called over REST.

**Prerequisites:** a running node you started (see [deploy-an-app.md](deploy-an-app.md)); tools `tinygo`, `wasm-tools` (`cargo install wasm-tools`), `wasm-opt` (`brew install binaryen`), `jco` (`npm install -g @bytecodealliance/jco`), Go 1.25. Read [rules.md](rules.md).

**Copied from:** `examples/go/apps/weather_actor` (`weather_actor.go`, `build.sh`, `app-config.toml`, `weather_actor_test.go`) and the ask pattern of `examples/go/apps/chat_room/test.sh`. SDK source: `sdks/go/plexspaces`.

## Steps

1. Copy the skeleton and rename it.

```bash
cd examples/go/apps && mkdir my_counter
cp weather_actor/{app-config.toml,build.sh,go.mod,go.sum,undeploy.sh} my_counter/
cd my_counter
perl -pi -e 's/weather_actor/my_counter/g; s/weather-go-test/my-counter-app/g' build.sh go.mod undeploy.sh
```

2. Write `my_counter.go`. The runtime calls `Init` once and `Handle` per message; `msgType` is the `"op"` field of the request.

```go
// SPDX-License-Identifier: AGPL-3.0-or-later
package main

import (
	"encoding/json"
	"strconv"

	"github.com/bhatti/PlexSpaces/sdks/go/plexspaces"
)

var h = plexspaces.NewHost()

// Exported fields with json tags are saved between messages (see step 3).
type counterActor struct {
	plexspaces.BaseActor
	ActorID string `json:"actor_id"`
	Count   int    `json:"count"`
}

func newCounterActor() *counterActor {
	a := &counterActor{}
	a.SetSelf(a)
	return a
}

func (a *counterActor) Init(configJSON string) string {
	var cfg struct {
		ActorID string `json:"actor_id"`
	}
	if err := json.Unmarshal([]byte(configJSON), &cfg); err != nil {
		return "ERROR: " + err.Error() // a non-empty return means init failed
	}
	a.ActorID = cfg.ActorID
	return ""
}

func (a *counterActor) Handle(from, msgType, payloadJSON string) string {
	switch msgType {
	case "increment":
		var req struct{ Amount int `json:"amount"` }
		_ = json.Unmarshal([]byte(payloadJSON), &req)
		if req.Amount == 0 {
			req.Amount = 1
		}
		a.Count += req.Amount
		_ = h.KV().Put("last_count", strconv.Itoa(a.Count)) // host KV example
		out, _ := json.Marshal(map[string]int{"count": a.Count})
		return string(out)
	case "get":
		out, _ := json.Marshal(map[string]int{"count": a.Count})
		return string(out)
	default:
		return `{"error":"unknown operation: ` + msgType + `"}`
	}
}

func init() {
	router := plexspaces.NewActorRouter()
	router.Route("Counter", func() plexspaces.Actor { return newCounterActor() })
	plexspaces.Register(router)
}

func main() {}
```

3. State: a WASM instance is replaced after every message, so fields survive only through generated snapshot code. `build.sh` already runs `go run github.com/bhatti/PlexSpaces/sdks/go/cmd/plexspaces-statefile`, which writes `plexspaces_state_wasm.go`. Do not edit that file.

4. Edit `app-config.toml`: one child whose `actor_type` equals the `Route` name. Add the `keyvalue` facet because the actor calls `h.KV()`.

```toml
[supervisor]
strategy = "one_for_one"
max_restarts = 10
max_restart_window_seconds = 60

[[supervisor.children]]
name = "Counter"
actor_type = "Counter"
restart = "permanent"
shutdown_timeout_seconds = 10
behavior_kind = "GenServer"
facets = [
  { type = "virtual_actor", priority = 100, config = { idle_timeout = "10m", activation_strategy = "lazy" } },
  { type = "keyvalue", priority = 80 }
]
```

Add `{ type = "durability", priority = 90, config = { checkpoint_interval = 3 } }` to keep state across restarts.

5. Build, then deploy and call (zip format and flags: [deploy-an-app.md](deploy-an-app.md)).

```bash
./build.sh        # writes <repo>/target/examples/go/my_counter/my_counter.wasm
```

Call: `POST /api/v1/actors/my-counter-app/c1:Counter/ask?timeout=20` with body `{"op":"increment","amount":5}`.

`c1` is any instance name you choose: the `virtual_actor` facet in `app-config.toml` creates it on the first message. Without that facet the id is the child's own `name:actor_type`.


## Host calls for state (Go)

`h.KV().Put(key, value)`, `.Get(key)`, `.Delete(key)`, `.List(prefix)`, `.PutJSON`, `.GetJSON`; `h.NowMs()`; `h.Log("info", msg)`; `h.Send(to, msgType, payload)`; `h.Ask(to, msgType, payload, timeoutMs)`. More in `sdks/go/README.md`.

## Verify it worked

```bash
go test ./... -count=1        # unit test with stubs, no node needed (see test-an-actor.md)
./build.sh && ls ../../../../target/examples/go/my_counter/my_counter.wasm
```

`go test` passes with "no test files" until you add one. Create `my_counter_test.go` (copied from the pattern in `weather_actor_test.go`):

```go
package main

import (
	"strings"
	"testing"

	"github.com/bhatti/PlexSpaces/sdks/go/plexspaces"
)

func TestIncrement(t *testing.T) {
	plexspaces.ResetStubs()
	a := newCounterActor()
	a.Init(`{"actor_id":"x"}`)
	out := a.Handle("c", "increment", `{"amount":5}`)
	if !strings.Contains(out, `"count":5`) {
		t.Fatal(out)
	}
}
```

(Use the same import path as `weather_actor_test.go`. The `perl` rename in step 1 also rewrites the `weather_actor` paths in the build.sh adapter search list; that is harmless.)

After deploy, the ask returns `{"actor_id":"...","payload":{"count":5}}`. Read `payload`.

## Common errors

| Error | Cause | Fix |
|---|---|---|
| `tinygo not found`, `wasm-tools not found`, `WASI adapter not found` | Missing tools | Install them as listed above |
| Count resets to 0 every call | Fields not saved | Exported fields with `json` tags; let `build.sh` run the statefile tool |
| `Actor not found` | Path is `Type:name`, or type mismatch | Use `name:Type`; `Type` equals `actor_type` |
| `No spec for behavior class` | `Route` name differs from `actor_type` | Make them identical |
| KV call fails | `keyvalue` facet missing | Add it to the child's `facets` |
| `all fuel consumed` or out of memory | One call did too much work | Do less per message |
