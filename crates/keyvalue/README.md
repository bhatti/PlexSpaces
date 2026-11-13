# KeyValue Store - Tenant-Scoped Key-Value Storage

**Purpose**: One key-value trait with SQL, Redis, DynamoDB and object-storage backends, plus the
`locks` module for lease-based distributed locks. See the crate docs (`src/lib.rs`) for the API
overview and example.

## Overview

`plexspaces_common::KeyValueStore` is the only trait: `get`, `put`, `put_with_ttl`, `delete`,
`exists`, `list_keys`/`list`, `cas`, `increment`, `get_ttl`, `multi_get`, `multi_put`. It lives in
`common` so actors, facets and the WASM host can use a store without depending on a backend.
Every operation takes a `RequestContext`; keys are scoped to its `(tenant_id, namespace)` in
every backend, and nothing is visible across either boundary. An empty `tenant_id` is refused
by every operation of every backend.

Used by the process-group registry, the object registry, WASM actor state (`host.kv_put`) and
the node's service locator. Not a TupleSpace: reads are non-destructive and keys are exact.

## Semantics (identical on every backend)

The shared suite `src/conformance.rs` runs against each backend and defines them:

- `list_keys` matches a **literal, case-sensitive prefix** (`%`, `_`, `*` are ordinary characters).
- **TTL** has whole-second granularity, rounded up; a zero TTL is already expired. `put` clears a
  TTL; `cas` and `increment` keep it.
- `increment` stores an **8-byte big-endian `i64`**, creating the key at `delta`; it is atomic and
  rejects values that are not counters.
- `cas` is atomic; `expected = None` means "must not exist".
- `multi_get` keeps the caller's order and returns `None` for missing keys; `multi_put` is not
  atomic on DynamoDB and object storage.

## Backends

| Backend | Type | Feature | Layout |
|---------|------|---------|--------|
| SQLite / PostgreSQL | `sql::SqlKVStore` (`new_sqlite`, `new_postgres`) | `sql-backend` | shared `kv_store` table keyed `(tenant_id, namespace, key)`; migrations in `db/migrations` |
| Redis | `redis::RedisKVStore` | `redis-backend` | value at `kv:{prefix}:{tenant}:{namespace}:{key}` plus a per-scope index set `kvidx:{prefix}:{tenant}:{namespace}` of encoded key names, each part percent-encoded; Lua for `cas`/`increment`/index pruning |
| DynamoDB | `ddb::DynamoDBKVStore` | `ddb-backend` | `pk = {tenant}#{namespace}` (encoded), `sk = key`; conditional writes; table `{prefix}keyvalue` |
| Object storage | `blob::BlobKVStore` | `blob-backend` | `{prefix}/keyvalue/t{tenant}/n{namespace}/k{key}`; expiry stored in the object body |

`create_keyvalue_store_from_runtime` picks the backend from `RuntimeConfig.keyvalue_provider`
(falling back to `RuntimeConfig.db`); `create_keyvalue_store(BackendType)` builds one directly
(`config.rs`).

Backend notes:
- **SQL**: `list_keys` combines `LIKE … ESCAPE` (index) with an exact `substr` check, because
  SQLite's `LIKE` ignores ASCII case. Expired rows are hidden on read. Every 32nd TTL write on a
  store also deletes the caller's expired rows (one extra statement per 32 writes, so lease
  renewals stay a single upsert); the sweep is best-effort: a failure is logged and the write still
  succeeds. `increment` claims the row, then reads it `FOR UPDATE` (PostgreSQL).
- **Redis**: `list_keys` reads only the scope's index set (`SSCAN`), never the whole keyspace.
  Every write that creates a key (`put`, `put_with_ttl`, `cas`, `increment`, `multi_put`) adds it
  to the index in the same `MULTI` block or Lua script, and `delete` removes it there. Keys that
  lapse through a TTL leave a stale member; each `SSCAN` page is pruned by a script that drops
  members whose key no longer exists, so listing stays correct and the index self-heals. A zero
  TTL never creates an index entry. Keys written before the index existed are not listed until
  they are written again.
- **DynamoDB**: expired items (`ttl <= now`) are invisible before DynamoDB's lazy deletion;
  `increment` is a conditional read-modify-write because `ADD` does not support binary.
