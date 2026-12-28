# WASM Deployment

This page shows how to build a WASM actor, package it, deploy it to a node over REST, configure it with `app-config.toml`, run it on several nodes, and undeploy it.
Writing the actor is covered in [polyglot](polyglot.md) and [sdk](sdk.md); the CLI flags are in [cli](cli.md).

## Contents

1. [The deploy flow](#1-the-deploy-flow)
2. [Build](#2-build)
3. [Package](#3-package)
4. [Deploy](#4-deploy)
5. [app-config.toml keys](#app-configtoml-keys)
6. [Multi-node deployment](#multi-node-deployment)
7. [Persistence and auto-deploy](#7-persistence-and-auto-deploy)
8. [Undeploy](#8-undeploy)
9. [Supervision of deployed actors](#9-supervision-of-deployed-actors)
10. [Runtime behavior you should know](#10-runtime-behavior-you-should-know)
11. [Size limits and optimization](#size-limits-and-optimization)
12. [Troubleshooting](#12-troubleshooting)

---

## 1. The deploy flow

```mermaid
flowchart LR
    A["Build .wasm"] --> B["zip: .wasm + app-config.toml"]
    B --> C["POST /api/v1/applications/deploy"]
    C --> D["Node validates, loads, starts supervisor tree"]
    D --> E["Call actors: /api/v1/actors/..."]
    E --> F["DELETE /api/v1/applications/ID"]
```

A deployed **application** is one WASM module plus its config. Its `application_id` is its name, its namespace, and the key for status and undeploy. Actors in it get ids like `name//actor_type::application_id@node_id` ([actor-system](actor-system.md#2-identity-actorid-tenant-namespace)).

---

## 2. Build

| Language | Command (full steps in each example's `build.sh`) |
|---|---|
| Python | `plexspaces-py build calculator_actor.py -o calculator_actor.wasm --wit-dir wit/plexspaces-actor` |
| TypeScript | `npm run build`, then `jco componentize bundle.mjs --wit wit/plexspaces-actor -n actor-world -o actor.wasm --disable all` |
| Go | `go run github.com/bhatti/PlexSpaces/sdks/go/cmd/plexspaces-statefile`, `tinygo build -target=wasi`, then `wasm-tools component embed ... -w actor-world` and `wasm-tools component new --adapt wasi_snapshot_preview1=<adapter>` |
| Rust | `cargo build --release --target wasm32-wasip1`, then the same two `wasm-tools component` steps |

Tool installs: Python 3.12 venv + `pip install componentize-py`; `cargo install wasm-tools`; TinyGo from tinygo.org (it also needs `wasm-opt` from binaryen, e.g. `brew install binaryen`); the WASI adapter `wasi_snapshot_preview1.reactor.wasm` ships in `@bytecodealliance/jco/lib` (install with `npm install -g @bytecodealliance/jco`). Rules for what an actor may use: [polyglot](polyglot.md#7-known-limits). The result must be a component for the `actor-world` WIT world ([wit-design](wit-design.md)); a guest must not embed `plexspaces-node`, tokio or its own gRPC client, because the node provides those through host functions.

---

## 3. Package

The deploy takes one zip (`app_file`), like a WAR file:

```
app.zip
  my_actor.wasm        required: any top-level *.wasm
  app-config.toml      optional
  static/              optional: served at /apps/{tenant}/{application_id}/
```

```bash
zip -j /tmp/my-app.zip my_actor.wasm app-config.toml
```

Only a top-level `*.wasm`, the exact name `app-config.toml`, and `static/...` are read. Look-alikes (`./app-config.toml`, `x/app-config.toml`, `APP-CONFIG.TOML`) are ignored and cannot replace the config. Path traversal in any entry name is refused.

Server-side zip limits:

| Limit | Value | Result when exceeded |
|---|---|---|
| Upload (compressed) | 200 MB | Request refused |
| Inflated size of used entries | 200 MB total, counted as bytes actually inflated | `400` "Zip decompressed content exceeds 200 MB limit" |
| Entries in the zip | 10,000 | `400` |
| `app-config.toml` | 1 MiB | `400` |
| Deploys unpacking at once | 4 | `503` with `Retry-After: 5`; retry, it does not queue |

---

## 4. Deploy

### HTTP (recommended)

```bash
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=my-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/my-app.zip"
```

gRPC and HTTP share one port (default `8000`). With authentication on (`release-auth.yaml`, which `./scripts/server.sh` uses by default; the container image and `release.yaml` run with auth off), the header is required and the app is deployed under the tenant in the token. Make a dev token with `plexspaces jwt-create` or `scripts/gen-test-jwt.sh`; omit the header only when the node runs with auth off.

| Form field | Required | Meaning |
|---|---|---|
| `application_id` | yes | Letters, digits, `-`, `_`, `.`; at most 128 bytes. It is the application's name, namespace and undeploy key |
| `app_file` | yes | The zip above |
| `version` | no | Defaults to `1.0.0` |
| `behavior_kind` | no | Behavior of the generated default worker (for example `GenEvent`); only used when there is no `app-config.toml` |

Other fields (including `name`) are ignored; there is no separate namespace or config field. Success looks like:

```json
{ "success": true, "application_id": "my-app", "status": "APPLICATION_STATUS_RUNNING", "error": null }
```

**Which spec runs**
- With `app-config.toml` in the zip, the spec comes from it. An invalid file is rejected with `400` and the parse error. If it has no `[supervisor]`, the default supervisor is added. A `tenant_id` key is rejected (the tenant is the token's), and `static.mount` is ignored.
- Without it the node builds a default spec: type ACTIVE, auto start, 60 s graceful shutdown, one `one_for_one` supervisor (`max_restarts` 5) with a single permanent `worker` child. The child's `actor_type` is the application id lower-cased, with other characters replaced by `_`, plus `_wasm` (`calculator` becomes `calculator_wasm`). No service links, so `http-fetch` is refused for every link.

### CLI

```bash
plexspaces deploy --node localhost:8000 --app-id my-app --wasm my_actor.wasm --config app-config.toml
```

Up to 5 MiB goes over gRPC (`ApplicationDeployService/DeployApplication`); larger modules (up to 100 MB) are zipped and sent over HTTP automatically; above 100 MB the CLI refuses. Flags: [cli](cli.md#deploy-application). Set `PLEXSPACES_TOKEN` when auth is on.

### Call the deployed actor

```bash
curl -X POST "http://localhost:8000/api/v1/actors/my-app/calculator:default/ask?timeout=20" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"op":"add","operands":[10,5]}'
```

The path is `/api/v1/actors/{application_id}/{name}:{ActorType}[/ask]`. Name comes first, then the type (`calculator:default`; the reverse order answers "not found"). `/ask` waits for a reply; without it the message is fire-and-forget. `?timeout=<seconds>` extends the wait for long work. Replies come wrapped (`{"actor_id": ..., "payload": {...}}`); `payload` may itself be a JSON string.

### Try a working example

```bash
./scripts/server.sh                      # start a node from the repo root
cd examples/python/apps/calculator
./test.sh 8091                           # build, zip, deploy, call, assert (port is the first argument)
```

Every `examples/{go,python,typescript,rust}/apps/<name>/` has `build.sh`, `app-config.toml`, `test.sh` and `undeploy.sh`. The scripts share `examples/test-common.sh` (`deploy_app_to_nodes`, `render_app_config`, `wait_for_registry_membership`, `assert_node_metrics`).

---

## app-config.toml keys

One strict parser reads this file for the HTTP route, the CLI and the apps-directory loader. An unknown key anywhere is an error that names the key and its table. Unknown `strategy` or `restart` values list the accepted ones (case-insensitive). Numbers are range-checked (`0..=4294967295`). A facet that does not parse names the child and index; none is skipped.

A small file:

```toml
version = "1.0.0"
seed_nodes = ["node-a:8000", "node-b:8000"]    # host:port only, see Multi-node

[supervisor]
strategy = "one_for_one"
max_restarts = 10
max_restart_window_seconds = 60

[[supervisor.children]]
name = "account-alice"
actor_type = "bank_account_wasm"       # must match what the module registers
restart = "permanent"
behavior_kind = "GenServer"
facets = [
  { type = "virtual_actor", priority = 100, config = { idle_timeout = "1h", activation_strategy = "lazy" } },
  { type = "durability", priority = 90, config = { checkpoint_interval = 3 } },
]
```

| Table | Key | Type | Meaning |
|---|---|---|---|
| top level | `version` | string | Default `1.0.0` |
| top level | `tenant_id` | string | Apps-directory loader only; an error for API deploys |
| top level | `description` | string | Free text |
| top level | `seed_nodes` | array of `host:port` | Nodes to dial on deploy, `host:port` only. A tenant API deploy may name only addresses in the node's `runtime.security.application_seed_node_allowlist` ([security](security.md)); other callers are not restricted |
| top level | `dependencies` | array of strings | Same-tenant applications that start first |
| top level | `start_timeout_seconds` | integer | Limit for one start; 0 or unset means the default |
| top level | `shutdown_timeout_seconds` | integer | Own limit for stopping at node shutdown and undeploy (an undeploy request's `timeout` wins); capped at 3600 |
| top level | `env` | table of strings | Application environment variables |
| top level | `allowed_namespaces` | array of strings | Extra namespaces of the same tenant the code may message and spawn in. Explicit names only (`*` and empty are rejected) |
| top level | `required_service_links` | array of tables | Node-wide outbound links the guest may use via `http-fetch` ([services](services.md)) |
| top level | `static` | table | `mount`; ignored by the HTTP route |
| `[restart_policy]` | `max_restarts` | integer | Restarts of the whole application after its tree fails; 0 (default) never restarts |
| `[restart_policy]` | `window_seconds`, `backoff_seconds` | integer | Window (default 60, max 3600) and wait between stop and start (default 1, max 3600) |
| `[supervisor]` | `strategy` | string | `one_for_one` (default), `one_for_all`, `rest_for_one` |
| `[supervisor]` | `max_restarts`, `max_restart_window_seconds` | integer | Defaults 10 and 60 |
| `[[supervisor.children]]` | `name` (or `id`) | string | Instance name; one of the two is required |
| | `actor_type` | string | Behavior class the module dispatches on; required |
| | `role` | string | Default `worker`; picks the spec when several share one type |
| | `restart` | string | `permanent` (default), `transient`, `temporary` |
| | `shutdown_timeout_seconds` | integer | Unset means the supervisor maximum (40 s) |
| | `behavior_kind` | string | OTP-style label (`GenServer`, `GenEvent`, `Workflow`); metadata only, never a replacement for `actor_type` |
| | `args` | table | Passed to the actor; non-string values use their TOML text |
| | `facets` | array of tables | `type` (required), `priority` (default 50), `config` (values become strings). `{ type = "rbac", config = { roles = ["operator"] } }` limits who may message the actor to verified users holding one of the roles ([security](security.md#actor-roles-the-rbac-facet)) |
| `[[required_service_links]]` | `link_name`, `policy_template` | string | Link name (required) and optional policy |

`enabled`, `auto_start`, `type` and `metadata` belong to the release YAML, not this file, and are rejected here. An API deploy starts the application immediately. Facet types and what they do: [actor-system](actor-system.md#7-facets). Cross-namespace grants and the denied-send message: [security](security.md).

The CLI checks the file locally (1 MiB cap, UTF-8, regular file) before connecting, and fails when `--version` and the file's `version` differ.

---

## Multi-node deployment

An application whose shards use `from_registry` placement spreads actors over several nodes, so the module must be present on every node it can place a shard on.

```mermaid
flowchart TD
    D["Deploy script"] -->|"1: deploy"| W["Worker nodes"]
    D -->|"2: deploy last"| E["Entry node (leader)"]
    E -->|"seed_nodes host:port"| W
    E -->|"shard calls"| W
```

Rules (all from `examples/test-common.sh` and the failures it was written to prevent):

1. **Deploy to every node, entry node last.** `deploy_app_to_nodes app_id name zip entry other...` removes any old deployment, deploys to the others, then to the entry node, retrying each up to three times.
2. **`seed_nodes` must be `host:port` and, for API deploys, listed in the node's `application_seed_node_allowlist`** (exact string match). Anything else, including `http://host:port`, is refused with `403`/`PERMISSION_DENIED`. `render_app_config src dst node...` rewrites the key so the app connects to exactly the nodes you name.
3. **Wait until the registry sees every node** before sending shard work: `wait_for_registry_membership`.
4. **Pass the `role`** when several specs share one behavior class, or the node reports "No spec for behavior class ... matches role".
5. **Virtual actors** are created on the first message, so no pre-create step is needed; send to the canonical id ([sdk](sdk.md#leader-worker-multi-node-one-run)).
6. **Undeploy from every node** too; actors on a node you skipped keep running until idle passivation (30 min).

Scatter-gather broadcasts one query to every shard; it does not split a payload. Keep the query tiny and let each worker produce its own slice ([sdk](sdk.md#shard-groups)). Per-node counters are recorded with `application-metrics-add` and read with `application-get-status` on each node; the leader sums them (`ApplicationMetrics`: `actor_counts`, `message_count`, `error_count`, `counter_metrics`, latency totals).

---

## 7. Persistence and auto-deploy

On startup the node scans `wasm_apps_directory` (env `PLEXSPACES_WASM_APPS_DIR`, default `${base_dir}/apps`, or `runtime.wasm_apps_directory` in the release YAML) and deploys what it finds:

```
{wasm_apps_directory}/
  acme/                      # tenant
    payment-handler/         # application id
      app.wasm               # required
      app-config.toml   # optional
```

- Names must be `[A-Za-z0-9._-]`, at most 128 bytes; hidden and symlinked directories are skipped. A flat layout without the tenant directory is not read.
- A spec whose `tenant_id` differs from its tenant directory is skipped with an error. A bad application is logged and skipped; the node still starts.
- To persist API deploys, set `PLEXSPACES_SAVE_WASM_APPS=1` (off by default; there is no YAML key). Files are written atomically under the deploying tenant. Use a real deployment pipeline in production.
- Persisted specs are written with a TOML serializer, so a version or seed node cannot inject keys.

More: [installation](installation.md#wasm-applications-auto-deploy-and-persistence) and [security](security.md#persisted-applications).

---

## 8. Undeploy

```bash
curl -X DELETE -H "Authorization: Bearer $TOKEN" http://localhost:8000/api/v1/applications/my-app
plexspaces undeploy --node localhost:8000 --app-id my-app
```

Undeploy uses the `application_id`, affects the caller's tenant only, stops live actors (freeing their actor-cap slots), and removes `<wasm_apps_directory>/<tenant>/<application_id>/`. It answers `404` when the tenant has no such application. Another tenant's application of the same id is untouched.

---

## 9. Supervision of deployed actors

Every application runs under a supervisor tree. A crashed child is restarted from a factory that rebuilds it with the same identity, so a restart gives a fresh instance (`init`, then journal replay when durability is on).

| Strategy | Restarts | Use for |
|---|---|---|
| `one_for_one` | Only the failed actor | Independent workers |
| `one_for_all` | All children | Tightly coupled actors |
| `rest_for_one` | The failed one and those started after it | Dependency chains |

Actor ids follow `name//actor_type::namespace@node_id`, for example `worker-1//my_worker::my-app@node-1`. `name` and `actor_type` come from the child spec; the node adds namespace (the application id) and node id. Use a lowercase slug for `actor_type`. Supervision rules in general: [actor-system](actor-system.md#6-supervision-crashes-restarts-links-monitors).

---

## 10. Runtime behavior you should know

### Actor instance lifecycle (wasmtime Component Model)

- One component instance and one Store per actor for its whole life. `init` runs once at birth; each message is one guest call on the same instance, so guest memory persists and a message pays no new-store or interpreter start-up cost. Numbers: [wasm-performance](wasm-performance.md).
- A guest `Err` is an ordinary failure; the actor continues. A trap (out of fuel, out of memory, `unreachable`) is `WasmError::GuestTrapped`: the actor is poisoned and its supervisor restarts it. A non-durable guest loses in-memory state on a trap.
- Fuel is a per-message budget (default 10 billion units), refilled before each call. `max_execution_time` bounds a call in wall-clock time, host calls included (counted in `plexspaces_wasm_call_timeouts_total`).
- `get-state` and `set-state` are for checkpoints, durable recovery and migration. State snapshots are raw bytes, typically JSON or a protobuf message. `NaN` and `Infinity` in state are sanitized and restored for you. Metrics: `plexspaces_wasm_get_state_total`, `plexspaces_wasm_set_state_total`, `plexspaces_wasm_state_size_bytes`. See [durability](durability.md).
- A global semaphore (`WasmConfig.max_concurrent_instantiations`) limits simultaneous instantiations, so a spawn burst cannot exhaust CPU or memory. Messages to one actor queue in its mailbox.
- Modules are compiled once per node start and cached by content hash (measured: Rust 18 ms, Go 64 ms, TypeScript and Python about 0.7 s).

### Actor-to-actor ask

`host.ask(target_id, msg_type, payload, timeout_ms)` creates a temporary sender actor and a reply waiter, routes `req-{ULID}` to the target, and returns the target's `res-{ULID}` reply. Floats in replies stay JSON numbers. To trace a flow set `RUST_LOG=plexspaces_application=debug,plexspaces_actor::actor_registry=debug`.

### TupleSpace (host.ts / host-ts interface) for WASM

`host.ts.write` / `host.TS().Write` and `read`, `take`, `read-all` send protobuf request bytes; the runtime decodes once and uses the same TupleSpace as native code. Prefer tuplespace writes for fire-and-forget event or audit streams; they avoid reentrancy issues that can occur when a guest calls the key-value backend during message handling.

### Elastic pool (WASM host)

`pool-checkout(pool-name, timeout-ms)` returns a protobuf `plexspaces.pool.v1.ActorHandle`; `pool-checkin(pool-name, actor-id, checkout-id, healthy)`; `pool-get-metrics(pool-name)` returns `PoolMetrics`. Pools are the templates under `runtime.pools` ([installation](installation.md#worker-pools)), created in the guest's tenant and namespace on first checkout. Example: [migrating_merlin](../examples/python/apps/migrating_merlin/README.md).

---

## Size limits and optimization

| Item | Limit |
|---|---|
| gRPC deploy message | 5 MiB (the CLI's rule); `ApplicationDeployService` and `WasmRuntimeService` take a module-sized message (128 MiB limit plus 1 MiB) |
| HTTP upload | 200 MB zip |
| CLI automatic routing | up to 5 MiB gRPC, up to 100 MB HTTP, above that refused |

To shrink a module: `wasm-opt -Oz --strip-debug in.wasm -o out.wasm` (about 20 to 30 percent, from the earlier measurements), choose Go or Rust for small files, or split the application. Python components are tens of MB because they bundle the interpreter.

---

## 12. Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `Message length too large` over gRPC | Request over 5 MiB | The CLI switches to HTTP itself; with curl use the multipart route |
| `Failed to parse multipart/form-data` | Wrong content type, zip over 200 MB, or missing `application_id` or `app_file` | Check size and field names; read the node log |
| `400` naming a key | Unknown `app-config.toml` key or bad value | Fix the key; see the table above |
| `400` on `tenant_id` | Key not allowed for API deploys | Remove it; the tenant comes from the token |
| `403` on deploy | `seed_nodes` entry not in `runtime.security.application_seed_node_allowlist`, or written as `http://host:port` | Add the exact `host:port` to the allowlist (operator action) |
| `401`/`UNAUTHENTICATED` | Missing or bad token | `Authorization: Bearer ...` or `PLEXSPACES_TOKEN` |
| `503` on deploy | Four deploys already unpacking | Retry after 5 s |
| `Actor not found` (`code 5`) | Reversed id (`Type:name`), app not deployed on that node, or wrong `application_id` in the path | Use `name:Type`; deploy to every node |
| `No spec for behavior class ... matches role` | Several specs share one `actor_type` | Pass the role or use distinct types |
| `wasm trap: all fuel consumed` | Message over budget or debug build | Release build, less work per message |
| TinyGo trap with `unreachable` | `NaN`/`Inf`, nested maps, `regexp` | [polyglot TinyGo rules](polyglot.md#tinygo-rules) |
| Node unreachable | Wrong port, firewall, node down | `curl http://host:8000/` answers when up; HTTP shares the gRPC port; `/dashboard` is public |

Quick checks: node up (`curl http://localhost:8000/api/v1/nodes`, with a token when auth is on), module valid (`wasm-validate x.wasm`), WIT matches `wit/plexspaces-actor` ([wit-design](wit-design.md)), list applications (`plexspaces list --node localhost:8000`).

---

## References

- [polyglot](polyglot.md), [sdk](sdk.md), [wit-design](wit-design.md), [wasm-performance](wasm-performance.md)
- [cli](cli.md), [installation](installation.md), [security](security.md), [services](services.md), [durability](durability.md)
- Integration tests: `cargo test -p plexspaces-node --all-features --test node_integration_tests wasm_application`
- Examples: [examples](../examples/README.md); Rust WASM: `examples/rust/apps/calculator`, `heat_diffusion`
