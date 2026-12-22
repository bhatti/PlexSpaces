# plexspaces-keyvalue

Tenant-scoped key-value storage and lease-based distributed locks, with SQL, Redis, DynamoDB and
object-storage backends. The trait `KeyValueStore` lives in `plexspaces-common`, so actors,
facets and the WASM host can use a store without depending on a backend. Not a TupleSpace: reads
are non-destructive and keys are exact.

```mermaid
flowchart LR
  A[Actors, facets,<br/>WASM host.kv_put] --> T[KeyValueStore / LockManager<br/>in plexspaces-common + locks]
  T --> S[sql: SQLite, PostgreSQL]
  T --> R[redis]
  T --> D[ddb: DynamoDB]
  T --> B[blob: S3, GCS, Azure, local files]
```

Used by the process-group registry, the object registry, WASM actor state and the service locator.

## Tenancy

Every operation takes a `RequestContext`. Keys are scoped to `(tenant_id, namespace)` in every
backend; nothing is visible across either boundary. An empty `tenant_id` is refused with
`TenantRequired` (`LockError::TenantRequired` for locks).

## Semantics (identical on every backend)

`src/conformance.rs` runs against each backend and defines them:

- `list_keys` matches a literal, case-sensitive prefix (`%`, `_`, `*` are ordinary characters).
- TTL has whole-second granularity, rounded up; a zero TTL is already expired. `put` clears a TTL;
  `cas` and `increment` keep it.
- `increment` stores an 8-byte big-endian `i64`, creates the key at `delta`, is atomic and rejects
  non-counters. Overflow is `SerializationError("counter overflow")` (`FAILED_PRECONDITION` over gRPC).
- `cas` is atomic; `expected = None` means "must not exist".
- `multi_get` keeps the caller's order (`None` for missing); `multi_put` is not atomic on DynamoDB
  and object storage.

## Backends

| Backend | Type | Feature | Layout |
|---------|------|---------|--------|
| SQLite / PostgreSQL | `sql::SqlKVStore` | `sql-backend` | table `kv_store` keyed `(tenant_id, namespace, key)`; migrations in `db/migrations` |
| Redis | `redis::RedisKVStore` | `redis-backend` | `kv:{prefix}:{tenant}:{namespace}:{key}` plus per-scope index set `kvidx:…`; Lua for `cas`/`increment`/pruning |
| DynamoDB | `ddb::DynamoDBKVStore` | `ddb-backend` | `pk = {tenant}#{namespace}`, `sk = key`; conditional writes; table `{prefix}keyvalue` |
| Object storage | `blob::BlobKVStore` | `blob-backend` | `{prefix}/keyvalue/t{tenant}/n{namespace}/k{key}`; expiry in the object body |

`create_keyvalue_store_from_runtime` picks the backend from `RuntimeConfig.keyvalue_provider`
(falling back to `RuntimeConfig.db`); `create_keyvalue_store(BackendType)` builds one directly.

Gotchas (the reasons are in each backend's module docs):
- **SQL**: `list_keys` combines `LIKE … ESCAPE` with an exact `substr` check because SQLite's `LIKE`
  ignores ASCII case. Every 32nd TTL write sweeps the caller's expired rows (best-effort).
- **Redis**: `list_keys` scans only the scope's index set, never the keyspace. Keys that lapse
  through TTL leave stale members that each `SSCAN` page prunes. Keys written before the index
  existed are not listed until rewritten.
- **DynamoDB**: expired items are invisible before lazy deletion; `increment` is a conditional
  read-modify-write because `ADD` does not support binary.
- **Object storage**: `LocalFileSystem` has no conditional puts, so `cas`/`increment` are atomic only
  among writers sharing one `BlobKVStore`. Uppercase is escaped in object names so case-insensitive
  filesystems cannot merge keys. Every 64th `put_with_ttl` sweeps expired objects (best-effort).
  `BLOB_PREFIX` defaults to `$HOME/plexspaces/blob`.

Rows in `kv_store` come from the object registry (namespace `application:<app>@<node>`, key
`ObjectType:object_id`, protobuf value) and WASM actor state (namespace = actor id, key chosen by
the actor). Filter by `namespace` when inspecting.

## Locks (`plexspaces_keyvalue::locks`)

`LockManager`: `try_acquire_lock` (one attempt), `acquire_lock` (retries per
`additional_wait_time_ms` / `refresh_period_ms`), `renew_lock`, `release_lock`, `get_lock`.
Backends: `MemoryLockManager` (always), `sql::SqlLockManager`, `redis::RedisLockManager`,
`ddb::DynamoDBLockManager`; `create_lock_manager_from_runtime` reads `RuntimeConfig.locks_provider`.

Shared semantics (`locks/conformance.rs`):
- Acquire is atomic; the same holder re-acquiring a live lock gets it back unchanged. A new holder
  starts with empty metadata.
- Renew needs the holder and a live lock; `version` is not checked. Metadata is replaced only when
  the renewal supplies some.
- Release needs holder and current version; `delete_lock = false` keeps the row, unlocked.

Differences: Redis keys expire with the lease, so renewing an expired lock gives `LockNotFound`
(others: `LockExpired`) and `get_lock` returns `None` once expired. SQL and DynamoDB judge expiry
from the client clock at one-second granularity; Redis uses a server-side TTL.

## Testing

```bash
cargo test -p plexspaces-keyvalue --all-features --lib   # SQLite, object storage (local, in-memory), memory locks
# PostgreSQL / Redis / DynamoDB run with `-- --ignored` plus an endpoint:
PLEXSPACES_TEST_POSTGRES_URL=postgres://postgres:pw@localhost:5432/postgres \
PLEXSPACES_TEST_REDIS_URL=redis://localhost:6379 \
PLEXSPACES_TEST_DYNAMODB_ENDPOINT=http://localhost:8000 AWS_REGION=us-east-1 \
  cargo test -p plexspaces-keyvalue --all-features --lib -- --ignored
```

Benchmarks: `cargo bench -p plexspaces-keyvalue --features sql-backend` (`benches/README.md`).

See [architecture](../../docs/architecture.md), [services](../../docs/services.md) and the trait in
`crates/common/src/keyvalue_store.rs`.
