# PlexSpaces SDKs

An SDK is the thin layer that lets you write an actor in your language with a few annotations instead of wiring messages, state and host calls by hand. SDKs add no runtime features: registry, routing, supervision and durability live in the framework crates.

| Language | Runs as | Guide |
|---|---|---|
| Rust | Native (next to a `Node`) or WASM | [rust/plexspaces-sdk](rust/plexspaces-sdk/README.md), macros in [rust/plexspaces-sdk-macros](rust/plexspaces-sdk-macros/README.md) |
| Go | Deployed WASM component (TinyGo) | [go](go/README.md) |
| Python | Deployed WASM component (componentize-py) | [python](python/README.md) |
| TypeScript | Deployed WASM component (jco) | [typescript](typescript/README.md) |

```mermaid
flowchart TD
    A["Your actor"] --> B["Rust SDK macros (native)"]
    A --> C["Go / Python / TypeScript SDK (WASM)"]
    B --> D["Framework crates"]
    C --> E["WIT host functions (actor-world)"]
    E --> D
```

Python and TypeScript share the same decorator vocabulary: `actor`, `gen_server_actor`, `event_actor`, `fsm_actor`, `workflow_actor`, `handler`, `init_handler`, `run_handler`, `signal_handler`, `query_handler`. Go expresses the same metadata with `DefineActor`, `GenServerActor`, `EventActor`, `FSMActor`, `WorkflowActorDefinition`, registered on an `ActorRouter`. A WASM actor is uploaded to a running node; see [polyglot](../docs/polyglot.md) and [wasm-deployment](../docs/wasm-deployment.md).

## Same helpers in every SDK

| Helper | Python | TypeScript | Go | Rust WASM |
|---|---|---|---|---|
| First group member | `host.process_groups.first(g)` | `host.processGroups.first(g)` | `host.PG().First(g)` | `pg_first(g)` |
| KV read JSON | `host.kv.get_json(key)` | `host.kv.getJson<T>(key)` | `host.KV().GetJSON(key, &v)` | `kv_get_json(key)` |
| KV write JSON | `host.kv.put_json(key, v)` | `host.kv.putJson(key, v)` | `host.KV().PutJSON(key, v)` | `kv_put_json(key, &v)` |
| Increment a counter | `host.incr_counter(app, name)` | `host.incrCounter(app, name)` | `b.IncrCounter(host, name)` | `incr_counter(app, name)` |
| Increment N counters | `host.incr_counters(app, {...})` | `host.incrCounters(app, {...})` | `b.IncrCounters(host, map)` | `incr_counters(app, &[...])` |
| Event log append | `log.append(host, prefix, e)` | `log.append(host, prefix, e)` | `log.Append(host, prefix, e)` | `log.append(prefix, &e)` |
| Event log poll | `log.poll(host, prefix, id)` | `log.poll(host, prefix, id)` | `log.Poll(host, prefix, id, n)` | `log.poll(prefix, id, n)` |

Full reference: [docs/sdk.md](../docs/sdk.md#cross-sdk-consistency-tier-1-ergonomics-helpers).

## Start here

| I want to... | Recipe |
|---|---|
| Write a native Rust actor | [write-a-genserver](../docs/agents/write-a-genserver.md) |
| Write a Go / Python / TypeScript actor | [Go](../docs/agents/wasm-actor-go.md), [Python](../docs/agents/wasm-actor-python.md), [TypeScript](../docs/agents/wasm-actor-typescript.md) |
| Deploy it | [deploy-an-app](../docs/agents/deploy-an-app.md) |
| Test it | [test-an-actor](../docs/agents/test-an-actor.md) |

## Generated types

Typed models for Python, TypeScript and Go come from the same `proto/` tree as the Rust crates. From the repo root: `make proto` (all), `make proto-polyglot` (Python, TypeScript, Go), `make proto-install-deps` (one-time plugins).

## Tests

`make test` at the repo root runs the Cargo workspace, `go test ./...` in `sdks/go`, `npm test` in `sdks/typescript` and `pytest` for `sdks/python` (virtualenv at `VENV_PATH`, default `~/venv`). `SKIP_SDK_TESTS=1` skips the three SDK suites. See [testing](../docs/testing.md).

License: AGPL-3.0-or-later.
