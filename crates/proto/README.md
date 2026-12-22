# plexspaces-proto

Rust types and gRPC stubs generated from the `.proto` files in `proto/plexspaces/`. Every other
crate depends on it. The protos are the contract: you define data and services there first, then
generate (see [Rules for agents](../../docs/agents/rules.md)).

```mermaid
flowchart LR
    P[proto/plexspaces/**.proto] -->|make proto-buf: buf + prost/tonic| G[src/generated/]
    G --> L[lib.rs: one module per package]
    L --> C[every other crate]
    P -->|make proto-openapi| O[docs/openapi.json]
```

## What is in it

- **Package modules**: `plexspaces_proto::<package>::v1` (or `::prv` for private packages), for
  example `actor::v1`, `application::v1`, `workflow::v1`, `wasm::v1`, `security::v1`,
  `config::v1`. `v1::*` re-exports the common ones so `plexspaces_proto::v1::actor` also works.
  The full list is in `src/lib.rs`; each module mirrors a proto package.
- **Hand-written helpers** (the only code in `src/`, everything else is generated):
  - `json_value`: the single converter between `serde_json::Value` and `prost_types::Value`.
  - `jwt_serde`: serde helper for the `aud` claim of `JwtClaims`.
- **`FILE_DESCRIPTOR_SET`**: the compiled schema of all protos, for run-time checks.

## `json_value` rules

Fields holding arbitrary JSON (workflow inputs, step configs, signal data) are
`google.protobuf.Value`, so any JSON value maps to a `Value` one to one.

- `None` means the field was never set; `Some(null)` means JSON `null`. Read `None` as `null`.
- Protobuf numbers are `f64`. Integers up to 2^53 are exact; larger ones fail with
  `JsonValueError` instead of being rounded. `check_json` applies the same rule to JSON you
  store as text.
- A whole number read back is a JSON integer (`3.0` becomes `3`); NaN and infinities become `null`.

## Regenerating

```bash
make proto-buf       # Rust only (buf with pinned prost/tonic plugins)
make proto           # Rust + Python + TypeScript + Go
make proto-openapi   # docs/openapi.json
```

Always use `make proto-buf`, never a bare `buf generate`. It also post-processes the output
(`scripts/postprocess-proto.sh`: drops `Copy` derives, maps `Empty` to `()`, gates tonic code behind
the `grpc` feature) and rewrites `descriptor.bin`. `build.rs` writes nothing: it fails the build
with "run `make proto`" when generated code is missing or not post-processed, so a build never
modifies sources.

Keep `descriptor.bin` and the generated Rust from the same protos.
`tests/descriptor_tests.rs` catches a missing message or method, but not a new field on an
existing message, so regenerate after any proto change. The node's namespace guard test
(`crates/node/src/namespace_gate.rs`) walks the descriptor to find which gRPC requests carry a
tenant, namespace or actor-id field.

## Features and dependencies

- `grpc` (default): tonic client/server code for the services. Without it you get message types only.
- `prost`, `prost-types`, `serde`, `serde_json`, `bytes`; with `grpc`: `tonic`, `tonic-prost`,
  `tokio`, `async-trait`.

## See also

[Architecture](../../docs/architecture.md), [Concepts](../../docs/concepts.md),
[Proto generation and gRPC transport](../../docs/detailed-design.md).
