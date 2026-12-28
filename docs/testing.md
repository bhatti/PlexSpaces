# Testing Guide

This guide shows how to run PlexSpaces tests and how to write new ones that are fast, offline and never flaky.
Rule of thumb: a test waits on a signal or on controlled time, never on a real sleep.
Code: `crates/test-utils` (helpers), `.config/nextest.toml`, `Makefile` (`test*` targets), `examples/*/apps/*/test.sh`.

## Contents

1. [Kinds of tests](#kinds-of-tests)
2. [Running tests](#running-tests)
3. [Writing a test](#writing-a-test)
4. [Waiting and time in tests](#waiting-and-time-in-tests)
5. [Database isolation](#database-isolation)
6. [Test rules](#test-rules)
7. [Tests that need external services, and benchmarks](#tests-that-need-external-services-and-benchmarks)
8. [Example test.sh scripts](#example-testsh-scripts)
9. [Auth on and off](#auth-on-and-off)
10. [Troubleshooting](#troubleshooting)

Related: [getting started](getting-started.md), [security](security.md), [durability](durability.md), [metrics](metrics.md), [examples](../examples/README.md).

---

## Kinds of tests

| Kind | Where | Notes |
|---|---|---|
| Unit | `#[cfg(test)] mod tests` at the bottom of the source file | Fast, no external services |
| Integration | `crates/<name>/tests/` | Complete workflows; in-memory services when possible. Several crates use one binary `tests/all_tests.rs` with files in `tests/suite/` as modules |
| Doc tests | `///` examples in source | Compiled by `cargo test --doc`; use `no_run` where a node is needed |
| Example tests | `examples/<lang>/apps/<name>/test.sh` and Rust example crates | Run against a started node, see [below](#example-testsh-scripts) |
| Benchmarks | `#[ignore = "benchmark"]` tests named `bench_*` | Never part of `make test` |
| SDK tests | `sdks/go`, `sdks/typescript`, `sdks/python` | `go test`, `npm test`, `pytest` (needs `pip install -e 'sdks/python[dev]'`) |

Everything in `make test` is designed to run **offline**, with in-memory or temporary services.

---

## Running tests

During development, run only what you changed, one cargo job at a time:

```bash
cargo check -p <crate> --all-targets
cargo test -p <crate> --lib                 # unit tests of one crate
cargo test -p <crate> --tests               # its integration tests
cargo test -p plexspaces-node --all-features --test node_integration_tests <filter>
cargo test -p plexspaces-wasm-runtime --test all_tests suite::durability_host_functions_integration
cargo test -p plexspaces-journaling --lib --features all-compression   # compression tests need the features
```

Use `CARGO_BUILD_JOBS=3` to keep the machine responsive; add `-- --nocapture` to see Rust test output. **Run `cargo test -p <crate> --all-features` for every crate a change touches**: `make test` builds with all features, and some tests exist only there (for example the outbox service tests in `plexspaces-channel`), so a run with the default or a partial feature set can pass while `make test` fails. The thin-worker kill test starts a helper process (`crates/node/tests/bin/thin_worker_probe.rs`, feature `test-probe`); `--all-features` builds it.

**Python SDK tests.** `pip install -e 'sdks/python[dev]'` (the `dev` extra has `pytest`, `pytest-asyncio` and `websockets`), then `cd sdks/python && pytest tests/test_ws_thin_client.py` for the thin client or `pytest` for all (`-s` shows output).

Whole-repository targets (slow, run them before a merge):

| Command | What it does |
|---|---|
| `make test` | Rust workspace (`--lib` and `--tests`, all features) plus the Go, TypeScript and Python SDK tests (`SKIP_SDK_TESTS=1` skips SDKs; Python needs `$VENV_PATH/bin/activate`). Deletes SQLite files it finds under the repo (3 levels deep) first |
| `make test-fast` | Rust only, uses `cargo-nextest` when installed |
| `make test-crate CRATE=<package>`, `make quick` | Lib tests of one crate; `quick` runs `plexspaces-actor` |
| `make test-package PACKAGE=<crate>`, `make test-filter FILTER=<name>` | Include ignored tests that need services, but skip `bench_*` |
| `make test-integration` | The ignored tests of every crate (need services) |
| `make test-bench [PACKAGE=<crate>]` | Only benchmarks, one at a time |
| `make test-examples` | Builds the Rust embedded examples. It does **not** run any `test.sh` |
| `make test-wasm` | Compile-checks the Rust WASM example apps |
| `make check`, `make build-fast` | Fast compile verification |
| `make test-coverage` | Coverage (targets: core 98 percent, critical 95, extensions 85) |

Build output goes to one shared `target/` for crates, examples and scripts. `cargo-nextest` and `sccache` are used automatically when installed.

**Nextest policy** (`.config/nextest.toml`): `retries = 0` (a test that fails once is a defect, not something to retry), `fail-fast = true`, serial groups for tuple space and some service tests, and a hang kill after 15 slow-timeout periods of 60 s.

---

## Writing a test

**Start a real node in memory**, as the examples do:

```rust
use plexspaces_sdk::{NodeBuilder, RequestContext, RequestContextExt};

#[tokio::test]
async fn counter_increments() {
    let node = NodeBuilder::new("test-node")
        .with_clustering_enabled(false)
        .with_in_memory_backends()
        .build_started()
        .await;
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    // spawn an actor with plexspaces_sdk::spawn(&ctx, node.service_locator(), ...)
    node.shutdown(std::time::Duration::from_secs(5)).await.unwrap();
}
```

Always use a real tenant and namespace in `RequestContext::new_without_auth`; never `RequestContext::system_admin()`. `NodeBuilder::with_auth_disabled()` avoids touching environment variables.

**Smaller pieces.** `plexspaces_actor::TestServiceLocatorStub` is a service locator that provisions nothing (optional getters return `None`, authentication is on) for code that only needs the trait.

**Helper crate `plexspaces-test-utils`** (`crates/test-utils/src`):

| Module | Use |
|---|---|
| `test_db::TestDb` | A private temporary database per test |
| `wait` | `wait_until`, `wait_for`, `run_in_virtual_time`, `HANG_GUARD` |
| `net` | `reserve_free_port`, `wait_until_listening` |
| `env::EnvGuard` | Set environment variables and restore them on drop |
| `actors`, `messages` | `create_test_actor_id`, `create_test_request_context`, `default_test_context`, `create_call_message`, `create_cast_message` |
| `fixtures` | Checked-in fixtures such as `calculator_wasm_bytes()` |
| `object_registry_stub`, `faulty_object_registry`, `stub_peers`, `blob_stub` | Stubs and fault injection |
| `route_scan`, `source_scan` | Source scans that keep HTTP route tables complete |

**Test the durable path** by spawning with `SqliteJournalStorage::new(":memory:")` (see [durability](durability.md)).

---

## Waiting and time in tests

Never use a real `sleep`, never decide success by wall-clock time, and never assert an elapsed duration. Use these, in order:

1. **Await the real completion.** The reply of an `ask`, a `JoinHandle`, a lifecycle event, a mailbox `dequeue()`. A message queued behind another in one actor's mailbox runs after it, so a query sent after a signal needs no wait.
2. **A signal.** `tokio::sync::{Notify, oneshot, Barrier, mpsc}` instead of polling.
3. **Controlled time** for time-based behavior: `#[tokio::test(start_paused = true)]` with `tokio::time::advance(...)`, or the injected `plexspaces_common::{Clock, ManualClock}`. Production code under test must read `tokio::time::Instant` or a `Clock` to be testable this way. Pause **after** SQLite setup: SQLite I/O runs on blocking threads, and a runtime waiting for them auto-advances a paused clock. For a wait that overlaps SQLite queries use `wait::run_in_virtual_time(future)`.
4. **A hang guard** only when nothing signals. `HANG_GUARD` is 30 s; it is a limit for a hung test, never an expectation of how long a step takes. Timeouts passed to `ask` in tests are hang guards too.

```rust
#[tokio::test(start_paused = true)]
async fn expires_after_ttl() {
    // ... enqueue ...
    tokio::time::advance(std::time::Duration::from_millis(200)).await; // instant, no real wait
    // assert on the expiry
}
```

Helpers: `net::wait_until_listening(addr, deadline)` for a server on another task (for a `Node`, await `Node::wait_ready`), `net::reserve_free_port()` for a port the OS picked, `wait::wait_until(deadline, || async { cond })` for state that changes on another task and announces nothing (re-checks after `yield_now`, real time only), and `wait::wait_until_paused` for paused-time tests.

**Negative assertions** ("nothing arrived") are checked after the call that would have delivered it returned, not after waiting. For a `Notify`, poll `notified()` once with `now_or_never`; never `timeout(1 ms, ...)`. Cluster tests wait on `SwimProtocol::subscribe_changes`, never on sleeps.

**Database time.** Where SQL compares against the database's clock (workflow stale and backoff checks), age rows with `StorageControl::age_row` instead of waiting.

---

## Database isolation

Use `TestDb` or `sqlite::memory:`. Never the default database (`PLEXSPACES_BASE_DIR` or `~/plexspaces/db/plexspaces.db`): parallel tests sharing it race on migrations and leave state behind.

```rust
use plexspaces_test_utils::test_db::TestDb;

let test_db = TestDb::new();                       // declare first: dropped last
let node = NodeBuilder::new("my-node")
    .with_shared_db_connection_string(test_db.url())
    .build()
    .await;
```

- APIs taking a `ReleaseSpec`: pass `test_db.release_spec()`.
- Helpers that build a node return the guard with it, e.g. `-> (TestDb, Arc<Node>)`, so the node drops before the directory.
- Never hard-code `/tmp/*.db` or `./*.db`.
- To check a crate, run its tests with `HOME` pointing at an empty directory and confirm `$HOME/plexspaces` is not created.

---

## Test rules

1. **No early-return skips.** A test never returns early or prints "skipping" when a fixture is missing, because that reports a pass for a test that did not run. A missing fixture is a hard failure, or the test is `#[ignore = "reason"]`. The `skip_if_unavailable!` macro conflicts with this and is not used.
2. **Ports from `reserve_free_port`.** Never hard-code a port or bind-and-drop inline.
3. **Environment changes go through `EnvGuard` plus `#[serial]`.** The guard restores variables on drop even if the test fails; every test that touches those variables is `#[serial]`. Prefer a `NodeBuilder` option over an environment variable.
4. **Assert observable results**, naming the error kind (`TimerError::TooManyPending`), not a bare `is_err()`. Never accept "an error or a timeout".
5. **`internal_request(...)`** in node-to-node tests is a call-kind marker, not a tenant context. Tests use tenant-scoped contexts.
6. **`setup_aws_local_env`** sets process-global variables; pass endpoints explicitly in callers.
7. **TDD:** write the failing test first, then the code. Do not mark work done while any test fails.

---

## Tests that need external services, and benchmarks

Tests needing a service are `#[ignore = "reason"]` and run only with `make test-package`, `make test-filter` or `make test-integration`:

| Needs | Guard in `service_guards` |
|---|---|
| Redis (6379), NATS (4222), Kafka (9092), PostgreSQL (5432) | `redis_available()`, `nats_available()`, `kafka_available()`, `postgres_available()` |
| DynamoDB Local (8000), LocalStack (4566) | `dynamodb_local_available()`, `localstack_available()` |
| S3-compatible object store | `object_store_available()` |
| Firecracker binary, kernel and rootfs | `firecracker_available()` |

`make test-aws-local` runs the DynamoDB workflow tests against DynamoDB Local.

**Benchmarks** hold wall-clock budgets, which depend on the machine, so they are `#[ignore = "benchmark"]` **and named `bench_*`** (the name is what the Makefile filters on). `make test` and `make test-examples` never run them; `make test-bench [PACKAGE=<crate>]` runs them one at a time.

---

## Example test.sh scripts

Each Go, Python and TypeScript app in `examples/<lang>/apps/<name>/` has `build.sh`, `undeploy.sh` and `test.sh`. `make test-examples` does **not** run these. `examples/test_all.sh [go|python|rust|typescript] [-c]` runs `build.sh`, `undeploy.sh` and `test.sh` for every example (`-c` resumes from the last failure). The shared helpers are in `examples/test-common.sh`.

```mermaid
flowchart LR
    B["build.sh: build WASM"] --> N["Node reachable?"]
    N --> J["gen-test-jwt.sh: token"]
    J --> D["Deploy via /api/v1/applications/deploy"]
    D --> S["Ask actors, assert replies"]
    S --> U["undeploy.sh"]
```

Steps a good `test.sh` follows:

1. Build the WASM module into the shared `target/`.
2. Check that a node answers on the port (`HTTP_PORT`, passed as the first argument or environment variable).
3. Get a token with `scripts/gen-test-jwt.sh` (`eval $(...)` sets `PLEXSPACES_TEST_TOKEN`; the tenant, user, admin flag, roles and namespaces come from `PLEXSPACES_TEST_*` variables; a non-admin token has no `admin` role). Do not hide failures with `|| true`.
4. Undeploy any earlier copy, deploy, and retry the deploy a few times.
5. Ask actors at `http://localhost:$HTTP_PORT/api/v1/actors/<app-id>/<name>:<ActorType>/ask`, and hard-fail (`exit 1`) on any error response or wrong value.
6. Poll for state with a bounded wait on the response, not a fixed sleep.

**Running a test.sh safely**

- Start a **scratch node pair on two local ports of your own**, and run a multi-node example against that pair only. Do not reuse the ports of a node you rely on for other work.
- Start a node with `./scripts/server.sh <port>` (default 8091; the log is `plexspaces-node-<port>.log`). For auth-on runs use `release-auth.yaml` and `PLEXSPACES_JWT_PRIVATE_KEY_FILE=certs/jwt-es256.pem`.
- Use a scratch `HOME` for the node so test runs never touch your real `~/plexspaces` data.
- Multi-node examples that deploy with `seed_nodes` need those addresses in `runtime.security.application_seed_node_allowlist` when authentication is on ([security](security.md#application-seed-nodes)).
- After a run, read the node log and check for `ERROR` or unexpected `WARN` lines.

---

## Auth on and off

Test APIs and examples both ways:

- **Auth off** (`PLEXSPACES_DISABLE_AUTH=1` or `NodeBuilder::with_auth_disabled()`): no JWT; the tenant is the constant `default` unless the request names one.
- **Auth on:** a valid token is required, the tenant comes from it, and an empty tenant is rejected. Mint tokens with `scripts/gen-test-jwt.sh` or `plexspaces jwt-create` ([security](security.md#jwt-claims-http-and-grpc)).

In Rust tests the auth-on node helpers are in `crates/node/tests/suite` (`auth_node`, `tenant_token(key, tenant, admin, namespaces)`). Auth-on tests of the outbound node transport use real TLS handshakes with certificates generated at runtime (`CertificateGenerator`): `crates/grpc-middleware/tests/node_transport_auth_test.rs` and `crates/node/tests/suite/grpc_mtls_two_node_tests.rs`.

### Outbound TLS tests

These show that the node token is attached over TLS, withheld from plaintext destinations, and never sent to a plaintext peer by a TLS-configured manager. The two-node test also checks that a peer certificate from another CA, an expired one, a not-yet-valid one, or one that does not name `plexspaces.local` is refused (`CertificateGenerator::generate_server_cert_valid_between` builds the time-shifted certificates). Rules: [security](security.md#node-to-node-authentication).

---

## Troubleshooting

| Symptom | Fix |
|---|---|
| SSL errors while building | Point cargo at your CA bundle (`SSL_CERT_FILE`, `CARGO_HTTP_CAINFO`) or build offline once dependencies are cached |
| "Service not configured" | The test needs a service; use `with_in_memory_backends()` or start the service and run `make test-integration` |
| A test passes alone and fails in the full run | Shared state: a fixed port, the default database, or an environment variable. Use `reserve_free_port`, `TestDb`, `EnvGuard` with `#[serial]` |
| A test hangs | Replace the sleep or poll with a signal; the hang guard is 30 s |
| `make test` deleted a `.db` file | It removes SQLite files under the repo before running; keep data elsewhere |

Python SDK tests need dev dependencies (`pip install -e sdks/python[dev]` or `make proto-install-deps`). WASM test details: [crates/wasm-runtime/tests/README.md](../crates/wasm-runtime/tests/README.md).
