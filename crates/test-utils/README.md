# plexspaces-test-utils

Test helpers shared across the workspace so no crate re-defines them. Use it only from `[dev-dependencies]`:

```toml
plexspaces-test-utils = { workspace = true }
```

It depends only on `plexspaces-proto`, `plexspaces-common`, `plexspaces-service-traits`, `tonic`/`tokio-stream` (stub peers) and `syn` (source scans), so any crate above those can use it without a cycle.

```mermaid
flowchart LR
  T[your crate's tests] --> TU[plexspaces-test-utils]
  TU --> build[messages, actors, fixtures]
  TU --> sync[wait, net, env, test_db]
  TU --> fake[stubs and faulty fakes]
  TU --> guard[source_scan, route_scan, service_guards]
```

| Module | Provides |
|--------|----------|
| `messages` | `create_test_message` (and `_str`, `_with_ttl`), `create_call_message`, `create_cast_message` |
| `actors` | Test `ActorId`s and `RequestContext`s; `proto_facet` (a proto `Facet` from string pairs); `virtual_actor_type_spec` |
| `fixtures` | The checked-in calculator and ping/echo dispatch WASM components from `crates/wasm-runtime/tests/fixtures`. A missing file panics: it means a broken checkout |
| `wait` | `wait_until` / `wait_for` (poll a condition on the real clock, no sleeps), `wait_until_paused` / `wait_for_paused` and `run_in_virtual_time` for `start_paused` tests, `HANG_GUARD`. See [Testing](../../docs/testing.md) |
| `net` | `reserve_free_port` (loopback port the OS picked), `wait_until_listening` |
| `env` | `EnvGuard` sets or unsets process env vars and restores them on drop, even on panic (also mark the test `#[serial]`: env is process-global); `setup_aws_local_env` |
| `test_db` | `TestDb`: a private SQLite file deleted on drop. Tests must use it or `sqlite::memory:`, never the default database path ([Testing](../../docs/testing.md#database-isolation)) |
| `service_guards` | Skip-if-unavailable probes (DynamoDB Local, LocalStack, Redis, NATS, Kafka, Postgres, object store, Firecracker, Docker), endpoint readers and the `skip_if_unavailable!` macro |
| `stub_peers` | `StubPeer`: real `ApplicationService` and `ServiceLinkService` gRPC servers on a loopback port, with configured answers and a record of received calls. Use a second one to prove a node is never dialed |
| `object_registry_stub` | `TenantNodeRowRegistry`: holds a tenant-owned NODE row, which the real registries refuse to store |
| `faulty_object_registry` | An object registry that fails, panics or parks on removal, fails listings, or counts calls |
| `blob_stub` | A blob service that records the scope of every call |
| `purge_failures` | Services whose scoped purge fails, to test cleanup that reports each failure |
| `source_scan` | Guard-test helpers over the `crates/` tree: find and parse Rust files, tell test-only items apart |
| `route_scan` | `RouteScan`: the axum route registrations in a file's production code, compared in tests with the `RouteDecl` tables. Unreadable paths and macros are reported, never skipped ([Security](../../docs/security.md#route-tables)) |

See [Testing](../../docs/testing.md) and [Architecture](../../docs/architecture.md).
