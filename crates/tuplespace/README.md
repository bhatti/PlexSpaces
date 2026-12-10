# TupleSpace - Linda-Style Coordination

**Purpose**: Provides distributed shared memory abstraction with pattern matching for actor coordination.

## Overview

TupleSpace implements the Linda coordination model, enabling decoupled communication between actors through a shared space of tuples. Actors can write, read, and take tuples using pattern matching.

## Key Components

### TupleSpace

Main tuplespace implementation:

```rust
// Obtained from a TupleSpaceFactory (or TupleSpace::with_tenant_namespace for in-memory use).
// Holds the storage (memory or scoped backend), local watchers, operation counters, and its
// tenant and namespace.
pub struct TupleSpace { /* private */ }
```

Operations: `write`, `read` (first match), `read_all`, `take` (first match), `take_all`, `count`,
`exists`, `watch`, `eval`, `clear`, `stats`. Watchers receive `WatchEvent::Added` / `Removed`
over a bounded channel; a watcher that stops draining loses events rather than blocking writers.

### Tuple

A tuple is a vector of fields:

```rust
pub struct Tuple {
    fields: Vec<TupleField>,
}

pub enum TupleField {
    String(String),
    Integer(i64),
    Float(OrderedFloat),
    Boolean(bool),
    Binary(Vec<u8>),
    Null,
}
```

### Pattern

Pattern matching for tuple queries:

```rust
pub struct Pattern {
    fields: Vec<PatternField>,
}

pub enum PatternField {
    Exact(TupleField),
    Wildcard,
    Type(FieldType),                                         // any value of a type
    Predicate(Arc<dyn Fn(&TupleField) -> bool + Send + Sync>), // not serializable
}
```

## Operations

### Write

Write a tuple to the space:

```rust
let tuple = Tuple::new(vec![
    TupleField::String("result".to_string()),
    TupleField::Integer(42),
]);
tuplespace.write(tuple).await?;
```

### Read

Read the first tuple matching a pattern (non-destructive; `read_all` returns every match):

```rust
let pattern = Pattern::new(vec![
    PatternField::Exact(TupleField::String("result".to_string())),
    PatternField::Wildcard,
]);
let tuple: Option<Tuple> = tuplespace.read(pattern).await?;
```

### Take

Take the first matching tuple (destructive; `take_all` removes every match):

```rust
let tuple: Option<Tuple> = tuplespace.take(pattern).await?;
```

## Storage Backends and the Factory

Spaces are scoped to a `(tenant, namespace)` pair. A `TupleSpaceFactory` hands out one space per
pair and decides where tuples live; spaces of different tenants or namespaces never see each
other's tuples, in any backend.

```rust
// Unset provider: in-memory spaces
let factory = TupleSpaceFactory::in_memory();
let space = factory.space("tenant", "namespace");

// Provider chosen by RuntimeConfig.tuplespace_provider (shared database for SQL providers)
let factory = create_tuplespace_factory_from_runtime(&runtime_config).await?;
```

Release YAML:

```yaml
runtime:
  db:
    connection_string: "sqlite://./plexspaces.db?mode=rwc"   # also used by SQL providers
  tuplespace_provider:
    provider_type: sqlite   # sqlite | postgres | redis | dynamodb
```

| Provider | Feature | Layout |
|----------|---------|--------|
| In-memory (unset) | none | per-space `Vec`, lost on restart |
| SQLite / PostgreSQL | `sql-backend` | shared `tuples` table with `tenant_id`, `namespace` columns |
| Redis | `redis-backend` | per-scope keys and sorted index, scoped pub/sub channel |
| DynamoDB | `ddb-backend` | partition key = scope, sort key = creation time and id |

`take` is atomic on every backend: concurrent takers never receive the same tuple.

`write_batch` stores the whole batch or none on in-memory, SQL and Redis; DynamoDB applies 25-item chunks and is not atomic. `TupleSpaceProvider::write_batch` is a required method (no looping default).

## Usage Examples

### Basic Coordination

