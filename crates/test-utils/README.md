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
| `env` | `EnvGuard`: `set` / `unset` process environment variables for a test and restore the previous values on drop, also when the test panics (the environment is process-global, so such tests must also be `#[serial]`); `setup_aws_local_env` for tests that use local AWS (DynamoDB Local / LocalStack) |
| `fixtures` | The checked-in calculator actor component of `crates/wasm-runtime/tests/fixtures`: `calculator_wasm_path()` and `calculator_wasm_bytes()` (read once per process; a missing file panics, since a checkout without it is broken) |
| `wait` | `HANG_GUARD`, `wait_until`, `wait_for` (poll a condition on the real clock, never sleep), `wait_until_paused` / `wait_for_paused` (the same for `start_paused` tests: each miss advances the clock 1 ms) and `run_in_virtual_time` (a paused clock that moves 1 ms per poll, safe with SQLite I/O in flight; see [Testing](../../docs/testing.md)) |
| `net` | `reserve_free_port` (a loopback port the OS picked) and `wait_until_listening` (a started server accepts connections) |
| `test_db` | `TestDb`: a private SQLite file (`path`, `url`, `release_spec`) deleted on drop; tests must use it or `sqlite::memory:`, never the default database location (see [Testing](../../docs/testing.md#database-isolation)) |

The crate depends only on `plexspaces-proto`, `plexspaces-common` and `plexspaces-service-traits`, so
any crate above those can use it without creating a cycle. Main docs:
[Architecture](../../docs/architecture.md), [Getting started](../../docs/getting-started.md).