- **Object storage**: `cas`/`increment` use conditional puts where the store supports them;
  `LocalFileSystem` does not, so atomicity there holds among writers sharing one `BlobKVStore`.
  Uppercase letters are escaped in object names so case-insensitive filesystems cannot merge keys.
  Expired objects are reclaimed by an amortized sweep: every 64th `put_with_ttl` on a store lists
  the written key's scope (at most 1000 objects, 16 header reads in flight) and deletes the
  expired ones under their path lock; best-effort, so a failure never fails the write.
  `BLOB_PREFIX` defaults to `$HOME/plexspaces/blob`.
- **Counter overflow** is reported by every backend as `SerializationError("counter overflow")`
  (a precondition failure, `FAILED_PRECONDITION` over gRPC), never as a storage fault.

## What the `kv_store` table holds (SQL)

1. **Object registry** (node/application/service discovery): namespace like
   `application:<app>@<node>`, key like `ObjectType:object_id`, value = protobuf bytes.
2. **WASM actor state** (`host.kv_put`): namespace = actor id (e.g. `AuditLog@my-node`), key chosen
   by the actor, value = whatever the actor stored (often UTF-8).

Filter by `namespace` when inspecting `SELECT tenant_id, namespace, key, value FROM kv_store`.

## Distributed Locks

The `locks` module (`plexspaces_keyvalue::locks`) provides lease-based distributed locks with
the same backends as the key-value store. `LockManager` has `try_acquire_lock` (one attempt),
`acquire_lock` (waits per `additional_wait_time_ms` / `refresh_period_ms`), `renew_lock`,
`release_lock` and `get_lock`. Every operation is scoped by the `RequestContext` tenant and
namespace.

| Backend | Type | Feature |
|---------|------|---------|
| In-memory | `MemoryLockManager` | always |
| SQLite / PostgreSQL | `sql::SqlLockManager` (`new_sqlite`, `new_postgres`) | `sql-backend` |
| Redis | `redis::RedisLockManager` (hash + Lua scripts) | `redis-backend` |
| DynamoDB | `ddb::DynamoDBLockManager` (conditional writes) | `ddb-backend` |

`create_lock_manager_from_runtime` builds the manager from `RuntimeConfig.locks_provider`.

Semantics shared by every backend (enforced by `locks/conformance.rs`):
- Acquire is atomic; the same holder re-acquiring a live lock gets it back unchanged.
- Renew requires the holder and a live lock; `version` is not checked, so a stale version from
  another task of the same holder still extends the lease. Metadata is replaced only when the
  renewal supplies some.
- Release requires holder and current version; `delete_lock = false` keeps the row unlocked.
- A new holder starts with empty metadata.

Backend differences: Redis keys expire with the lease, so renewing an expired lock reports
`LockNotFound` (others: `LockExpired`), and `get_lock` returns `None` once expired (others
return the stale row with its expiry time). SQL and DynamoDB decide expiry from the client
clock at one-second granularity; Redis uses a server-side TTL.

Tests: `cargo test -p plexspaces-keyvalue --all-features --lib locks` runs memory and SQLite;
PostgreSQL, Redis and DynamoDB run with `-- --ignored` and `PLEXSPACES_TEST_POSTGRES_URL`,
`PLEXSPACES_TEST_REDIS_URL` or `PLEXSPACES_TEST_DYNAMODB_ENDPOINT`.

## Testing

```bash
cargo test -p plexspaces-keyvalue --all-features --lib          # SQLite, object storage (local files, in-memory), locks (memory, SQLite)
# PostgreSQL / Redis / DynamoDB run with `-- --ignored` and an endpoint:
PLEXSPACES_TEST_POSTGRES_URL=postgres://postgres:pw@localhost:5432/postgres \
PLEXSPACES_TEST_REDIS_URL=redis://localhost:6379 \
PLEXSPACES_TEST_DYNAMODB_ENDPOINT=http://localhost:8000 AWS_REGION=us-east-1 \
  cargo test -p plexspaces-keyvalue --all-features --lib -- --ignored
```
Benchmarks: `cargo bench -p plexspaces-keyvalue --features sql-backend` (see `benches/README.md`).

## References

- [Architecture](../../docs/architecture.md), [Detailed design](../../docs/detailed-design.md)
- Implementation: `crates/keyvalue/src/` (locks in `src/locks/`); trait: `crates/common/src/keyvalue_store.rs`
- Shared conformance suites: `src/conformance.rs`, `src/locks/conformance.rs`