```rust
use plexspaces_tuplespace::{TupleSpace, Tuple, Pattern, TupleField, PatternField};

let tuplespace = TupleSpace::with_tenant_namespace("tenant", "namespace");

// Producer writes result
let result = Tuple::new(vec![
    TupleField::String("calculation".to_string()),
    TupleField::String("add".to_string()),
    TupleField::Integer(5),
    TupleField::Integer(3),
    TupleField::Integer(8),
]);
tuplespace.write(result).await?;

// Consumer reads result
let pattern = Pattern::new(vec![
    PatternField::Exact(TupleField::String("calculation".to_string())),
    PatternField::Wildcard,  // operation
    PatternField::Wildcard,  // operand1
    PatternField::Wildcard,  // operand2
    PatternField::Wildcard,  // result
]);
let tuples = tuplespace.read_all(pattern).await?;
```


## CRDT Lattices (`crdt` module)

Lattice CRDTs back `LatticeTupleSpace`. All types implement `Lattice` with associative, commutative and idempotent merge. Also re-exported as `plexspaces::lattice`.

| Type | Description |
|------|-------------|
| `LWWLattice<T>` | Last-Writer-Wins — keeps value with highest timestamp |
| `SetLattice<T>` | Add-only monotonic set |
| `OrSetLattice<T>` | Observed-Remove set — supports conflict-free add and remove |
| `CounterLattice` | Distributed vector-clock counter |
| `MaxLattice<T>` | Keeps maximum value |
| `MinLattice<T>` | Keeps minimum value |
| `MapLattice<K,V>` | Map with lattice values, merges on key conflict |
| `VectorClock` | Causal ordering via logical clocks |
| `PairLattice<A,B>` | Combines two independent lattices |

### CRDT usage

### LWWLattice

```rust
use plexspaces_tuplespace::crdt::{LWWLattice, Lattice};

let a = LWWLattice::new("hello", 100, "node1".to_string());
let b = LWWLattice::new("world", 200, "node2".to_string());
let merged = a.merge(&b);
assert_eq!(merged.value, "world"); // higher timestamp wins
```

### SetLattice

```rust
use plexspaces_tuplespace::crdt::{SetLattice, Lattice};

let s1 = SetLattice::singleton("item1");
let s2 = SetLattice::singleton("item2");
let merged = s1.merge(&s2);
assert!(merged.contains(&"item1"));
assert!(merged.contains(&"item2"));
```

### CounterLattice

```rust
use plexspaces_tuplespace::crdt::{CounterLattice, Lattice};

let c1 = CounterLattice::inc("node1".to_string(), 5);
let c2 = CounterLattice::inc("node2".to_string(), 3);
let merged = c1.merge(&c2);
assert_eq!(merged.total(), 8);
```

### VectorClock

```rust
use plexspaces_tuplespace::crdt::VectorClock;

let mut vc1 = VectorClock::new();
vc1.inc("node1".to_string());
let mut vc2 = VectorClock::new();
vc2.inc("node2".to_string());
assert!(vc1.concurrent(&vc2));
```

## Design Principles

### Linda Model

- **Associative addressing**: Find tuples by content, not address
- **Time uncoupling**: Producers and consumers don't need to exist simultaneously
- **Space uncoupling**: Producers and consumers don't need to know each other

### Multi-Tenancy

Tuplespaces are scoped by tenant and namespace:

```rust
let tuplespace = TupleSpace::with_tenant_namespace("acme-corp", "production");
```

## Dependencies

This crate depends on:
- `plexspaces_proto`: Protocol buffer definitions
- `plexspaces_common`: key-segment encoding and storage-config helpers
- `plexspaces_db`: unified SQL migrations (`sql-backend`)
- `sqlx` (`sql-backend`), `redis` (`redis-backend`), `aws-sdk-dynamodb` (`ddb-backend`)

## Dependents

This crate is used by:
- `plexspaces_services`: the gRPC `TupleSpaceServiceImpl` and the service locator's tuplespace factory
- `plexspaces_actor`: `ActorContext::get_tuplespace()` resolves the actor's `(tenant, namespace)` space
- `plexspaces_node`: builds the factory from `RuntimeConfig`

## References

- [PlexSpaces Architecture](../../docs/architecture.md) - System design overview
- [Detailed Design - TupleSpace](../../docs/detailed-design.md#tuplespace) - Comprehensive TupleSpace documentation
- [Getting Started Guide](../../docs/getting-started.md) - Quick start with TupleSpace
- Implementation: `crates/tuplespace/src/`
- Tests: unit tests in `src/`; `crates/tuplespace/tests/main.rs` (one binary); SQL, Redis and DynamoDB suites share `storage/conformance.rs`
- Proto definitions: `proto/plexspaces/v1/tuplespace/tuplespace.proto`
- Inspiration: Linda coordination model

