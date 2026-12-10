# plexspaces-test-utils

Shared helpers for tests across the workspace, so each crate does not re-define them. Use it only
from `[dev-dependencies]`:

```toml
plexspaces-test-utils = { workspace = true }
```

| Module | Provides |
|--------|----------|
| `messages` | `create_test_message`, `create_test_message_str`, `create_test_message_with_ttl`, `create_call_message`, `create_cast_message` |
| `actors` | `create_test_actor_id`, `create_named_actor_id`, `create_test_request_context`, `default_test_context`; `proto_facet(facet_type, &[(key, value)])` (a proto `Facet` from string pairs) and `virtual_actor_type_spec(actor_type, namespace, tenant_id, facets)` (the `ActorSpawnSpec` of a type-level virtual actor definition, for `register_virtual_actor_definition`) |
| `env` | `EnvGuard`: `set` / `unset` process environment variables for a test and restore the previous values on drop, also when the test panics (the environment is process-global, so such tests must also be `#[serial]`); `setup_aws_local_env`, the one setup for tests that use local AWS (DynamoDB Local / LocalStack): defaults region, dummy credentials and the `DYNAMODB_ENDPOINT_URL`, `SQS_ENDPOINT_URL`, `S3_ENDPOINT_URL` and `AWS_ENDPOINT_URL` endpoints when unset |
| `service_guards` | Skip-if-unavailable probes for integration tests: `dynamodb_local_available`, `localstack_available` / `sqs_simulator_available`, `redis_available`, `nats_available`, `kafka_available`, `postgres_available`, `object_store_available`, `firecracker_available`, `docker_available`, the matching `get_*_endpoint` / `get_*_url` readers and the `skip_if_unavailable!` macro (at the crate root: `plexspaces_test_utils::skip_if_unavailable!`) |
| `fixtures` | The checked-in calculator and two-class dispatch (`PingActor`, `EchoActor`) actor components of `crates/wasm-runtime/tests/fixtures`: `calculator_wasm_path()`/`calculator_wasm_bytes()` and `dispatch_test_wasm_path()`/`dispatch_test_wasm_bytes()` (read once per process; a missing file panics, since a checkout without it is broken) |
| `wait` | `HANG_GUARD`, `wait_until`, `wait_for` (poll a condition on the real clock, never sleep), `wait_until_paused` / `wait_for_paused` (the same for `start_paused` tests: each miss advances the clock 1 ms) and `run_in_virtual_time` (a paused clock that moves 1 ms per poll, safe with SQLite I/O in flight; see [Testing](../../docs/testing.md)) |
| `net` | `reserve_free_port` (a loopback port the OS picked) and `wait_until_listening` (a started server accepts connections) |
| `test_db` | `TestDb`: a private SQLite file (`path`, `url`, `release_spec`) deleted on drop; tests must use it or `sqlite::memory:`, never the default database location (see [Testing](../../docs/testing.md#database-isolation)) |
| `source_scan` | Guard-test helpers over the `crates/` source tree: `crates_dir`, `rust_files_under`, `read_source`, `parse_source`, `parse_file_at` and `is_test_only` (a `#[cfg(test)]` or `#[test]` item) |
| `route_scan` | `RouteScan::of_file` / `of_path`: the axum route registrations (`route`, `nest`, `nest_service`, `merge`, `route_service`, `fallback`, `fallback_service`, each a `RegistrationKind`, also inside macro bodies and as `Router::route(r, p, h)`) in the production code of a file, with the path (literal, named constant or unresolved), the methods of a `get(h).post(h2)` chain and the handler names; a path it cannot read and a macro it cannot parse are reported, never skipped. `RouteScan::outside(allowed)` lists the registrations whose kind is not in `allowed`, so a crate that registers no routes of its own can allow only the kinds it needs. `names_used_by_fn` lists which of some names a function uses (it does not follow helpers). Used by the route-table tests, see [Security: Route tables](../../docs/security.md#route-tables) |
| `object_registry_stub` | `TenantNodeRowRegistry`: an object registry whose only NODE row, for any id, belongs to a tenant (the real registries refuse to store one), with `TENANT_NODE_ROW_ADDRESS` as the address nothing may dial |
| `stub_peers` | `StubPeer::start(StubPeerConfig { applications, service_link_pages })`: a real `ApplicationService` + `ServiceLinkService` gRPC server on a loopback port the stub binds itself. Register `peer.address()` as a node's address in the node table, run the code under test, then read `peer.calls()` / `peer.subjects_of("GetApplicationStatus")`. `shutdown()` (or drop) stops it. Use a second stub as the address of a thin or tenant node to prove it is never dialed |

The crate depends only on `plexspaces-proto`, `plexspaces-common`, `plexspaces-service-traits`,
`tonic` / `tokio-stream` (the stub peers) and `syn` (the source scans), so
any crate above those can use it without creating a cycle. Main docs:
[Architecture](../../docs/architecture.md), [Getting started](../../docs/getting-started.md).
