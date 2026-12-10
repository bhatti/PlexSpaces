# Durable journal (Go WASM)

An order ledger that shows the guest-side durability API of the `actor-world` SDKs: a
replay-safe side effect (`RunSideEffect`) and the actor's own event log (`Append`, `Read`,
`LastSequence`, `Compact`).

## What it demonstrates

| Call | Used for |
|------|----------|
| `host.Durability().RunSideEffect("gateway-charge", fn)` | Charge a (simulated) payment gateway once: after a crash the journaled receipt is returned and `fn` is not run again |
| `host.Durability().Append("charged", receipt)` | Audit trail in the actor's own event log |
| `host.Durability().Read(from, limit)` | `history` operation (paged, `next_sequence` continues) |
| `host.Durability().Compact(through)` | `compact` operation; the newest event always stays |
| `host.Durability().LastSequence()`, `IsReplaying()` | `status` operation |

The calls exist because `app-config.toml` declares the `durability` facet; without it every
event-log call fails with `not-configured`. Design and limits: [Durability: guest event log and
side effects](../../../../docs/durability.md#guest-event-log-and-side-effects-host-durability).

## Operations

`POST /api/v1/actors/durable-journal-go/ledger:durable_journal_wasm/ask`

- `{"op":"charge","order_id":"order-1","cents":500}`
- `{"op":"history","from":0,"limit":100}`
- `{"op":"compact","through":1}`
- `{"op":"status"}`

## Run

```bash
./scripts/server.sh                      # node, from the repo root
cd examples/go/apps/durable_journal
./build.sh                               # needs tinygo, wasm-tools, wasm-opt
./test.sh 8091                           # deploys and asserts every step
```

`crates/node/tests/suite/wasm_durable_journal_tests.rs` runs the same flow in process through a
node (`cargo test -p plexspaces-node --test node_integration_tests wasm_durable_journal`).

See also: [SDK reference](../../../../docs/sdk.md), [Getting started](../../../../docs/getting-started.md).
