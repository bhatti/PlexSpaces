# plexspaces-tuplespace

Linda-style shared space: actors coordinate by writing tuples and reading or taking them by
pattern, without knowing each other. New to the idea? See [concepts](../../docs/concepts.md#tuplespace).

Every space belongs to one `(tenant, namespace)`. Tuples never cross that boundary, in any backend.

```mermaid
flowchart LR
  P[Producer actor] -->|write| S[TupleSpace]
  S -->|read / take by pattern| C[Consumer actor]
  F[TupleSpaceFactory] -->|space tenant, namespace| S
  S --> M[(In-memory)]
  S --> B[(Scoped storage: SQL, Redis, DynamoDB)]
```

## Key types

| Type | What it is |
|------|------------|
| `TupleSpace` | The space: `write`, `write_batch`, `read`, `read_all`, `take`, `take_all`, `count`, `exists`, `watch`, `eval`, `clear`, `stats` |
| `Tuple`, `TupleField` | A list of fields: string, integer, float, boolean, binary, null. A tuple can carry a `Lease` (expiry) |
| `Pattern`, `PatternField` | `Exact`, `Wildcard`, `Type`, or `Predicate` (a closure, so not serializable) |
| `TupleSpaceFactory` | One per node. Returns the space for a `(tenant, namespace)`, created on first use |
| `TupleSpaceProvider` | Trait for a scoped backend; `capabilities()` is a string map (`storage`, `leases`, ...) |
| `LatticeTupleSpace` | Coordination-free replica built on CRDTs, merged by gossip |

## Use

```rust
use plexspaces_tuplespace::{Pattern, PatternField, Tuple, TupleField, TupleSpace};

let space = TupleSpace::with_tenant_namespace("acme", "prod"); // in-memory
space.write(Tuple::new(vec![
    TupleField::String("result".into()),
    TupleField::Integer(42),
])).await?;

let pattern = Pattern::new(vec![
    PatternField::Exact(TupleField::String("result".into())),
    PatternField::Wildcard,
]);
let peek = space.read(pattern.clone()).await?;   // Option<Tuple>, stays in the space
let taken = space.take(pattern).await?;          // Option<Tuple>, removed
```

- `read` and `take` return at once; use `watch` to wait for new tuples. A watcher receives
  `WatchEvent::Added` / `Removed` on a bounded channel and loses events if it stops draining.
- `take` is atomic on every backend: concurrent takers never get the same tuple.
- `write_batch` is all-or-nothing on in-memory, SQL and Redis. DynamoDB writes 25-item chunks and
  is not atomic.

Actors normally get their space from `ActorContext::get_tuplespace()`.

## Storage backends

Pick one with `runtime.tuplespace_provider.provider_type` in the release config
(`sqlite`, `postgres`, `redis`, `dynamodb`); unset means in-memory.
`create_tuplespace_factory_from_runtime` builds the factory. SQL providers reuse
`runtime.db.connection_string` unless they carry their own.

| Backend | Cargo feature | Layout |
|---------|---------------|--------|
| In-memory | none | per-space `Vec`, lost on restart |
| SQLite / PostgreSQL | `sql-backend` | shared `tuples` table with `tenant_id`, `namespace` columns |
| Redis | `redis-backend` | per-scope keys, sorted index, pub/sub channel for watches |
| DynamoDB | `ddb-backend` | partition key = scope, sort key = creation time and id |

Tenant and namespace are percent-encoded in Redis and DynamoDB keys, so a value containing `:`
or `#` cannot address another scope. Storage-level reads with a timeout poll with exponential backoff (10 ms to 500 ms).

## CRDT lattices

`crdt` holds lattices whose `merge` is associative, commutative and idempotent:
`LWWLattice`, `SetLattice`, `OrSetLattice` (add wins over a concurrent remove), `CounterLattice`,
`MaxLattice`, `MinLattice`, `MapLattice`, `PairLattice` and `VectorClock`.
`TupleSpaceGossiper` merges two `LatticeTupleSpace` replicas on a timer. A `take` on a lattice
space is local, so two replicas can both take the same tuple until they merge.

## Dependencies and dependents

- Uses `plexspaces-proto`, `plexspaces-common` (key-segment encoding), `plexspaces-db` (SQL
  migrations, `sql-backend` only), and `sqlx`, `redis` or `aws-sdk-dynamodb` per feature.
- Used by `plexspaces-actor` (`ActorContext`), `plexspaces-services` (gRPC `TupleService`, the
  service locator's factory), `plexspaces-node`, `plexspaces-application`, `plexspaces-wasm-runtime`.

## More

- [Detailed design: TupleSpace](../../docs/detailed-design.md#tuplespace)
- [Architecture](../../docs/architecture.md)
- Proto contract: `proto/plexspaces/v1/tuplespace/`
- Tests: unit tests in `src/`, `tests/main.rs`; the SQL, Redis and DynamoDB suites share `src/storage/conformance.rs`
