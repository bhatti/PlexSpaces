# PlexSpaces Go SDK

TinyGo-oriented SDK for PlexSpaces WASM actors: implement the `Actor` interface, embed `BaseActor`, and use generated WIT imports for host calls.

The SDK also exposes a proto-first authoring metadata layer so Go stays aligned with the Rust, Python, and TypeScript SDKs:

- `DefineActor(...)`
- `GenServerActor(...)`
- `EventActor(...)`
- `FSMActor(...)`
- `FSMActorDef(factory, FSMOpts{States: [...], Initial: "...", Facets: [...]})` — FSM with explicit state list and initial state
- `WorkflowActorDefinition(...)`

Use these with `ActorRouter.RouteDefinition(...)` when you want explicit behavior/facet metadata without inventing a separate Go-specific API shape.

## Module layout

- **`plexspaces/`** — Actor API, host wrappers, router
- **`plexspaces/proto/`** — Generated Go types from Protocol Buffers (`make proto` / `make proto-go` at repo root)

Structured errors from the host can be parsed with **`HostError.ParseErrorDetail()`** when the message contains JSON aligned with `ErrorDetail`.

## Tier 1 Ergonomics Helpers

Convenience wrappers over the raw WIT host functions, available without extra imports.

### Actor state snapshots (`plexspaces-statefile`)

A WASM actor instance is replaced after every message, so an actor that embeds `BaseActor` keeps its
fields only if it defines `MarshalStateWASM`/`UnmarshalStateWASM`. `cmd/plexspaces-statefile` writes both
from the struct; run it in the actor package before `tinygo build`:

```bash
go run github.com/bhatti/PlexSpaces/sdks/go/cmd/plexspaces-statefile   # writes plexspaces_state_wasm.go
go run github.com/bhatti/PlexSpaces/sdks/go/cmd/plexspaces-statefile -n # check only, write nothing
```

Supported field types and limits: [polyglot guide](../../docs/polyglot.md) ("State persistence").
Reading is done by `StateDecode` and the `State*` helpers (`state_decode.go`).

### Process Groups

```go
// First member of a group (error if empty)
memberID, err := host.PG().First("svc:llm_router")
```

### KV JSON Helpers

```go
type Task struct { Seq int `json:"seq"`; Kind string `json:"kind"` }

// Write
if err := host.KV().PutJSON("task:1", Task{Seq: 1, Kind: "summarize"}); err != nil { ... }

// Read (ok=false when key is missing). In WASM builds dest must be a non-nil *string or
// *[]byte (stored JSON text, not validated) or a type with UnmarshalJSON; structs and maps
// return an error because encoding/json is unavailable there.
var t Task
ok, err := host.KV().GetJSON("task:1", &t)
```

### Metrics Helpers (on BaseActor)

```go
type MyActor struct { plexspaces.BaseActor }

func (a *MyActor) Handle(from, msgType, payload string) string {
    a.IncrCounter(host, "requests_processed")
    a.IncrCounters(host, map[string]int{"cache_hits": 5, "cache_misses": 2})
    // ...
}
```

### EventLog

Monotonic append-only log backed by KV. Embed in actor state (JSON-serializable). Multiple consumers track independent cursors.

```go
type State struct {
    Log plexspaces.EventLog `json:"log"`
}

// Append
seq, err := state.Log.Append(host, "audit:", map[string]any{"action": "login"})

// Poll (idempotent per consumer)
events, cursor, err := state.Log.Poll(host, "audit:", "consumer-1", 20)
```

### Durability (`host.Durability()`)

The actor's own durable event log and replay-safe side effects (WIT `host-durability`). Host
errors keep their stable prefixes (`not-configured`, `invalid-argument`, `limit-exceeded`,
`conflict`, `storage`, `side-effect-failed`, `side-effect-diverged`) and arrive as `*HostError`.

| Method | Purpose |
|--------|---------|
| `Append(eventType, data)` / `AppendBatch(events)` | Journal one event / up to 100 atomically; returns the last sequence (no-op while replaying) |
| `Read(fromSequence, limit)` | One page as `*JournalReadResponse` (`Events`, `NextSequence`; 0 = end) |
| `LastSequence()` / `Compact(through)` | Newest sequence (0 = empty) / delete through a sequence, returns the count |
| `IsReplaying()` | True while the journal is replayed after a crash |
| `SideEffectLookup` / `SideEffectRecord` / `SideEffectRecordFailure` | The two-phase side-effect calls |
| `RunSideEffect(name, fn)` | Runs `fn` at most once across replays (lookup, run, record) |

```go
d := plexspaces.NewHost().Durability()
receipt, err := d.RunSideEffect("charge", func() ([]byte, error) {
    return chargeCard() // not re-run when the message is replayed
})
page, err := d.Read(1, 100)
```

See [docs/sdk.md](../../docs/sdk.md) for the replay semantics.

### Background tasks (`host.Tasks()`)

Durable work run by the workers of an elastic pool, in the actor's own tenant and namespace
(WIT `host-tasks`; the queue must be configured in `runtime.tasks`). Host errors arrive as
`*HostError` with the host's text.

