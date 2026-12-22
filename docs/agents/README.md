# Guide for AI agents and beginners

PlexSpaces is a Rust framework for distributed apps made of **actors**: small programs with private state and an inbox, handling one message at a time. You can write actors in Rust, or in Go, Python and TypeScript (compiled to WebAssembly, "WASM", and deployed to a running node).

This folder holds short recipes. Each one is copy-paste, adapted from a real example under `examples/`.

## Reading order

1. `llms.txt` at the repo root (one-page index of the framework).
2. [Concepts](../concepts.md) (what an actor, node, tenant and facet are).
3. [Actor system](../actor-system.md) (ids, ask/tell, supervision, facets, crate map).
4. The recipe you need (table below), then [rules.md](rules.md) before you write code.

## I want to ... read this

| I want to | Recipe |
|---|---|
| Write a request/reply actor in Rust | [write-a-genserver.md](write-a-genserver.md) |
| Start actors and restart them when they crash | [spawn-and-supervise.md](spawn-and-supervise.md) |
| Keep actor state across crashes | [durable-actor.md](durable-actor.md) |
| Write an actor in Go | [wasm-actor-go.md](wasm-actor-go.md) |
| Write an actor in Python | [wasm-actor-python.md](wasm-actor-python.md) |
| Write an actor in TypeScript | [wasm-actor-typescript.md](wasm-actor-typescript.md) |
| Start a node, deploy, run on several nodes, remove | [deploy-an-app.md](deploy-an-app.md) |
| Test an actor (unit, doctest, end to end) | [test-an-actor.md](test-an-actor.md) |
| Avoid the known mistakes | [rules.md](rules.md) |

Not sure which language? Use Rust for an embedded app (one binary, no server). Use Go, Python or TypeScript when the actors should be deployed to a node as an application (see [polyglot](../polyglot.md)).

## Repo map

| Path | What is there |
|---|---|
| `crates/` | Rust crates: `actor` (actors, supervision), `node` (the server), `journaling` (durability), `services`, `wasm-runtime`, `tuplespace`, `keyvalue`, `cli` |
| `sdks/` | `rust/plexspaces-sdk` (annotations, spawn helpers), `go/`, `python/`, `typescript/` |
| `proto/` | `.proto` files: every data type and gRPC service is defined here first |
| `wit/` | WebAssembly interface files (host functions guests can call) |
| `examples/` | Runnable examples: `rust/embedded`, `rust/apps`, `go/apps`, `python/apps`, `typescript/apps` |
| `docs/` | Human docs; start with [actor-system.md](../actor-system.md) |
| `PROJECT_TRACKER.md`, `PROJECT_CONTEXT.md` | Status and deep project context |

## Commands

Expected while you work (fast, one crate):

```bash
CARGO_BUILD_JOBS=3 cargo check -p plexspaces-actor        # type-check one crate
CARGO_BUILD_JOBS=3 cargo test -p plexspaces-actor --lib   # unit tests of one crate
cargo run                                # inside one example directory
```

Avoid unless the owner asks: `make build`, `make test`, `make test-examples` (they build the whole workspace and take minutes), and anything that starts or stops a node on a port you did not start. Use a scratch port such as 8095 for your own node. Do not run git commands; the owner does that.

## Verify it worked

Open [rules.md](rules.md) and tick the checklist for your change. Then run the "Verify it worked" step of your recipe.

## Learn more

[Getting started](../getting-started.md), [SDK](../sdk.md), [CLI](../cli.md), [WASM deployment](../wasm-deployment.md), [testing](../testing.md), [security](../security.md), [architecture](../architecture.md).
