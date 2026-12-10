# Proto - Protocol Buffer Definitions

**Purpose**: Generated protobuf definitions for PlexSpaces. This crate contains all protocol buffer generated code.

## Overview

This crate is the **source of truth** for all data structures and gRPC service definitions in PlexSpaces. All types are defined in `.proto` files first, then generated to Rust code.

## Module Structure

- `common::v1`: Common types (Empty, Error, etc.)
- `actor::v1`: Actor runtime types
- `behaviors::v1`: Behavior types (GenServer, GenEvent, etc.)
- `facets::v1`: Facet types
- `tuplespace::v1`: TupleSpace types
- `processgroups::v1`: Process group types
- `node::v1`: Node types
- `supervision::v1`: Supervision types
- `metrics::v1`: Metrics types
- `system::v1`: System types
- `application::v1`: Application types
- `journaling::v1`: Journaling types
- `workflow::v1`: Workflow types
- `channel::v1`: Channel types
- `mailbox::v1`: Mailbox types
- `object_registry::v1`: Object registry types
- `scheduling::v1`: Scheduler types
- `locks::prv`: Lock types (private)
- `circuitbreaker::prv`: Circuit breaker types (private)
- `pool::v1`: Pool types
- `admin::v1`: Admin services (tracing control)
- `storage::v1`: Storage types (blob service)
- `timer::v1`: Timer and reminder types
- `outbox::v1`: Outbox types
- `dashboard::v1`: Dashboard service types
- `wasm::v1`: WASM runtime types (`WasmConfig`, host-call payloads)
- `transport::ws`: WebSocket transport frames
- `firecracker::v1`: Firecracker VM types
- `keyvalue::v1`: Key/value service types
- `services::prv`: Service names (`ServiceName`)
- `security::v1`: User, tenant and API-token types (`UserService`)
- `config::v1`: Runtime and release configuration types

## Hand-written module: `json_value`

`plexspaces_proto::json_value` is the single converter between `serde_json::Value` and `prost_types::Value` (`json_to_prost_value`, `prost_value_to_json`, and `check_json` for writers that store JSON as text). Fields that carry arbitrary JSON (workflow inputs, outputs, step configs, signal data) are `google.protobuf.Value` fields, so any JSON value, including a top-level array or scalar, maps to a `Value` one to one. Rules:

- A message field of type `Value` is optional: `None` means never set, `Some(null)` means set to JSON `null`. Callers that need a plain JSON value read `None` as `null`.
- Protobuf numbers are `f64`: integers up to 2^53 are exact; larger integers are rejected with `JsonValueError` rather than rounded. `check_json` applies the same rule without building the value.
- A number read back with no fractional part and magnitude up to 2^53 is a JSON integer (`3.0` becomes `3`, `-0.0` becomes `0`); other numbers stay floats; NaN and infinities become `null`. An absent `Value` kind is `null`.

## Proto-First Design

All data structures are defined in `.proto` files:
1. Define in `.proto` file
2. Generate Rust code with `make proto-buf`
3. Use generated types in Rust code

## Generation

```bash
# Generate Rust code from proto files (buf, pinned community prost/tonic plugins v0.5.0);
# `make proto` runs this step and the Python/TypeScript/Go ones
make proto-buf

# Generated files are in crates/proto/src/generated/plexspaces/<package path>/ (one nested
# directory per package: plexspaces.<package>.rs and plexspaces.<package>.tonic.rs).
```

`make proto-buf` then runs `scripts/postprocess-proto.sh`, which removes the `Copy` derives prost
adds (message types hold non-`Copy` fields), maps `::prost_types::Empty` to `()` and gates the tonic
includes behind the `grpc` feature. `build.rs` generates and rewrites nothing; it fails the build
with "run `make proto`" when no generated code exists or a file was not post-processed.

buf is the only Rust generator, so the checked-in code cannot drift from a second one in
`build.rs`; see [Proto generation and gRPC transport](../../docs/detailed-design.md).

`make proto-buf` also writes the descriptor set of the protos (`buf build --exclude-source-info -o
crates/proto/src/generated/descriptor.bin`), exported as `plexspaces_proto::FILE_DESCRIPTOR_SET`.
The node's namespace guard test (`crates/node/src/namespace_gate.rs`) walks it to find the scope
fields (`*namespace*`, `tenant_id*`, `application_id`, `*actor_id*`, `labels`, `receiver_id`,
`target`) of the requests of methods that claim no namespace, and
to check that every method of a mounted service has a namespace-source row.

**Keep the descriptor fresh.** Regenerate with `make proto-buf`, never with a bare `buf generate`:
the checked-in `descriptor.bin` and the generated Rust must come from the same protos. The
integration test `tests/descriptor_tests.rs` fails when they differ in a message or a method (a
message of the descriptor that is not a generated struct, or a service method that is not a
generated trait method). It compares message and method names only, not field names, so a field
added to an existing message is not noticed: `make proto-buf` is the supported way to regenerate.

## Dependencies

This crate depends on:
- `prost` 0.14: Protocol buffer runtime
- `prost-types`: Protocol buffer standard types
- `serde`, `serde_json`, `bytes`: serialization and byte buffers
- `tonic` 0.14, `tonic-prost` (the codec the generated services call), `tokio`, `async-trait`
  (optional, feature `grpc`, on by default): generated gRPC services

## Dependents

This crate is used by:
- **ALL crates**: Every crate depends on proto for type definitions

## References

- Proto files: `proto/plexspaces/v1/`
- Generated code: `crates/proto/src/generated/`
- Buf configuration: `buf.yaml`
- [Architecture](../../docs/architecture.md)