```go
tasks := plexspaces.NewHost().Tasks()
id, err := tasks.Submit("jobs", "resize", payload, plexspaces.SubmitOptions{
    IdempotencyKey: "order-42", Delay: 5 * time.Second, // optional; delay at most 7 days
})
rec, err := tasks.Get(id) // rec.Status, rec.Attempts, rec.Result once finished
err = tasks.Cancel(id)    // only before it starts
```

Under test the stub keeps tasks PENDING; `SetStubTaskStatus` moves one on.

### Object Registry

Service registration and discovery via the host registry surface. All wire encoding is handled by the SDK (proto-first, no JSON); the proto schema is `proto/plexspaces/v1/registry/object_registry.proto`.

```go
// Register this actor as a named service
err := host.Registry().Register(plexspaces.ObjectRegistration{
    ObjectID:       cfg.ActorID,
    ObjectType:     "actor",
    ObjectCategory: "worker",
    GRPCAddress:    "http://node:8080",
    Capabilities:   []string{"persistent"},
    Labels:         []string{"env=prod"},
})

// Look up by object ID
reg, err := host.Registry().Lookup("some-actor-id", plexspaces.ObjectType.ACTOR, "", "")

// Look up by alias
reg, err := host.Registry().LookupByAlias("my-service-alias")

// Every actor of a given type: follows NextPageToken (0 = default page limit of 100)
regs, err := host.Registry().DiscoverAll(plexspaces.DiscoverOptions{
    ObjectType:   plexspaces.ObjectType.ACTOR,
    HealthStatus: "healthy",
}, 0)

// One page; HasMore says the result is incomplete
page, err := host.Registry().Discover(plexspaces.DiscoverOptions{
    ObjectType: plexspaces.ObjectType.ACTOR,
    PageSize:   50,
})
// page.Registrations, page.HasMore, page.NextPageToken, page.TotalCount
next, err := host.Registry().Discover(plexspaces.DiscoverOptions{
    ObjectType: plexspaces.ObjectType.ACTOR,
    PageSize:   50,
    PageToken:  page.NextPageToken,
})

// Send heartbeat to refresh liveness
err = host.Registry().Heartbeat(cfg.ActorID, plexspaces.ObjectType.ACTOR, "", "")
```

**Object types**: `ObjectRegistration.ObjectType` is the lowercase name `actor`, `tuplespace`, `service`, `vm`,
`application`, `workflow`, `node`, `process_group`, or the exact proto name (`OBJECT_TYPE_ACTOR`, ...); nothing
else (`ACTOR` is rejected). `Register`, `Unregister`, `Lookup` and `Heartbeat` return an error before calling the
host when it is empty or unknown (`ObjectType.*` constant 0 is rejected too); `DiscoverOptions.ObjectType == 0`
means no type filter.

**Health filters**: `DiscoverOptions.HealthStatus` and `HealthStatuses` take `healthy`, `degraded`, `dead`,
`starting`, `stopping`, `unknown` or the exact `HEALTH_STATUS_*` names; a registration matches if its status is in
the union.

**Paging**: `Discover` returns one `DiscoverPage`. The host caps a page (100 by default, 1000 at most; `PageSize`
0 selects the default), so a page with `HasMore` set holds only part of the matches. `DiscoverAll` follows
`NextPageToken` and returns an error instead of a truncated list when more than `maxPages` pages remain;
`DiscoverOptions.PageToken` must be empty for it.

`ObjectRegistration.CreatedAt`, `UpdatedAt` and `LastHeartbeat` are not decoded from the wire yet and are always
zero. The wire bytes are pinned against the Python and TypeScript SDKs by `sdks/testdata/registry_golden.json`;
native builds use the in-memory registry stub in `host_stubs_registry.go`, which keys by tenant, namespace, type and
id and pages like the host.

`ApplicationStatus` (from `Host.ApplicationGetStatus`) carries the application id, name, `TenantID`, version, status
name, `Namespace`, `Metrics` (with `SupervisorCount`; nil when absent), `Error` and the node. The protobuf parser
(`application_status_proto_wire.go`) has no build tag, so `go test` runs it against
`sdks/testdata/application_status_golden.json`, which the Rust host verifies against prost and the Python and
TypeScript SDKs decode too. A truncated field ends the decode with the fields before it kept, never an error.

**Tenant isolation**: `tenant_id` is injected by the host from the deployment context (JWT for API
deploys, or `tenant_id` in `app-config.toml` for file-copy deploys). Any `tenant_id` passed by the
actor code is silently overridden. `namespace` may be supplied; empty string falls back to the
application's default namespace.

## Documentation

- [docs/sdk.md](../../docs/sdk.md) — Go SDK section and cross-language notes
- [docs/polyglot.md](../../docs/polyglot.md) — WASM build and WIT

## Tests

From the repository root:

```bash
make test   # includes go test ./... under sdks/go
```

Or locally:

```bash
cd sdks/go && go test ./...
```

## License

AGPL-3.0-or-later
