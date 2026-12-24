# PlexSpaces Usage Recipes

Short "how do I..." answers. Each recipe is a verified snippet or a link to a working example.
Terms are in [concepts](concepts.md). For the runtime in depth read [actor-system](actor-system.md). For ideas by problem see [use-cases](use-cases.md).
Written for beginners and AI coding agents.

## Contents

1. [Rules that apply to every recipe](#1-rules-that-apply-to-every-recipe)
2. [Run a node](#2-run-a-node)
3. [Spawn an actor and call it](#3-spawn-an-actor-and-call-it)
4. [Call an actor over REST](#4-call-an-actor-over-rest)
5. [Supervise actors](#5-supervise-actors)
6. [Persist state](#6-persist-state)
7. [Schedule a timer or reminder](#7-schedule-a-timer-or-reminder)
8. [Share data: TupleSpace, key-value, process groups](#8-share-data-tuplespace-key-value-process-groups)
9. [Run work in parallel: shard groups](#9-run-work-in-parallel-shard-groups)
10. [Write an actor in Go, Python or TypeScript](#10-write-an-actor-in-go-python-or-typescript)
11. [Deploy an application](#11-deploy-an-application)
12. [Test an actor](#12-test-an-actor)
13. [Handle errors](#13-handle-errors)

---

## 1. Rules that apply to every recipe

1. Always pass a tenant and namespace: `RequestContext::new_without_auth("my-tenant".into(), "demo".into())`. Never use `RequestContext::system_admin()`.
2. `tell` and `ask` take the context first: `actor_ref.tell(&ctx, msg)`, `actor_ref.ask(&ctx, msg, timeout)`.
3. Build messages with `call_message(json!({...}))` (for `ask`) and `cast_message(json!({...}))` (for `tell`). Never build `Message { .. }` by hand.
4. Define actors with annotations (`#[gen_server_actor]` and `#[plexspaces_handlers]`). Do not implement the `Actor` trait by hand.
5. Spawn with `spawn`, `spawn_with_facets` or `spawn_with_storage`. Do not call the actor factory.
6. Do not wait in tests with `sleep`. Wait on a reply or a channel.

Rust imports for the snippets: `use plexspaces_sdk::{...}` (the SDK re-exports the core types, so one dependency is enough).

---

## 2. Run a node

Command line (gRPC, REST, WebSocket and dashboard share port 8000 by default):

```bash
# Development: no auth. Listen on loopback unless you also set
# PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1.
export PLEXSPACES_DISABLE_AUTH=1
plexspaces start --node-id node1 --listen-addr 127.0.0.1:8000
plexspaces status --node localhost:8000
```

Docker: `docker run -p 8000:8000 plexobject/plexspaces:latest`.

Embedded in Rust, for tests and single-binary apps:

```rust
use plexspaces_sdk::NodeBuilder;

let node = NodeBuilder::new("node-1").with_clustering_enabled(false).build_started().await;
let locator = node.service_locator();
// ... spawn actors ...
node.shutdown(std::time::Duration::from_secs(5)).await?;
```

More: [installation](installation.md), [cli](cli.md), [getting-started](getting-started.md).

---

## 3. Spawn an actor and call it

A counter, adapted from `examples/rust/embedded/bank_account`:

```rust
use plexspaces_sdk::{
    gen_server_actor, json, plexspaces_handlers, spawn, ActorContext, BehaviorError,
    GenServerRef, Message, NodeBuilder, RequestContext, RequestContextExt, Value,
};

#[gen_server_actor]
struct Counter { count: i64 }

#[plexspaces_handlers(gen_server)]
impl Counter {
    // The handler name is the operation callers send.
    #[handler("increment")]
    async fn increment(&mut self, _ctx: &ActorContext, _msg: &Message)
        -> Result<Value, BehaviorError> {
        self.count += 1;
        Ok(json!({ "count": self.count }))
    }
}

let node = NodeBuilder::new("node-1").with_clustering_enabled(false).build_started().await;
let ctx = RequestContext::new_without_auth("my-tenant".into(), "demo".into());
let counter_ref = spawn(&ctx, node.service_locator(), "counter-1", "demo", Counter { count: 0 }).await?;

// Typed call (ask under the hood):
let counter = GenServerRef::new(counter_ref.clone());
let reply: Value = counter.call(&ctx, "increment", &json!({})).await?;

// Fire and forget:
counter.cast(&ctx, "increment", &json!({})).await?;
```

Raw `ActorRef` calls:

```rust
use plexspaces_sdk::{call_message, cast_message};
use std::time::Duration;

let reply = counter_ref.ask(&ctx, call_message(json!({ "action": "get" })), Duration::from_secs(5)).await?;
let value: serde_json::Value = serde_json::from_slice(&reply.payload)?;
counter_ref.tell(&ctx, cast_message(json!({ "event": "tick" }))).await?;
```

- `#[handler("op")]` is request-reply. `#[handler("op", cast)]` is fire-and-forget.
- Other behaviors: `#[event_actor]`, `#[fsm_actor]`, `#[workflow_actor]`. See the table in [concepts](concepts.md#behavior).
- Facets by annotation: `#[gen_server_actor(facets = ["virtual_actor"])]`, then use `spawn`.

Deep dive: [actor-system](actor-system.md#5-spawning).

---

## 4. Call an actor over REST

Works for Rust and WASM actors. Replace the namespace and target with yours.

```bash
# Ask (GET): query parameters become the payload
curl "http://localhost:8000/api/v1/actors/demo/counter-1:gen_server?action=get"

# Tell (POST): fire and forget
curl -X POST "http://localhost:8000/api/v1/actors/demo/counter-1:gen_server" \
  -H "Content-Type: application/json" -d '{"action":"increment"}'

# Ask with a body
curl -X POST "http://localhost:8000/api/v1/actors/demo/counter-1:gen_server/ask" \
  -H "Content-Type: application/json" -d '{"action":"get"}'
```

The target segment is `name:actor_type` (one instance; wakes a virtual actor), a bare `actor_type` (a random live instance), or a canonical id. With authentication on, add `Authorization: Bearer <jwt>`. With it off, add `x-tenant-id: my-tenant`. Add `?timeout=<seconds>` (1 to 3600) to an ask. Full flow: [architecture](architecture.md#4-request-flows). Create a token with `plexspaces jwt-create` (see [security](security.md)).

---

## 5. Supervise actors

In an application, declare a tree in `app-config.toml` (from `examples/rust/apps/calculator`):

```toml
[supervisor]
strategy = "one_for_one"          # or one_for_all, rest_for_one
max_restarts = 10
max_restart_window_seconds = 60

[[supervisor.children]]
name = "calculator"
actor_type = "calculator_wasm"
restart = "permanent"             # or transient, temporary
shutdown_timeout_seconds = 10
behavior_kind = "GenServer"
```

In Rust code, build a `Supervisor` and `add_child(ChildSpec)`; use `link` and `monitor` for pairwise failure signals. Details and restart rules: [actor-system](actor-system.md#6-supervision-crashes-restarts-links-monitors). Example with links and monitors: [ai_monitor_link_supervision](../examples/rust/apps/ai_monitor_link_supervision/README.md).

---

## 6. Persist state

**Rust.** Add the `durability` facet and spawn with a journal storage (`examples/rust/embedded/bank_account`):

```rust
use plexspaces_sdk::{spawn_with_storage, JournalStorage, SqliteJournalStorage};
use std::sync::Arc;

#[gen_server_actor(facets = ["durability"])]
struct BankAccount { /* fields */ }

let storage: Arc<dyn JournalStorage> = Arc::new(SqliteJournalStorage::new(":memory:").await?);
let account = spawn_with_storage(&ctx, node.service_locator(), "account-123", "accounts",
                                 BankAccount::new("account-123"), storage).await?;
```

Use a file path instead of `:memory:` to survive restarts. Handlers must be safe to repeat, because a message in flight at a crash is replayed.

**Python.** Mark fields with `state()`. They are saved and restored (`examples/python/apps/bank_account`):

```python
from plexspaces import actor, state, handler

@actor(facets=["durability"])
class BankAccount:
    balance: int = state(default=0)

    @handler("deposit")
    def deposit(self, amount: int = 0) -> dict:
        self.balance += amount
        return {"status": "ok", "balance": self.balance}
```

For WASM actors, durability is switched on with `durability_enabled` in the release config or `WasmConfig`. Go and TypeScript: see [durability](durability.md) and the Go example [durable_journal](../examples/go/apps/durable_journal/README.md).

**Many entities.** Add `virtual_actor` so idle actors leave memory. **Long processes with steps:** use `#[workflow_actor]` ([order_processing](../examples/rust/embedded/order_processing/README.md)).

---

## 7. Schedule a timer or reminder

| Need | Use | Survives restart |
|---|---|---|
| Idle timeout, heartbeat, retry delay | `timer` facet | No |
| Billing, SLA, scheduled task | `reminder` facet | Yes, fires at least once while deactivated too |
| WASM: message to self after a delay | `host.send_after(delay_ms, msg_type, payload)` | No |
| WASM: durable wake-up | `host.alarm.set_in(delay_ms)`. The actor gets a `__alarm__` message | Yes |

Rust timer (from `examples/rust/embedded/timers`). Declare `facets = ["timer"]`, spawn with `spawn`, then register timers on the actor's facet:

```rust
use plexspaces_sdk::TimerFacet;
use std::time::Duration;

let container = node.service_locator().facet_manager().await
    .ok_or_else(|| anyhow::anyhow!("no facet manager"))?
    .facet_container_for_actor(&ctx, actor_id.as_str()).await
    .ok_or_else(|| anyhow::anyhow!("no facets"))?;
let guard = container.read().await;
let timer_arc = guard.get_facet("timer").ok_or_else(|| anyhow::anyhow!("no timer"))?;
let timer_guard = timer_arc.read().await;
let timer = timer_guard.as_any().downcast_ref::<TimerFacet>().ok_or_else(|| anyhow::anyhow!("not a timer"))?;

timer.register_once("idle_timeout", Duration::from_secs(30)).await?;
timer.register_periodic("heartbeat", Duration::from_secs(5)).await?;
```

The actor receives a `timer_fired` message whose payload is the timer name. Handle it with `#[handler("timer_fired", cast)]`. Reminders: [reminders example](../examples/rust/embedded/reminders/README.md) (handler `ReminderFired`). Python alarms: [alarms_api](../examples/python/apps/alarms_api/README.md).

---

## 8. Share data: TupleSpace, key-value, process groups

WASM actors use the `host` object (same shape in all three languages, see [sdk](sdk.md)):

```python
from plexspaces import host

# TupleSpace: write, read (keeps), take (removes). None is a wildcard.
host.ts.write(["order", "o-1", "pending"])
t = host.ts.take(["order", None, "pending"])      # a tuple or None
all_pending = host.ts.read_all(["order", None, "pending"])

# Key-value store (per tenant)
host.kv.put_json("cart:u1", {"items": 3})
cart = host.kv.get_json("cart:u1")

# Process group: pub-sub to every member
host.process_groups.broadcast("workers", "tasks_ready", {"num_tasks": 10})
```

| Language | TupleSpace | Key-value |
|---|---|---|
| Python | `host.ts.write/take/read/read_all` | `host.kv.put_json/get_json` |
| TypeScript | `host.ts.write/take/read/readAll` | `host.kv.putJson/getJson` |
| Go | `host.TS().Write/Take/Read/ReadAll` | `host.KV().PutJSON/GetJSON` |

Rust native actors reach the TupleSpace through `ActorContext::get_tuplespace()`. Work-queue example: [web_crawl (Go)](../examples/go/apps/web_crawl/README.md). Blackboard and voting: [multi_agent_coordination](../examples/python/apps/multi_agent_coordination/README.md). Locks: `host.locks`. Blobs: `host.blob`. Outbound HTTP (for LLM calls): `host.http` with a named service link, see [services](services.md).

---

## 9. Run work in parallel: shard groups

Create N shards of one actor type, then broadcast, scatter-gather, reduce or barrier across them. Operations and rules: [actor-system](actor-system.md#9-messaging-extras). Typed clients in all four languages: [sdk](sdk.md) (section on shard-group APIs). Examples: [event_analytics](../examples/rust/embedded/event_analytics/README.md) (hash routing), [parallel_ai_inference](../examples/python/apps/parallel_ai_inference/README.md) (collectives).

---

## 10. Write an actor in Go, Python or TypeScript

Python (`examples/python/apps/bank_account/account_actor.py`): `@actor`, `@handler("name")`, `@init_handler`.

```python
from plexspaces import actor, state, handler, init_handler

@actor
class Greeter:
    greetings: int = state(default=0)

    @handler("hello")
    def hello(self, name: str = "world") -> dict:
        self.greetings += 1
        return {"message": f"hello {name}", "count": self.greetings}
```

TypeScript (`examples/typescript/apps/bank_account/account_actor.ts`): extend `PlexSpacesActor`. A method named `onDeposit` handles message type `deposit`.

```typescript
import { ActorRouter, PlexSpacesActor } from "@plexspaces/sdk";

class Greeter extends PlexSpacesActor<{ count: number }> {
  getDefaultState() { return { count: 0 }; }
  protected onHello(payload: Record<string, unknown>) {
    this.state.count += 1;
    return { success: true, count: this.state.count };
  }
}
const router = new ActorRouter({ greeter_wasm: () => new Greeter() });
export const actor = {
  init: (c: string) => router.init(c),
  handle: (from: string, t: string, p: string) => router.handle(from, t, p),
  getState: () => router.getState(),
  setState: (s: string) => router.setState(s),
};
```

Go (`examples/go/apps/weather_actor/weather_actor.go`): embed `plexspaces.BaseActor`, implement `Init` and `Handle`, register a router.

```go
type greeter struct{ plexspaces.BaseActor }

func (a *greeter) Init(configJSON string) string { return "" }
func (a *greeter) Handle(from, msgType, payloadJSON string) string {
	if msgType == "hello" { return `{"message":"hello"}` }
	return `{"error":"unknown message type"}`
}

func init() {
	router := plexspaces.NewActorRouter()
	router.Route("greeter", func() plexspaces.Actor { g := &greeter{}; g.SetSelf(g); return g })
	plexspaces.Register(router)
}
func main() {}
```

Build each example with its `build.sh` (Go needs TinyGo and `wasm-tools`; Python uses `plexspaces-py build`; TypeScript needs `jco`). Language guides: [sdk](sdk.md), [polyglot](polyglot.md), [wit-design](wit-design.md).

---

## 11. Deploy an application

Files: the WASM component and an `app-config.toml` (keys: [wasm-deployment](wasm-deployment.md#app-configtoml-keys)).

```bash
plexspaces deploy --node localhost:8000 --app-id my-app --wasm my_app.wasm --config app-config.toml
plexspaces list --node localhost:8000
plexspaces undeploy --node localhost:8000 --app-id my-app
```

With authentication on, set `PLEXSPACES_TOKEN`. The tenant comes from the token, never from the file. Then call the actors with the REST recipe in section 4, using the application id as the namespace when the file has no `[namespace]`. All options: [cli](cli.md).

---

## 12. Test an actor

- Rust: spawn on an embedded node (section 2), then `call` or `ask` and assert on the reply. `cargo test -p <crate> --lib` runs one crate.
- Go: call `Init` and `Handle` directly with stubbed host functions (`plexspaces.ResetStubs()`), as in `weather_actor_test.go`. No node needed.
- Do not sleep. Wait on a reply, a channel, or use `tokio::time::advance` with a paused clock.
- Each WASM example has a `test.sh` that deploys and exercises it against a running node.

More: [testing](testing.md).

---

## 13. Handle errors

| Situation | What you see | What to do |
|---|---|---|
| Handler returns an error | Caller gets an error reply at once. The actor keeps running | Return a clear error value |
| Handler panics or a WASM guest traps | The instance ends. The supervisor restarts it | Make handlers safe to repeat if durable |
| Ask is not answered in time | Timeout error. Default 30 s, set `PLEXSPACES_ASK_TIMEOUT_MS` | Raise the timeout or fix the slow handler |
| Mailbox is full | `MailboxFull` on `tell` | Slow down: `tell_reliable` also returns `MailboxFull` for a local actor (it only stores for unreachable remote nodes) |
| Caller is in another tenant | Refused | Use the right `RequestContext` |
| Actor not found | Not-found error | Check name, namespace, tenant. Virtual actors need `name:actor_type` |

More: [actor-system](actor-system.md#10-common-mistakes).

---

Next: [use-cases](use-cases.md), [sdk](sdk.md), [architecture](architecture.md).
