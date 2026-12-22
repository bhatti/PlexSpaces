# PlexSpaces Go SDK

SDK for WASM actors written in Go (TinyGo): implement the `Actor` interface, embed `BaseActor`, and call the host through `host.*`. Module: `github.com/bhatti/PlexSpaces/sdks/go` (apps use a `replace` to `sdks/go`, see `examples/go/apps/chat_room/go.mod`). Step by step: [recipe](../../docs/agents/wasm-actor-go.md). Overview of all SDKs: [docs/sdk.md](../../docs/sdk.md), WASM model: [polyglot](../../docs/polyglot.md).

```mermaid
flowchart LR
    A["Your actor (BaseActor)"] --> B["ActorRouter"]
    B --> C["host.* wrappers"]
    C --> D["WIT host functions (actor-world)"]
    D --> E["PlexSpaces node"]
```

## Layout

| Path | Contents |
|---|---|
| `plexspaces/` | Actor API, router, host wrappers (`KV()`, `PG()`, `Durability()`, `Tasks()`, `Registry()`), `EventLog` |
| `plexspaces/proto/` | Generated types (`make proto-go` at the repo root) |
| `cmd/plexspaces-statefile` | Generates `MarshalStateWASM` / `UnmarshalStateWASM` for your actor struct |

Authoring metadata matches the other SDKs: `DefineActor`, `GenServerActor`, `EventActor`, `FSMActor`, `FSMActorDef(factory, FSMOpts{States, Initial, Facets})`, `WorkflowActorDefinition`; register them with `ActorRouter.RouteDefinition`.

## State survives only through generated snapshots

A WASM actor instance is replaced after every message, so fields persist only if the struct has `MarshalStateWASM` / `UnmarshalStateWASM`. Run the generator in the actor package before `tinygo build` (the example `build.sh` files already do):

```bash
go run github.com/bhatti/PlexSpaces/sdks/go/cmd/plexspaces-statefile      # writes plexspaces_state_wasm.go
go run github.com/bhatti/PlexSpaces/sdks/go/cmd/plexspaces-statefile -n   # check only
```

Supported field types: [polyglot](../../docs/polyglot.md) ("State persistence"). Use exported fields with `json` tags.

## Host helpers

```go
memberID, err := host.PG().First("svc:llm_router")              // first process-group member
err = host.KV().PutJSON("task:1", Task{Seq: 1})                 // WASM: dest of GetJSON must be *string, *[]byte or have UnmarshalJSON
a.IncrCounter(host, "requests_processed")                       // on BaseActor
seq, err := state.Log.Append(host, "audit:", map[string]any{"action": "login"}) // EventLog, cursor per consumer
```

| Surface | What it does |
|---|---|
| `host.Durability()` | Own event log (`Append`, `Read`, `Compact`, `IsReplaying`) and `RunSideEffect(name, fn)`, which runs `fn` at most once across replays |
| `host.Tasks()` | Durable background tasks (`Submit`, `Get`, `Cancel`); queue must be configured in `runtime.tasks` |
| `host.Registry()` | Object registry: `Register`, `Lookup`, `LookupByAlias`, `Discover`, `DiscoverAll`, `Heartbeat` |

Details, error prefixes and replay semantics: [docs/sdk.md](../../docs/sdk.md#hostdurability--hostdurability--event-log-and-replay-safe-side-effects). Registry notes: `tenant_id` is set by the host from the deployment; one `Discover` page is at most 1000 registrations (default 100, `HasMore` says it is partial); `DiscoverAll` follows page tokens. Host errors arrive as `*HostError`.

Thin-node client: `WsThinClient` (`plexspaces/ws_thin_client.go`) uses the same wire format as the TypeScript one; see [websocket](../../docs/websocket.md).

## Build and deploy

Needs `tinygo`, `wasm-tools`, `wasm-opt` (binaryen) and `jco`. Example: `examples/go/apps/weather_actor/build.sh`. Deploy: [deploy-an-app](../../docs/agents/deploy-an-app.md).

## Tests

`cd sdks/go && go test ./...` (also run by `make test`). Native builds use in-memory stubs of the host (`host_stubs*.go`); `sdks/testdata/*.json` pins wire bytes shared with the Python, TypeScript and Rust SDKs.

License: AGPL-3.0-or-later.
