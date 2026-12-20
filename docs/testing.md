# Testing Guide

## Overview

PlexSpaces has comprehensive test coverage including unit tests, integration tests, and example tests. All tests are designed to run offline without requiring external services (except where explicitly noted).

## Running Tests

### Run All Tests

```bash
# Full verification: Cargo workspace + polyglot SDK tests (recommended before commit)
make test

# Fast local Rust test loop (prefers cargo-nextest when installed)
# Note: Rust crates only (does not run Python / TypeScript / Go SDK tests)
make test-fast

# Fast local compile verification without full linking/test execution
make check
```

**What `make test` runs:**

1. **Rust workspace** — `cargo nextest` when installed, otherwise `cargo test`: **`--lib`** and **`--tests`** for the workspace members (`--all-features`, `CARGO_TEST_FEATURES`), which include `plexspaces-sdk` / `plexspaces-sdk-macros`; the crates under `examples/` are not workspace members (`exclude = ["examples/*"]` in `Cargo.toml`) and are built by `make test-examples`. Ignored tests do not run (Docker- and service-dependent tests run only when asked for: `make test-package PACKAGE=<crate>` or `make test-filter FILTER=<name>` include them, minus the benchmarks; see [Benchmarks](#benchmarks)). Tuplespace and selected services integration tests use reduced parallelism via the nextest configuration in `.config/nextest.toml`.
2. **Polyglot SDKs** (not Cargo packages):
   - **`sdks/go`**: `go test ./...`
   - **`sdks/typescript`**: `npm test` (installs dependencies if needed)
   - **`sdks/python`**: `pytest` in **`VENV_PATH`** (default `~/venv`); `make test` fails when `$VENV_PATH/bin/activate` is missing. `SKIP_SDK_TESTS=1` skips all three SDK suites

For Python SDK tests, install dev dependencies (e.g. `pip install -e sdks/python[dev]` or `make proto-install-deps` for the default venv).

### Run Unit Tests Only

```bash
# Fastest repo-level compile pass
make build-fast

# Run only library unit tests (fastest)
cargo test --lib --all-features --workspace

# Run tests for specific package
cargo test --lib -p plexspaces-wasm-runtime
```

### Build Performance Defaults

The repository uses a single shared top-level `target/` directory for workspace crates, examples, and scripts. Local development paths also enable incremental compilation by default.

- `make build`, `make test`, `make build-fast`, and `make test-fast` all reuse the shared `target/`
- `cargo-nextest` is used automatically when installed for faster test scheduling
- `sccache` is used automatically when installed for compiler artifact caching
- `CARGO_BUILD_JOBS` controls build parallelism and `CARGO_TEST_JOBS` can be set separately for test runs

### Run Integration Tests

#### WASM Integration Tests (Offline)

All WASM integration tests run offline using in-memory services:

```bash
# Run all WASM integration tests (one test binary, `tests/all_tests.rs`, with the files of
# `tests/suite/` as modules)
cargo test --package plexspaces-wasm-runtime --test all_tests --no-fail-fast

# Run one suite by module name
cargo test --package plexspaces-wasm-runtime --test all_tests suite::blob_host_functions_integration
cargo test --package plexspaces-wasm-runtime --test all_tests suite::new_host_functions_integration
cargo test --package plexspaces-wasm-runtime --test all_tests suite::durability_host_functions_integration
cargo test --package plexspaces-wasm-runtime --test all_tests suite::messaging_host_functions_integration
cargo test --package plexspaces-wasm-runtime --test all_tests suite::wasm_component_integration
cargo test --package plexspaces-wasm-runtime --test all_tests suite::integration_tests
cargo test --package plexspaces-wasm-runtime --test all_tests suite::grpc_integration
```

#### Other Integration Tests (May Require Services)

```bash
# Run the ignored tests of every workspace crate (these need external services)
make test-integration

# Note: Some integration tests require:
# - Embedded object store / S3-compatible endpoint (for blob storage tests)
# - Redis (for distributed tests)
# - Kafka (for messaging tests)
# Workspace `make test` includes the integration test binaries; tests that need live services are
# `#[ignore = "reason"]` (see Test Rules below), so `make test` does not run them.
```

### Run Example Tests

```bash
# Build the Rust embedded examples (Go/Python/TypeScript WASM examples are verified by running
# each example's test.sh against a started node, or ./examples/test_all.sh)
make test-examples

# Compile-check the Rust WASM example apps (their runtime tests are each app's test.sh,
# run against a started node)
make test-wasm
```

### Testing Examples with and without Auth

Examples and HTTP/gRPC APIs should be tested both with auth disabled and with auth enabled to ensure tenant/namespace handling is correct.

- **Auth disabled** (e.g. `PLEXSPACES_DISABLE_AUTH=1`): tests may provide `tenant_id` out of band and `namespace` in the request. No JWT required.
- **Auth enabled**: `tenant_id` is required (from JWT or request); `namespace` is optional. RequestContext validation rejects empty `tenant_id` when auth is enabled.

Run the server with auth disabled for local/testing, then run example scripts (e.g. registry, task-queue). Run again with auth enabled and valid JWT to verify API behavior.

### Run Tests with Output

```bash
# Show test output (useful for debugging)
cargo test --package plexspaces-wasm-runtime --test blob_host_functions_integration -- --nocapture

# Run specific test
cargo test --package plexspaces-wasm-runtime --test blob_host_functions_integration test_blob_upload -- --nocapture
```

## Test Organization

### Unit Tests

Unit tests are in `src/` directories with `#[cfg(test)]` modules:
- Fast execution
- No external dependencies
- Test individual functions and modules

### Integration Tests

Integration tests are in `tests/` directories:
- Test complete workflows
- Use in-memory services when possible
- May require external services (clearly documented)

### WASM Integration Tests

Located in `crates/wasm-runtime/tests/`:

1. **`blob_host_functions_integration.rs`** - Blob storage operations
   - Tests all 7 WIT blob methods: upload, download, delete, exists, list, metadata, copy
   - Uses LocalFileSystem (offline)

2. **`new_host_functions_integration.rs`** - KeyValue, ProcessGroups, Locks, Registry
   - Uses SqlKVStore (sqlite::memory:), MemoryLockManager (offline)

3. **`durability_host_functions_integration.rs`** - Journaling/durability
   - Uses SqliteJournalStorage on `:memory:` (offline)

4. **`messaging_host_functions_integration.rs`** - Messaging operations
   - Uses MockMessageSender (offline)

5. **`wasm_component_integration.rs`** - Component model
   - Tests component loading and instantiation

6. **`integration_tests.rs`** - Behavior routing and channels
   - Uses the real in-memory `ChannelServiceImpl` (offline)

7. **`grpc_integration.rs`** - gRPC deployment service
   - Uses localhost only (offline)

## Test Design Principles

### Offline-First

All WASM integration tests are designed to run offline:
- ✅ No network access required
- ✅ No SSL certificates required
- ✅ No external services required
- ✅ Uses in-memory services (LocalFileSystem, SQLite in-memory, etc.)

### In-Memory Services

Tests use in-memory implementations:
- **Blob Storage**: `LocalFileSystem` with temp directories
- **KeyValue**: `SqlKVStore` on `sqlite::memory:`
- **Locks**: `MemoryLockManager`
- **Journaling**: `SqliteJournalStorage` on `:memory:`
- **Messaging**: `MockMessageSender`
- **Channels**: `ChannelServiceImpl` (in-memory, tenant-scoped)

### Database Isolation

Tests must use `TestDb` (`plexspaces_test_utils::test_db`) or `sqlite::memory:`; never the default
database location (`PLEXSPACES_BASE_DIR` or `~/plexspaces/db/plexspaces.db`). Parallel tests that
share that file race on its migrations and locks and leave state behind for later runs.

`TestDb` gives each test a private temporary directory, deleted on drop (also when the test fails).
Declare the guard before anything that opens the database so the node drops first:

```rust
use plexspaces_test_utils::test_db::TestDb;

let test_db = TestDb::new();
let node = NodeBuilder::new("my-node")
    .with_shared_db_connection_string(test_db.url())
    .build()
    .await;
```

- `NodeBuilder` tests: `with_shared_db_connection_string(test_db.url())`, or `with_in_memory_backends()`
  when the test needs no file.
- APIs that take a `ReleaseSpec` (`Node::set_release_spec`, `create_default_service_locator`,
  `initialize_services`): pass `test_db.release_spec()`. `create_default_service_locator` already
  defaults to `sqlite::memory:` when the spec has no `runtime.db`.
- Helpers that build a node return the guard with it, for example `-> (TestDb, Arc<Node>)`, and callers
  bind `let (_db, node) = ...` so the node drops before the directory.
- Never hard-code `/tmp/*.db`, `./*.db` or a fixed file name, and keep `tempfile` guards alive for the
  whole test.

To check a crate, run its tests with `HOME` pointing at an empty directory and confirm that
`$HOME/plexspaces` is not created.

### Waiting and Time in Tests

Tests never use a real sleep or a wall-clock reading to decide when something has happened, and
never assert an elapsed duration. Use, in this order:

- **Await the real completion**: the reply of an `ask`, `JoinHandle`, a lifecycle event, a mailbox
  `dequeue()`. A message queued behind another in one actor's mailbox is processed after it, so a
  query sent after a signal needs no wait.
- **Signals**: `Notify`, `oneshot`, `Barrier`, `mpsc`. Prefer them to polling.
- **Injected or paused time** for time-based behavior: `plexspaces_common::{Clock, ManualClock}`
  or `#[tokio::test]` with `tokio::time::pause()` / `advance()`. Pause **after** SQLite setup:
  SQLite I/O runs on blocking threads, and a runtime waiting for it auto-advances a paused clock.
  That also fires time limits that only guard the I/O, such as the pool's 30 second connection
  acquire timeout, so a test that waits for time to pass *while code under test queries SQLite*
  runs the future under `wait::run_in_virtual_time(future)`, which keeps the runtime busy and
  moves the clock only by 1 ms per poll (and resumes the clock when the future is done); keep such
  waits to seconds.
  Expiry timestamps in code under test must read `tokio::time::Instant` (or a `Clock`) to be
  testable this way.
- **A hang guard**, when nothing offers a signal. The bound is `HANG_GUARD` (30 s,
  `plexspaces_test_utils::wait`) and is never an expectation of how long the thing takes: the wait
  returns as soon as its condition holds.

Shared helpers (`plexspaces-test-utils`):

| Helper | Use |
|--------|-----|
| `net::wait_until_listening(addr, deadline)` | A server started on another task accepts connections: retries the connect, sleeping only between refused attempts and inside the deadline. For a test that owns a `Node`, await `Node::wait_ready` instead. Do not write another connect-and-sleep loop. |
| `net::reserve_free_port()` | A loopback port the OS picked, for a server the test starts. The listener is dropped before the port is returned (the server binds its own address), so a collision is possible but rare; if one is ever seen, retry the start with a new port, do not add sleeps. |
| `wait::wait_until(deadline, \|\| async { cond })` | State that changes on another task and announces nothing. Re-checks after `yield_now`, never after a sleep. Real time only: the deadline is read from the clock, so under `start_paused` it is never reached. |
| `wait::wait_for(deadline, \|\| async { Some(value) })` | Same, returning the value that satisfied the wait. |
| `wait::wait_until_paused` / `wait::wait_for_paused(deadline, ...)` | The same waits for a `#[tokio::test(start_paused = true)]` test: each miss yields and advances the clock by `PAUSED_STEP` (1 ms), so timers of other tasks fire and the deadline is reached (`None`/`false` after `deadline` of virtual time). Pure timer logic only; with SQLite I/O in flight use `run_in_virtual_time`. A separate function, not detection inside `wait_for`, so the test states its clock. |
| `wait::run_in_virtual_time(future)` | Runs a future that waits on timers (and may query SQLite) on a paused clock that moves 1 ms per poll, so a wait of `n` ms costs `n` polls and no real time. |

Node test support (`crates/node/tests/suite/test_helpers.rs`): `start_node_until_listening`
(returns a `RunningNode` guard that aborts the node's task on drop, or the error `start()` gave up
with), `wait_until_registered` (woken by the actor registry's lifecycle events), `wait_for_down` and
`down_already_delivered` (a `__DOWN__` is delivered inside the call that terminates the actor, so
"none arrived" is asserted without waiting).
Auth-ON node (`grpc_auth_startup_tests`): `auth_node` + `start` give a started node with a JWT key, `tenant_token(key, tenant, admin, namespaces)` mints any tenant's token; `wasm_auth_deploy_tests` uses them to deploy the real dispatch component (over HTTP upload and over gRPC, whose deploy methods take module-sized messages while every other method stays at 5 MiB).

Database time (workflow storage): the SQL stale predicate and the poison-execution backoff
(`not_before`) read the DATABASE's clock, which no test clock reaches. The workflow conformance
suite ages rows instead of waiting: `StorageControl::age_row(ctx, id, seconds)` moves the stored
heartbeat and `not_before` into the past on SQLite and DynamoDB, and the runner unit tests do the
same through the crate-private `SqlWorkflowStorage::age_row`.

Rules of thumb: a negative assertion ("nothing arrived") is checked after the call that would
have delivered it has returned, not after waiting. For a `tokio::sync::Notify` poll `notified()`
once with `futures::FutureExt::now_or_never` (a stored wake is a permit, so `Some` means a wake
happened and `None` means none did); never `timeout(1 ms, notified())`
(`host_functions.rs`, `alarm_set_rejects_times_the_reminder_store_cannot_hold`). Use a probe that must come first (see
`assert_nothing_dialled` in `grpc_auth_two_node_tests.rs`) rather than polling once. Timeouts passed
to `ask` in tests are hang guards too (30 s), not latency budgets.

### Benchmarks

Wall-clock budgets (latency percentiles and the like) are machine dependent, so they live in tests
marked `#[ignore = "benchmark"]` and **named `bench_*`**
(`crates/services/tests/actor_service/routing_latency_tests.rs`). The name matters: neither
nextest filtersets nor libtest can see an ignore reason, so the `bench_` prefix is what the
Makefile selects on.

- `make test` and `make test-examples` do not run ignored tests, benchmarks included.
- `make test-package` and `make test-filter` run the other ignored tests (external services) but
  skip `bench_*` (nextest: `-E 'not test(~bench_)'`, `cargo test`: `--skip bench_`).
- `make test-bench` runs only the benchmarks, one at a time and with output
  (`--run-ignored only -E 'test(~bench_)'`); `make test-bench PACKAGE=plexspaces-services` narrows it
  to a crate. Without nextest it falls back to `cargo test -- --ignored --test-threads=1 bench_`.

A new benchmark must be `#[ignore = "benchmark"]` and start with `bench_`, or `make test-bench`
will not find it and `make test-package` will run it. The actor throughput and latency benchmarks
(`crates/actor/tests/performance_tests.rs`) follow the same convention, so
`make test-bench PACKAGE=plexspaces-actor` runs them.

### Test Rules

1. **No early-return skips.** A test never returns early or prints "skipping" when its fixture
   (a service, binary, file) is missing: that reports a pass for a test that did not run. A
   missing fixture is a hard failure, or the test is `#[ignore = "reason"]` and runs only when
   asked for (`make test-package` / `make test-filter` include ignored tests, benchmarks
   excluded). Run `make test` with services up or down and the result must mean the same thing.
   Example: the calculator component is a checked-in fixture
   (`plexspaces_test_utils::fixtures::calculator_wasm_bytes()`), so
   `concurrent_messages_tests.rs`, `sequential_calls_tests.rs`, `wasm_reentrance_safety_tests.rs`
   and `wasm_component_integration.rs` in `crates/wasm-runtime/tests/suite` fail hard on any load,
   instantiation, message or timeout error. Such tests assert observable results (each concurrent
   request gets the sum of its own operands) and never an elapsed duration; a tolerant "accept an
   error or a timeout" branch makes a test vacuous (the calculator needs a metrics-accepting
   `GuestMessageSender`).
   `crates/dashboard/tests/suite/dashboard_wasm_deployment_with_actors_tests.rs` follows the same
   rule: its two tests are `#[ignore = "expensive full WASM deployment integration test"]`, start
   the node with `Node::wait_ready` (no HTTP-wait loop) and fail hard on a deploy or request error.
   Assertions on failures name the error kind or code (`TimerError::TooManyPending`, the
   `"code":"actor-not-found"` of a guest registry call), not a bare `is_err()`.
2. **Ports come from `plexspaces_test_utils::net::reserve_free_port`.** Tests never hard-code a
   port or bind and drop a listener to "find" one inline. (The wasm-runtime tests bind only on
   port 0; the `http://test:8000`-style strings in `new_host_functions_integration.rs` are
   registry address values that are never dialled, so they stay literals.) No test defines a
   private copy of the helper.
3. **Process-wide environment changes go through `EnvGuard` plus `#[serial]`.** `EnvGuard`
   (`plexspaces_test_utils::env`) restores the variables on drop, also when the test fails;
   `#[serial]` keeps other tests in the process from observing the change. Where the node builder
   has the option, use it instead of the variable: the dashboard WASM tests build their nodes with
   `NodeBuilder::with_auth_disabled()` and no environment change. Cleanup lives in `Drop`
   rather than in statements at the end of the test body, because a failed assertion skips
   trailing `remove_var` calls and leaves the variable set for every later test of the process.
   The guard serializes nothing itself: every test that uses it, and every test that reads the
   variables it touches, is `#[serial]`.
4. **`setup_aws_local_env` sets process-global variables.** It defaults `AWS_ENDPOINT_URL` (and
   the DynamoDB, SQS and S3 endpoint variables) to the local emulator, so any aws-sdk client built
   in that test process without an explicit endpoint goes to the emulator. Callers pass endpoints
   explicitly. This is one function by decision, not one per service.
5. **`internal_request(...)` in the node-to-node tests is a call-kind marker.** It is the
   metadata marker (`plexspaces_actor::internal_request`) that the test client puts on a request
   a node makes for itself; it does not build `RequestContext::internal()`, and tests use
   tenant-scoped contexts.

### Nextest Configuration

`cargo nextest` reads `.config/nextest.toml` by default (the Makefile passes no
`--config-file`). Policy:

- **`retries = 0`.** A test that fails once is a defect (flaky or racy) and is fixed, not
  retried; a retry would hide it and make a green run mean less.
- `fail-fast = true`, with profiles `default`, `ci` and `local` (`NEXTTEST_PROFILE`, default
  `local`). Test output is shown immediately for failures only.
- `tuplespace-serial` and `services-integration-serial` test groups run those tests one at a
  time (environment variables and fixed ports).
- A 60 s slow-timeout period terminates a test after 15 periods (15 minutes).

### Targeted Test Commands

During development run only what changed, one cargo job at a time, with
`env -u PLEXSPACES_DISABLE_AUTH -u PLEXSPACES_JWT_SECRET CARGO_BUILD_JOBS=3` in front:

| Scope | Command |
|-------|---------|
| Any crate | `cargo check -p <crate> --all-targets`, `cargo test -p <crate> --lib`, `cargo test -p <crate> --tests` |
| Whole workspace compile | `cargo check --workspace --all-targets` |
| node | `cargo test -p plexspaces-node --lib`; `--test node_integration_tests <filter>`; `--test heartbeat_integration` |
| workflow | `cargo test -p plexspaces-workflow --lib`; `--test integration_tests`; `cargo check -p plexspaces-workflow --features ddb-backend --all-targets` |
| services | `cargo check -p plexspaces-services --lib --all-targets`; `cargo test -p plexspaces-services --lib <filter>` |
| dashboard | `cargo test -p plexspaces-dashboard --test all_tests` |
| wasm-runtime | `cargo test -p plexspaces-wasm-runtime --features component-model --test all_tests` |
| journaling | `cargo test -p plexspaces-journaling --lib`; compression tests need `--features all-compression` |
| actor (DynamoDB) | `cargo check -p plexspaces-actor --features ddb-backend --all-targets` |
| firecracker | `cargo check -p plexspaces-node --features firecracker --all-targets` |
| DynamoDB workflow tests | `make test-aws-local` (needs DynamoDB Local) |

### Service Availability Helpers

`plexspaces_test_utils::service_guards` probes whether an external service is reachable. The
`skip_if_unavailable!` macro built on it skips a test when a service is missing, which conflicts
with Test Rule 1, so no test uses it; a test that needs an external service is
`#[ignore = "reason"]` or fails hard.

**Available Guard Functions** (`plexspaces_test_utils::service_guards`):
- `redis_available()` - Redis (localhost:6379)
- `nats_available()` - NATS (localhost:4222)
- `kafka_available()` - Kafka (localhost:9092)
- `postgres_available()` - PostgreSQL (localhost:5432)
- `dynamodb_local_available()` - DynamoDB Local (localhost:8000)
- `localstack_available()` / `sqs_simulator_available()` - LocalStack (localhost:4566)
- `object_store_available()` - S3-compatible object store endpoint (`BLOB_ENDPOINT` or localhost:9000)
- `firecracker_available()` - Firecracker binary + kernel + rootfs

**Usage of the macro (not used by any test)**:
```rust
use plexspaces_test_utils::service_guards::redis_available;
use plexspaces_test_utils::skip_if_unavailable;

#[tokio::test]
async fn test_with_redis() {
    skip_if_unavailable!(redis_available().await, "Redis");
    // ... test code that requires Redis
}
```

**Running tests that need services**:
```bash
# Start services (e.g., with docker-compose)
docker-compose up -d redis nats kafka

# Run the ignored tests that need them
make test-integration
```

### Tests That Need External Services

These tests are `#[ignore = "reason"]` and run only when asked for (`make test-package`,
`make test-filter`, `make test-integration`):
- AWS/S3-compatible blob storage tests (require embedded object store or S3 endpoint running)
- Distributed tests (require Redis/Kafka/NATS)
- Firecracker tests (require Firecracker binary + kernel + rootfs)
- Network-based tests (require external endpoints)

### Outbound TLS tests

The transport rules are in [security.md](security.md) ("Outbound TLS").

- `crates/grpc-middleware/tests/node_transport_auth_test.rs` runs a real TLS handshake against a CA generated in the test and shows the node token is attached over TLS, withheld from plaintext destinations, and never sent to a plaintext peer by a TLS-configured manager.
- `crates/node/tests/suite/grpc_mtls_two_node_tests.rs` builds node 1's connection manager from a release spec by the production wiring and dials a tonic server that requires a client certificate (node 2; the node never terminates TLS inbound, so it is not a `Node`):
  - a certificate of the peer's CA reaches the peer;
  - a certificate of another CA, a missing certificate, an expired one and a not-yet-valid one are refused by the peer (`Unknown`/"transport error", 0 calls reach the service);
  - a peer certificate that does not name `plexspaces.local`, that is signed by another CA or that is expired is refused by node 1 (`Unavailable`, 0 calls sent).
- The expired and not-yet-valid certificates come from `CertificateGenerator::generate_server_cert_valid_between(common_name, sans, not_before, not_after)`, which takes std `SystemTime` arguments so callers need no `time` dependency (rejected: `rcgen`/`time` dev-dependencies in the node tests).

## Test Coverage

### WASM Host Functions

All WASM host functions are tested:

- ✅ **Blob**: upload, download, delete, exists, list, metadata, copy
- ✅ **KeyValue**: get, put, delete, exists, list-keys, increment, compare-and-swap
- ✅ **ProcessGroups**: create_group, join_group, leave_group, get_members, publish_to_group
- ✅ **Locks**: acquire, renew, release, try_acquire, get_lock
- ✅ **Registry**: register, unregister, lookup, discover, heartbeat
- ✅ **Durability**: persist, persist_batch, checkpoint, get_sequence, is_replaying, read_journal, compact
- ✅ **Messaging**: link, unlink, monitor, demonitor
- ✅ **Channels**: send_to_queue, receive_from_queue, publish_to_topic
- ✅ **TupleSpace**: write, read, take, watch

## Troubleshooting

### Tests Fail with SSL Errors

**Cause**: Cargo trying to download dependencies

**Solution**: 
```bash
# Point cargo at your system CA bundle (for example SSL_CERT_FILE or CARGO_HTTP_CAINFO)
# Or use offline mode if dependencies are cached
cargo test --offline
```

### Tests Fail with "Service not configured"

**Cause**: Test trying to use service that wasn't set up

**Solution**: Check test setup - all integration tests include proper service initialization

### Tests Try to Download Dependencies

**Cause**: Dependencies not cached

**Solution**: 
```bash
# Build first to cache dependencies
cargo build
# Then run tests
cargo test
```

### Integration Tests Require External Services

**Cause**: Some integration tests need an S3-compatible object store, Redis, or Kafka

**Solution**: 
- `make test` does not run them (they are ignored)
- Start the required services and run `make test-integration` (or `make test-package PACKAGE=<crate>`)

## Best Practices

1. **Run `make test` before committing** - Ensures all offline tests pass
2. **Use `--nocapture` for debugging** - See test output when debugging failures
3. **Run specific test suites** - Faster feedback during development
4. **Check test coverage** - Use `make test-coverage` to verify coverage requirements

## Related Documentation

- `crates/wasm-runtime/tests/README.md` - WASM test details
- `crates/grpc-middleware/src/cert_gen.rs` and `crates/node/tests/suite/grpc_mtls_two_node_tests.rs` - TLS/mTLS certificates for tests are generated at runtime with rcgen
- `Makefile` - Test targets and commands

## Make shortcuts

- `make quick` runs the `plexspaces-actor` lib tests; `make test-crate CRATE=<package>` runs the lib tests of one crate; `make test-byzantine` runs the Byzantine Generals example tests (`examples/rust/embedded/byzantine`).
- Cluster tests wait on `SwimProtocol::subscribe_changes` (membership change notifications), never on sleeps or polling.
