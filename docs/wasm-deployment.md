# WASM Deployment Guide

## Overview

PlexSpaces supports deploying WebAssembly (WASM) applications from multiple languages (Rust, Python, TypeScript/JavaScript, Go) via HTTP multipart upload or gRPC, following industry best practices for large file uploads.

**📖 For comprehensive polyglot development guide covering all languages, WIT abstractions, and examples, see [Polyglot WASM Development Guide](polyglot.md)**

**Native Rust actors** (embedded in the node, not compiled to WASM) use the [Rust SDK](sdk.md#rust-sdk): annotations such as `#[gen_server_actor]`, `#[handler]`, `#[plexspaces_handlers]`, plus SDK spawn helpers like `spawn`, `spawn_with_facets`, and `spawn_with_storage`. For Rust WASM deployment, use the same SDK macro family in WASM mode (for example `#[gen_server_actor(wasm)]` and `#[plexspaces_handlers(wasm)]`) so the SDK generates the framework-owned WIT bindings instead of hand-written exports.

**Quick Start**: See [Complete Deployment Workflow](#complete-deployment-workflow) below for a complete workflow showing how to start an empty node, deploy a WASM application, and verify deployment via the dashboard.

## Architecture

### Node-Local Application Metrics

Deployed WASM applications report node-local benchmark and runtime counters through
`ApplicationMetrics`. This is the source of truth for application-level summaries returned by
`GetApplicationStatus`.

`ApplicationMetrics` is intentionally extensible:

- `actor_counts`: counts by role/type on the current node
- `message_count`, `error_count`: node-local totals
- `counter_metrics`: application-defined counters such as `scatter_gather_rounds` or
  `tuple_operations`
- `latency_totals_ms`, `latency_max_ms`, `latency_samples`: raw latency aggregates keyed by metric
  type such as `worker.compute`, `worker.coordination`, or `leader`

For multi-node WASM examples such as `heat_diffusion`, each node records its own metrics locally and
the leader aggregates them by calling `application-get-status` on all participating nodes. This
avoids any shared-database assumption and keeps per-node accounting aligned with deployment topology.

### Namespace

The namespace scopes all actors within an application and is used to construct actor IDs. It is **always the `application_id`** of the deploy: there is no separate `namespace` form field, and a `namespace` key in `app-config.toml` is rejected as unknown.

- Actor IDs use the canonical format: **`name//actor_type::namespace@node_id`**
- The HTTP actor routes use the same value: `/api/v1/actors/{application_id}/{actor_type}`

**Example**: An application deployed with `application_id=my-app` to node `node-1`, whose default worker actor type is `my_app_wasm`, has actors with IDs like `my-app//my_app_wasm::my-app@node-1`.

```bash
zip -j /tmp/my-app.zip my_actor.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=my-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/my-app.zip"
```

### WASM Dependencies Verification

**✅ WASM actors only use SDK/WIT-safe APIs** - they do NOT embed host runtime services or hand-written ABI glue:

- ✅ **SDK-generated WIT bindings**: Actors call framework services through SDK wrappers generated from WIT
- ✅ **Standard Library**: Actors can use their language's standard library (e.g., Python's `json`, Rust's `std`)
- ❌ **No Host Runtime Dependencies**: WASM modules do NOT embed `plexspaces-node`, Tokio runtimes, or direct gRPC clients - the framework is provided by the host runtime

**Example (Python Actor):**
```python
# ✅ Correct - only uses standard library and WIT
import json  # Standard library

def handle_request(from_actor: str, message_type: str, payload: bytes) -> bytes:
    # Uses WIT host functions (provided by runtime)
    # host.send_message(...)  # WIT import
    # host.tuplespace_write(...)  # WIT import
    
    # Uses standard library
    request = json.loads(payload.decode('utf-8'))
    return json.dumps({'result': 42}).encode('utf-8')
```

**Example (Rust Actor):**
```rust
use plexspaces_sdk::{
    gen_server_actor, handler, json, plexspaces_handlers, ActorContext, BehaviorError, Message,
    Value,
};

#[gen_server_actor(wasm)]
struct CounterActor {
    value: i64,
}

#[plexspaces_handlers(wasm)]
impl CounterActor {
    #[handler("get")]
    async fn get(&mut self, _ctx: &ActorContext, _msg: &Message) -> Result<Value, BehaviorError> {
        Ok(json!({ "value": self.value }))
    }
}
```

### File Size Considerations

**Python-compiled WASM files are large (30-40MB)** because:
- `componentize-py` bundles the entire Python runtime
- This is expected and normal for Python-to-WASM compilation
- The runtime is shared across all Python actors on a node

**Size Comparison by Language:**

| Language | WASM Size | Runtime Size | Use Case |
|----------|-----------|--------------|----------|
| Rust | 100KB-1MB | Minimal | Production, performance-critical |
| Go | 2-5MB | Small | Good balance |
| JavaScript/TypeScript | 500KB-2MB | Medium | Web integration |
| Python | 30-40MB | Large | Rapid prototyping, ML |

**Size Reduction Options:**
1. **Use `wasm-opt`** (recommended):
   ```bash
   wasm-opt -Oz --strip-debug calculator_actor.wasm -o calculator_actor_opt.wasm
   # Typically reduces size by 20-40%
   ```

2. **Use Rust/Go/JavaScript** instead of Python for smaller WASM files

3. **Optimize Python code**:
   - Remove unused imports
   - Use minimal dependencies
   - Consider PyPy for smaller runtime (if supported)

## Deployment Methods

### Method 1: HTTP Multipart Upload (Recommended for Large Files)

**Best Practice**: Use HTTP multipart/form-data for large file uploads (>5MB), similar to document uploads in production applications.

**Endpoint**: `POST http://localhost:8000/api/v1/applications/deploy`

**Content-Type**: `multipart/form-data`

**Body Size Limit**: 200MB compressed zip (see `crates/node/src/http_routes/deploy_routes.rs`)

**Decompressed size limit**: the entries the deploy uses (a top-level `*.wasm`, `app-config.toml`, `static/...`) may inflate to 200 MiB in total (the size of the upload limit), counted in the bytes actually inflated, not in the sizes the zip headers declare (a header can understate its entry). A declared size over the remaining budget is refused before inflating; otherwise each read stops one byte past the remaining budget, so a lying header cannot make the node inflate more than the cap. Each entry buffer is reserved from the declared size, never more than the remaining budget plus one byte, so the memory held is the cap plus allocator slack (an entry with an understated header can still double its buffer once while it grows). The refusal is `400` with "Zip decompressed content exceeds 200 MB limit". Entries that are not used (`./app-config.toml`, `x/app-config.toml`, `APP-CONFIG.TOML`, files outside `static/`) are never inflated and cannot replace the config; their names are still checked for path traversal.

**Entry count limit**: a zip with more than 10,000 entries (files and directories) is refused with `400` ("Zip has N entries; the limit is 10000"), checked from the central directory before any entry is read.

**Concurrency limit**: the zip is unpacked on the blocking thread pool, not on an async worker, and at most 4 deploys run past the upload at the same time. The slot is taken once the upload has been read and is held until the deploy ends (unpack, static-file registration and the deploy call), because the unpacked files stay in memory that long; it is released on every exit, including errors and panics. A deploy that finds all 4 slots taken is answered at once with `503 Service Unavailable` and `Retry-After: 5`; it does not queue. A panic in the unpack is a neutral `500` "Deploy unpack failed". Undeploy is not limited.

Memory bound: each of the 4 deploys holds its input zip (up to the 200 MiB body limit) plus its unpacked files (up to the 200 MiB cap), about 1.6 GiB worst case for the deploy path. Uploads in flight are not counted by the slot; each is bounded by the 200 MiB body limit. The multipart read converts the received bytes with `Vec::from(Bytes)`, which reuses the allocation when the buffer is not shared and copies otherwise, so a second copy may briefly exist. The entry-count limit is checked right after the archive is opened, so parsing the central directory of a hostile zip is not capped by it; the 200 MiB body limit and the slot bound that cost.

**Authentication**: when authentication is enabled on the node (the default for `release-auth.yaml`), every request to this endpoint (and to `DELETE /api/v1/applications/{application_id}`) must carry `Authorization: Bearer <JWT>`; the application is deployed under the tenant in the token. Generate a development token with `plexspaces jwt-create` or `scripts/gen-test-jwt.sh`. The examples below show the header as `-H "Authorization: Bearer $TOKEN"`; omit it only when the node runs with authentication disabled.

**Fields**:
- `application_id` (required): Unique application identifier. Only alphanumerics, hyphens, underscores and dots are allowed. It is also the application's namespace (see [Namespace](#namespace)) and the key used for undeploy and status.
- `app_file` (required): zip (multipart file upload, max 200MB) holding a top-level `*.wasm` module, an optional `app-config.toml` and an optional `static/` directory. Create it with `zip -j app.zip my_actor.wasm app-config.toml`. The server reads only `application_id`, `version`, `behavior_kind` and `app_file`; any other form field, including `name`, is ignored. The deploy takes no application name: the application is its `application_id`, and the module is named from `application_id` and `version`. There is no separate config form field.
- `version` (optional): Application version; defaults to `1.0.0`.
- `behavior_kind` (optional): OTP-style behavior of the default worker (e.g. `GenEvent` for event-handler actors; logs show `EventHandler`). It only applies when the default spec is generated.

**ApplicationSpec source**:
- **With `app-config.toml` in the zip**: the spec (supervisor tree, `seed_nodes`, `[[required_service_links]]`, ...) comes from that file, parsed with `application_id` as the application name; `version` falls back to the form `version` (default `1.0.0`) when the file has none. A file that is not valid (see [app-config.toml keys](#app-configtoml-keys)) is rejected with `400 Bad Request` and the parse error. If the file defines no `[supervisor]`, the default supervisor below is added. A `tenant_id` key in the file is rejected for HTTP deploys: the tenant comes from the token. `static_mount` is ignored; static files are always served at `/apps/{tenant}/{application_id}/` (the tenant is the token's).
- **Without `app-config.toml`**: the spec is `create_default_application_spec(name, version, behavior_kind)` (`crates/services/src/application_service/default_spec.rs`), called with the `application_id` as `name`:
  - `name` = the `application_id`, `version` = the form `version`, `description` = `"WASM application: {application_id}"`
  - type `ACTIVE`, `enabled` and `auto_start` true, graceful shutdown with a 60 second timeout
  - one supervisor, strategy `one_for_one`, `max_restarts` 5, with a single permanent child of role `worker`, named after `name`, whose actor type is `name` lower-cased with characters other than `a-z 0-9 - _` replaced by `_`, plus a `_wasm` suffix (`calculator` becomes `calculator_wasm`), and the given `behavior_kind`
  - no dependencies, no environment variables, no required service links (so `http-fetch` is refused for every link)

### app-config.toml keys

One parser reads the application file on every path: the HTTP deploy route, the CLI and the apps-directory loader (`plexspaces_node::wasm_apps_loader`). It is strict, like the release YAML's unknown-field rule:

- An **unknown key** anywhere is an error naming the key and its table, with the accepted keys. A misspelled `max_restarts` fails the deploy instead of running with the default.
- An unknown `strategy` or `restart` value is an error listing the accepted values (`strategy`: `one_for_one`, `one_for_all`, `rest_for_one`; `restart`: `permanent`, `transient`, `temporary`; case-insensitive).
- A facet that does not parse (unknown key, missing `type`, wrong type) is an error naming the child and the facet index; no facet is skipped.
- Numbers are range-checked, never cast: `max_restarts`, `max_restart_window_seconds` and a child's `shutdown_timeout_seconds` are integers in `0..=4294967295`; a facet `priority` is an `i32`.
- **Tenant comes from the token.** A `tenant_id` key is an error for API deploys (HTTP route and CLI). Only the apps-directory loader honours it, and only as a check against the tenant directory the file lives in (a mismatch is rejected; absent takes the directory's tenant).
- The CLI reads the file with `load_app_spec_file`, which refuses a file over 1 MiB (the HTTP route applies the same limit to the `app-config.toml` entry of the zip and answers `400`; it refuses a declared size over the limit before inflating and reads at most one byte past it, so a zip header that understates the size cannot make the node inflate more; the apps-directory loader reads a persisted spec through the same capped reader, so an oversize file is refused with "is larger than ..." and only that application is skipped), a file that is not a regular file and a file that is not UTF-8; an absent `version` stays empty there so the caller can tell it from a given one (the HTTP route then takes the form's version, default `1.0.0`; the apps-directory loader `1.0.0`). `plexspaces deploy --config` parses the file locally before reading the module or connecting, sends the whole spec over gRPC (or the unchanged file inside the zip over HTTP for large modules), and fails when `--version` and the file's `version` differ. See [CLI deploy](cli.md#deploy-application).

| Table | Key | Type | Meaning |
|---|---|---|---|
| top level | `version` | string | Application version; default `1.0.0` |
| top level | `tenant_id` | string | Apps-directory loader only; rejected for API deploys |
| top level | `description` | string | Human-readable description |
| top level | `seed_nodes` | array of strings | gRPC addresses to connect to on deploy |
| top level | `dependencies` | array of strings | Registered applications of the same tenant that start first |
| top level | `start_timeout_seconds` | integer >= 0 | Limit for one start; unset or 0 means the default |
| top level | `shutdown_timeout_seconds` | integer >= 0 | Own limit for stopping the application, at node shutdown AND at undeploy (an undeploy request's `timeout` wins over it, then the node's grace period applies when it is unset); unset or 0 means the node's remaining grace period at shutdown; values above 3600 are cut to 3600 |
| top level | `env` | table of strings | Application-level environment variables |
| top level | `supervisor` | table | Supervision tree (below) |
| top level | `restart_policy` | table | Restart of the whole application after its tree failed (below); unset: it is marked failed and left |
| top level | `static` | table | Static files (below); `mount` is ignored by the HTTP route |
| top level | `required_service_links` | array of tables | Node-wide service links the guests may use via `http-fetch` |
| top level | `allowed_namespaces` | array of strings | Extra namespaces of the application's own tenant its code may message and spawn in (see below) |
| [restart_policy] | `max_restarts` | integer | Restarts allowed within the window; 0 (default) never restarts |
| [restart_policy] | `window_seconds` | integer >= 0 | Sliding window the restarts are counted in; unset or 0 means 60, at most 3600 |
| [restart_policy] | `backoff_seconds` | integer >= 0 | Wait between stop and start; unset or 0 means 1, at most 3600 |
| [supervisor] | `strategy` | string | Default `one_for_one` |
| [supervisor] | `max_restarts` | integer | Default 10 |
| [supervisor] | `max_restart_window_seconds` | integer | Default 60 |
| [supervisor] | `children` | array of tables | `[[supervisor.children]]` |
| [[supervisor.children]] | `name` | string | Instance name (required unless `id`) |
| [[supervisor.children]] | `id` | string | Alias of `name` |
| [[supervisor.children]] | `actor_type` | string | Behavior class (required) |
| [[supervisor.children]] | `role` | string | Default `worker` |
| [[supervisor.children]] | `restart` | string | Default `permanent` |
| [[supervisor.children]] | `shutdown_timeout_seconds` | integer | Unset: the supervisor's maximum graceful stop (40 s); see [Application shutdown](detailed-design.md#application-shutdown) |
| [[supervisor.children]] | `behavior_kind` | string | OTP-style behavior (`GenServer`, `GenEvent`, `Workflow`, ...) |
| [[supervisor.children]] | `args` | table | Passed to the actor; non-string values use their TOML text |
| [[supervisor.children]] | `facets` | array of tables | Facets attached to the child |
| facet | `type` | string | Facet type (required) |
| facet | `priority` | integer | Default 50 |
| facet | `config` | table | Facet settings; values become strings (arrays and tables as JSON) |
| [static] | `mount` | string | Directory of static files |
| [[required_service_links]] | `link_name` | string | Non-empty name of a node-wide link (required) |
| [[required_service_links]] | `policy_template` | string | Optional policy template |

**`allowed_namespaces`**: deployed code runs in the application's own namespace and may send and spawn only there. List the other namespaces of the SAME tenant it must reach (`allowed_namespaces = ["shared"]`; the release YAML `applications:` entry uses the same key). Explicit names only: `*`, an empty name or an invalid name is rejected, and the tenant is never part of the grant. The extras apply to sends and spawns; links and monitors stay in the own namespace. An API deploy is refused with `PERMISSION_DENIED` for an extra the deployer's own namespace grant does not cover (a deployer cannot hand code more reach than it has); a spec the operator owns (apps directory, release YAML) may name any namespace of its tenant. A denied send reaches the guest as the fixed message `namespace is not allowed for this caller` ([polyglot](polyglot.md)). `WasmRuntimeService/DeployModule` stays TenantAdmin only and has no namespace: a module is inert until an application carries it with a grant, so the grant lives on the application. Rejected alternative: keying the module store by tenant and namespace (it duplicates identical code per scope and moves no authority).

`enabled`, `auto_start`, `type` and `metadata` are release-config (YAML) settings; they are not keys of this file and are rejected as unknown. A deploy through the API or the CLI starts the application immediately, and the apps-directory loader starts every application it registers, so neither key could change anything; they only control which release-config applications the node starts at boot. Rejected alternative: accepting them as inert keys, which is the bug class the strict parser removed (a file saying `auto_start = false` that still starts).

**Resource Limits**:
- Fuel limits are configured via `WasmConfig.limits.max_fuel` (default: 10 billion units). Fuel units are version-dependent: wasmtime 48 meters about 15x more units for the same work than wasmtime 25, so a `max_fuel` tuned on an older runtime may be too small after an upgrade (the Python guest's start-up alone costs 16 to 32 million units; a budget below that cannot even start it). Size `max_fuel` by measuring the guest's heaviest message on the runtime you deploy, then leave a wide margin; the default needs no change. The budget applies to each message an actor handles (it is not used up over the actor's lifetime); a message that exceeds it fails with `wasm trap: all fuel consumed by WebAssembly` in the error text. Debug builds of a guest burn far more fuel than release builds, so a handler that loops over a large workload in one call (a benchmark) may need a release build or a smaller workload per call
- For operations requiring heavy JSON serialization or complex computations, increase fuel limits
- Fuel is consumed during execution (ops, memory access, calls)
- Zero = unlimited (not recommended for untrusted code)
- Wall-clock limit: `WasmConfig.limits.max_execution_time` (unset or zero = none) bounds each guest call (`init`, `handle`, `get-state`, `set-state`) in real time, host calls it waits on included; fuel only counts instructions the guest executes, so a guest blocked in a host call (for example an ask with a long timeout) is stopped only by this limit. On expiry the instance is treated as trapped: the call fails with `exceeded max_execution_time`, the actor stops and its supervisor restarts it. Counted in `plexspaces_wasm_call_timeouts_total`
- Modules are compiled once per node start and cached by content hash (measured 18 ms Rust, 64 ms Go, about 0.7 s TypeScript and Python); there is no ahead-of-time image setting

**ApplicationSpec Usage**:
- The ApplicationSpec is passed to `WasmApplication::new(application_id, version, module_hash, runtime, Some(spec))`, which implements the `Application` trait; the application's name, namespace and registry key all come from `application_id`
- Used for supervisor tree initialization (if specified in config)
- Used for environment variables (if specified in config)
- Follows the Erlang-style application model where applications are the unit of deployment
- Matches the pattern used by the `wasm-calculator` example, ensuring consistent application deployment

`ApplicationManager` stores the deployed application under `(tenant, name)` (names are unique per tenant, so two tenants can deploy the same name independently), and object-registry uses that same identifier for registration and cleanup. Undeploy, status and list act on the applications of the caller's tenant only; another tenant's application is reported as not found.

**Response**:
```json
{
  "success": true,
  "application_id": "calculator-app",
  "status": "APPLICATION_STATUS_RUNNING",
  "error": null
}
```

**Examples**:

**Python WASM (Calculator) - 39MB:**
```bash
# CLI automatically uses HTTP for large files (>5MB)
./target/release/plexspaces deploy \
  --node localhost:8000 \
  --app-id calculator-app \
  --version 1.0.0 \
  --wasm examples/python/apps/calculator/calculator_actor.wasm

# Or use HTTP directly (zip = WASM module + app-config.toml, sent as app_file)
zip -j /tmp/calculator-app.zip examples/python/apps/calculator/calculator_actor.wasm examples/python/apps/calculator/app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=calculator-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/calculator-app.zip"
```

**Rust WASM - Small (<5MB):**
```bash
# Build Rust WASM (e.g. from nbody_wasm wasm-actors or your crate)
cd examples/rust/embedded/nbody_wasm/wasm-actors
./build.sh   # cargo build --target wasm32-wasip1, then wasm-tools component embed/new (see examples/rust/apps/*/build.sh)

# CLI uses gRPC for small files
./target/release/plexspaces deploy \
  --node localhost:8000 \
  --app-id rust-app \
  --wasm <component>.wasm   # the componentized output of build.sh

# Or use HTTP (zip the module, optionally with app-config.toml)
zip -j /tmp/rust-app.zip <component>.wasm   # the componentized output of build.sh
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=rust-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/rust-app.zip"
```

**TypeScript WASM (actor-world WIT, recommended):**

Use the [TypeScript SDK](sdk.md#typescript-sdk): extend `PlexSpacesActor`, bundle with esbuild, then build with jco:

```bash
# From examples/typescript/apps/bank_account
npm run build          # tsc + esbuild bundle
jco componentize account_actor_bundle.mjs --wit wit/plexspaces-actor -o account_actor.wasm --disable all

# Deploy via HTTP (config goes inside the zip as app-config.toml)
zip -j /tmp/bank-test-ts.zip account_actor.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=bank-test-ts" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/bank-test-ts.zip"
```

**Why HTTP over gRPC?**
- ✅ **Industry Standard**: HTTP multipart is the standard for file uploads (S3, GitHub, Docker)
- ✅ **No Size Limits**: HTTP deploys accept an app zip up to 200MB (`MAX_APP_BODY_SIZE` in `deploy_routes.rs`)
- ✅ **Better Tooling**: Works with `curl`, `wget`, browsers, CDNs
- ✅ **No Global Impact**: Doesn't require increasing gRPC message size limits for all APIs
- ✅ **Resumable**: Can implement chunked/resumable uploads in the future

### Method 2: CLI Tool (Automatic HTTP Fallback)

**Note**: CLI automatically detects file size and uses the appropriate method:
- **Encoded request ≤5MB**: Uses gRPC (faster, simpler)
- **Over 5MB and up to 100MB**: Automatically uses HTTP multipart upload
- **Over 100MB**: Returns error (optimize with wasm-opt first)

**CLI Configuration**: 
- gRPC max message size: 5MB (the CLI's own rule)
- HTTP max module size: 100MB (CLI rule; the server accepts an app zip up to 200MB)
- Automatic fallback: CLI automatically switches to HTTP for large files

**Command**:
```bash
./target/release/plexspaces deploy \
  --node localhost:8000 \
  --app-id calculator-app \
  --version 1.0.0 \
  --wasm crates/wasm-runtime/tests/fixtures/calculator_actor.wasm
```

**Works for**: Small WASM files (<5MB), typically Rust or optimized JavaScript/Go

**Examples**:

**Rust WASM (Small):**
```bash
# Rust WASM files are typically <1MB, so CLI uses gRPC
./target/release/plexspaces deploy \
  --node localhost:8000 \
  --app-id rust-counter \
  --wasm <component>.wasm   # the componentized output of build.sh
```

**Optimized JavaScript:**
```bash
# After wasm-opt optimization, JavaScript WASM can be <2MB
wasm-opt -Oz --strip-debug greeter.wasm -o greeter_opt.wasm
# CLI uses gRPC for small files
./target/release/plexspaces deploy \
  --node localhost:8000 \
  --app-id greeter-app \
  --wasm greeter_opt.wasm
```

**Large Python WASM (39MB):**
```bash
# CLI automatically detects large file and uses HTTP multipart
./target/release/plexspaces deploy \
  --node localhost:8000 \
  --app-id calculator-app \
  --wasm examples/python/apps/calculator/calculator_actor.wasm
# Output: "⚠️  WASM file size (39.00MB) exceeds gRPC limit (5MB), using HTTP multipart upload"
```

### Method 3: Undeploy Application

**Undeploy uses `application_id`**. The same identifier used during deployment is also used for runtime state and object-registry cleanup.

**HTTP DELETE:**
```bash
# Use the canonical application_id
curl -X DELETE -H "Authorization: Bearer $TOKEN" http://localhost:8000/api/v1/applications/calculator-app
```

**CLI:**
```bash
cargo run --release --bin plexspaces -- undeploy \
  --node localhost:8000 \
  --app-id calculator-app
```

**Identity Model**
- `application_id`: Canonical runtime identity for deploy, undeploy, namespace derivation, and object-registry registration. The deploy takes no separate name

**Response**:
```json
{
  "success": true,
  "application_id": "calculator-app"
}
```

## Polyglot Examples

### Python Calculator Actor

**Location**: `examples/python/apps/calculator/`

**Build**:
```bash
cd examples/python/apps/calculator
./build.sh
```

**Deploy**:
```bash
# HTTP (recommended for 39MB Python WASM): zip the module with app-config.toml
zip -j /tmp/calculator-app.zip calculator_actor.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=calculator-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/calculator-app.zip"
```

**Undeploy**:
```bash
# Use application_id (not name) for undeployment
curl -X DELETE -H "Authorization: Bearer $TOKEN" http://localhost:8000/api/v1/applications/calculator-app
```

### Rust Actor

**Location**: `examples/rust/apps/nbody/` (or any crate built for `wasm32-wasip1` and componentized with `wasm-tools`)

**Build**:
```bash
cd examples/rust/embedded/nbody_wasm/wasm-actors
./build.sh   # cargo build --target wasm32-wasip1, then wasm-tools component embed/new (see examples/rust/apps/*/build.sh)
```

**Deploy**:
```bash
# CLI (works for small Rust WASM)
./target/release/plexspaces deploy \
  --node localhost:8000 \
  --app-id rust-app \
  --wasm <component>.wasm   # the componentized output of build.sh

# Or HTTP
zip -j /tmp/rust-app.zip <component>.wasm   # the componentized output of build.sh
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=rust-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/rust-app.zip"
```

### TypeScript/JavaScript Actor

**Location**: `examples/typescript/apps/bank_account/`

Uses the [TypeScript SDK](sdk.md#typescript-sdk) and the same `plexspaces-actor` WIT as Python. Build with jco (not Javy) so the component imports only `plexspaces:actor/host`.

**Key Features**:
- **SDK Handles WIT Types**: WIT TypeScript types are generated automatically by the SDK - clients don't need to generate or import them
- **Proto-first ABI**: Actor-world exchanges protobuf wire bytes and typed WIT results instead of JSON payload strings
- **Generated Models**: SDKs encode/decode generated protobuf models at the boundary and keep business logic in the framework crates

**Build**:
```bash
cd examples/typescript/apps/bank_account
./scripts/build.sh     # tsc → esbuild bundle → jco componentize --disable all
```

**Deploy**:
```bash
zip -j /tmp/bank-test-ts.zip account_actor.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=bank-test-ts" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/bank-test-ts.zip"
```

### Go Actor

**Location**: Use TinyGo with the `wasi` target, then componentize with `wasm-tools`. See `examples/go/apps/` for Go WASM examples (e.g., `examples/go/apps/migrating_gosiris/`).

**Build**:
```bash
tinygo build -target=wasi -o core.wasm .
wasm-tools component embed wit/plexspaces-actor -w actor-world core.wasm -o embedded.wasm
wasm-tools component new embedded.wasm --adapt wasi_snapshot_preview1=<adapter> -o go_actor.wasm   # see examples/go/apps/chat_room/build.sh
```

**Deploy**:
```bash
# HTTP (recommended)
zip -j /tmp/go-app.zip go_actor.wasm
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=go-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/go-app.zip"
```

## API Endpoints

### HTTP Multipart Upload

**Endpoint**: `POST /api/v1/applications/deploy`

**Port**: gRPC and HTTP share a single port (e.g., `8000` by default)

**Max File Size**: 200MB (compressed zip)

**Example**:
```bash
zip -j /tmp/calculator-app.zip calculator_actor.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=calculator-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/calculator-app.zip"
```

### HTTP Timeout Query Parameter

For long-running operations (e.g., actors performing heavy computation or large data processing), you can specify a timeout in seconds using the `?timeout=` query parameter. This overrides the default request timeout and keeps the connection open for the specified duration.

**Usage**: Append `?timeout=<seconds>` to any actor API endpoint.

**Example**:
```bash
# Wait up to 30 seconds for the trainer actor to respond
curl "http://localhost:8000/api/v1/actors/my-app/trainer?timeout=30"
```

Without the timeout parameter, the default HTTP timeout applies. Use this when interacting with actors that perform long-running tasks such as model training, batch processing, or complex simulations.

### HTTP Undeploy

**Endpoint**: `DELETE /api/v1/applications/{application_id}`

**Important**: Use `application_id` for undeployment and dashboard correlation. The id is validated like at deploy (`400` for anything but `[A-Za-z0-9._-]`, at most 128 bytes, not only dots). Undeploy affects the caller's tenant only: it removes `<wasm_apps_directory>/<tenant>/<application_id>/`, never another tenant's application of the same id, and answers `404` when the tenant has no such application, state or files.

**Example**:
```bash
# Use application_id
curl -X DELETE -H "Authorization: Bearer $TOKEN" http://localhost:8000/api/v1/applications/calculator-app
```

### gRPC / CLI

**Endpoint**: `plexspaces.application.v1.ApplicationDeployService/DeployApplication`

**gRPC Message Size Limit**: 5MB on every service except `ApplicationDeployService` and `WasmRuntimeService`, which take a module-sized message (the module limit of 128 MiB plus 1 MiB); the CLI applies 5MB

**CLI Support**: 
- **Encoded request ≤5MB**: CLI uses gRPC (fast, efficient)
- **Over 5MB and up to 100MB**: CLI automatically uses HTTP multipart (seamless fallback)
- **Over 100MB**: CLI returns error with optimization suggestion

**CLI Configuration**: 
- gRPC max message size: 5MB (the CLI's own rule)
- HTTP max module size: 100MB (CLI rule; the server accepts an app zip up to 200MB)
- Automatic detection: CLI checks file size and chooses appropriate method

**Example** (using grpcurl):
```bash
grpcurl -plaintext \
  -d '{
    "application_id": "rust-app",
    "version": "1.0.0",
    "wasm_module": {
      "version": "1.0.0",
      "module_bytes": "'$(base64 -i rust_actor.wasm)'"
    }
  }' \
  localhost:8000 \
  plexspaces.application.v1.ApplicationDeployService/DeployApplication
```

`wasm_module.name` is ignored: the module is named from the application id and the version, and
stored under its content hash, so a refused duplicate never replaces a running module. The
duplicate check is not atomic with `register`: two concurrent deploys of one id both compile the
module (the cache is content-addressed, so the work is shared), and the loser is refused at
`register`.

## Size Limits

### gRPC Message Size

- **Default**: 4MB (gRPC default)
- **PlexSpaces Setting**: 5MB per request message (`ApplicationDeployService` and `WasmRuntimeService`: module limit plus 1 MiB)
- **Use Case**: Small WASM files, metadata-only deployments

### HTTP Multipart Upload

- **Max upload size**: 200MB app zip (enforced by server)
- **Use Case**: Large WASM files (Python, unoptimized builds)

### Recommendations

- **Files <5MB**: CLI automatically uses gRPC (faster, simpler)
- **Files 5-100MB**: CLI automatically uses HTTP multipart (seamless)
- **Files >100MB**: Optimize with `wasm-opt` first (the CLI refuses them; the HTTP route itself takes an app zip up to 200MB)

**CLI Behavior**:
- Automatically detects the encoded request size
- Uses gRPC for requests ≤5MB
- Automatically switches to HTTP for modules >5MB and ≤100MB
- Returns error for modules >100MB (with suggestion to optimize)

## Optimization Recommendations

### 1. Use `wasm-opt` (Binaryen)

```bash
# Install
brew install binaryen  # macOS
apt-get install binaryen  # Linux

# Optimize WASM file
wasm-opt -Oz --strip-debug calculator_actor.wasm -o calculator_actor_opt.wasm

# Check size reduction
ls -lh calculator_actor*.wasm
```

**Expected Results**:
- Python WASM: 39MB → 25-30MB (20-30% reduction)
- Rust WASM: 1MB → 500KB (50% reduction)
- JavaScript WASM: 2MB → 1MB (50% reduction)

### 2. Build Script Integration

The example build scripts (for example `examples/python/apps/calculator/build.sh`) do not run `wasm-opt`; run it yourself on the built module as shown above:

```bash
cd examples/python/apps/calculator
./build.sh
wasm-opt -Oz --strip-debug calculator_actor.wasm -o calculator_actor_opt.wasm
```

### 3. Language Selection for Production

For production deployments, consider language choice:

| Language | WASM Size | Build Time | Runtime Performance | Use Case |
|----------|-----------|------------|---------------------|----------|
| Rust | 100KB-1MB | Medium | Excellent | Production, performance-critical |
| Go | 2-5MB | Fast | Good | Good balance, fast iteration |
| JavaScript | 500KB-2MB | Fast | Good | Web integration, rapid prototyping |
| Python | 30-40MB | Medium | Moderate | ML, data processing, rapid prototyping |

## Performance, Concurrency, and Scalability

PlexSpaces uses the **WASM Component Model** (latest and recommended): WIT-based components, wasmtime with component-model support, and polyglot actors (Python, Rust, TypeScript, Go). This section summarizes performance characteristics and how to get the most out of the system for highly performant deployments.

### Component Model vs Traditional Modules

| Path | Cost per message | When to use |
|------|------------------|-------------|
| **Component model** (SimpleActor, PlexspacesActor — Python, WIT) | Per-message re-instantiation (new Store + instance per handle). Component is not recompiled; instantiation + init per message. | Polyglot (Python, etc.), WIT interfaces, latest tooling. **Recommended for most apps.** |
| **Traditional WASM modules** (non-component) | One instantiation per actor lifetime; same Store/instance reused. | Maximum throughput per actor, hot paths, Rust/Go JS without WIT. |

The runtime replaces component state after each successful `handle()` for component-model actors to avoid wasmtime’s “cannot enter component instance” trap on the second call. That keeps behavior correct and allows multiple sequential messages per actor.

### Concurrency and Scalability

- **Per-actor locking**: One lock per WASM instance (one message at a time per actor). This is the normal actor model.
- **Across actors**: Different actors use different instances and locks. **Many actors can handle messages concurrently**; there is no global lock.
- **Horizontal scaling**: Adding more actors increases parallelism. Re-instantiation is per-actor, so scaling out (more actors, more nodes) scales well.
- **Vertical scaling (messages/sec per actor)**: For component-model actors, per-message re-instantiation is the main limit. For very high single-actor throughput, use traditional WASM modules or offload hot work to them.

### Performance Tips

1. **Shared host linkers** (always on)  
   - Linking WASI and the host interfaces costs far more than instantiating a module, and component actors are re-instantiated after every message. `WasmRuntime` therefore links the host surface once per engine (`HostLinkers`) and every instantiation, including each per-message re-instantiation, reuses it. The linkers hold no per-actor state: identity, tenant and services live in the store's context.  
   - Every actor gets a fresh instance. Instances are never recycled between actors, because guest memory would leak across tenants. A recycling pool and a per-module pre-instantiated cache were rejected for that reason and because the host surface is identical for every module.  
   - Instantiation uses wasmtime's on-demand allocator; the pooling allocator's per-stripe limit would cap concurrent actors.

2. **Instantiation back-pressure**  
   - **`max_concurrent_instantiations`** (default 7) bounds simultaneous Wasmtime instantiations per runtime so a spawn burst queues for a permit instead of exhausting CPU and memory.  

3. **Keep durability off unless needed**  
   - `durability_enabled` is **off by default** in `WasmConfig` (and in proto).  
   - When off, no checkpoint load on init or save on terminate — no extra I/O or serialization.  
   - Turn on only when actor state must survive restarts (e.g. Durable Objects–style apps).

3. **Scale horizontally**  
   - Run more actors and/or more nodes to increase throughput.  
   - Component-model cost is per-actor; spreading load across actors avoids a single-actor bottleneck.

5. **Use `wasm-opt`**  
   - Smaller modules load and instantiate faster.  
   - See [Optimization Recommendations](#optimization-recommendations) (e.g. `wasm-opt -Oz --strip-debug`).

6. **Prefer smaller, focused actors**  
   - Many small actors can outperform fewer “heavy” actors by better utilizing concurrency and pooling.

7. **Hot path: traditional WASM**  
   - For a few actors that must handle very high message rates, use traditional WASM modules (non-component) so the same Store/instance is reused and there is no per-message re-instantiation.

8. **Resource limits**  
   - Set `limits` in `WasmConfig` (e.g. `max_memory_bytes`, `max_fuel`) to avoid runaway usage; tighter limits can also improve predictability.
   - **Fuel limits**: Default is 10 billion units (~1 second CPU time). For operations requiring heavy JSON serialization or complex computations, increase `max_fuel` (e.g., `u64::MAX / 2` for very large operations). Fuel is consumed during execution (ops, memory access, calls). Zero = unlimited (not recommended for untrusted code).
   - **Fixed caps** (not configurable): a module or component larger than 128 MiB is refused at load; each store may create at most 256 core instances, 128 memories and 128 tables; an actor may have at most 1024 pending `send_after` timers, each with a delay of at most 24 hours (longer waits belong in the durable alarm); a native-world `sleep` is clamped to 60 seconds. The module cache holds at most 1000 modules and 1 GiB of module source.
   - **HTTP links**: `host-http.http-fetch(link-name, ...)` only reaches the service links the application declares in `ApplicationSpec.required_service_links`; any other link, and every link for an application that declares none, is refused with `service link '<name>' is not declared by this application`. Links are node-wide and carry the operator's credentials, so declare exactly the links the application needs. Guest-supplied `Host`, `Authorization`, the link's own headers, `Connection`, `Transfer-Encoding`, `Content-Length` and `X-Forwarded-*` headers are dropped; redirects are followed only within the link's origin; request and response bodies are capped at 16 MiB; a `path_and_query` over 8 KiB, with control characters, or with a `..` segment is rejected.

### Summary

- **Performance**: Component model is correct and recommended; it pays a per-message instantiation cost. Traditional modules give the highest per-actor throughput.
- **Concurrency**: Good — per-actor serialization, no global serialization; many actors run in parallel.
- **Scalability**: Good horizontally (more actors/nodes); per-actor throughput is the main limit for component-model.
- **For high performance**: Keep durability off by default, scale out with more actors, optimize with `wasm-opt`, and use traditional WASM on the hottest paths if needed.

## Complete Deployment Workflow

### 1. Build WASM Module

**Python:**
```bash
cd examples/python/apps/calculator
./build.sh
# Output: calculator_actor.wasm
```

**Rust:**
```bash
cd examples/rust/embedded/nbody_wasm/wasm-actors
./build.sh   # cargo build --target wasm32-wasip1, then wasm-tools component embed/new (see examples/rust/apps/*/build.sh)
# Output: the componentized <name>.wasm next to build.sh
```

**TypeScript (actor-world WIT):**
```bash
cd examples/typescript/apps/bank_account
./scripts/build.sh   # tsc → esbuild bundle → jco componentize --disable all
# Output: account_actor.wasm
```

### 2. Start Empty Node

```bash
# Start an empty node using CLI
cargo run --release --bin plexspaces -- start \
  --node-id test-node \
  --listen-addr 0.0.0.0:8000
```

**Note**: 
- gRPC and HTTP share a single port; dashboard available at `http://localhost:8000/`
- You can check dashboard stats before deployment (should show 0 applications)

**Verify Node is Running:**
```bash
# Check dashboard summary
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/api/v1/dashboard/summary | jq '.total_applications'
# Should return: 0
```

### 3. Deploy Application

**ApplicationSpec Creation**: Every WASM deployment runs from an `ApplicationSpec`, following the Erlang-style application model where applications are the unit of deployment.

**How ApplicationSpec is Created** (details in [Method 1](#method-1-http-multipart-upload-recommended-for-large-files)):
1. If the zip contains an `app-config.toml`, it is parsed into the `ApplicationSpec`; a malformed file is rejected with `400 Bad Request`.
2. Otherwise the spec is `create_default_application_spec(name, version, behavior_kind)`: a single `one_for_one` supervisor with one permanent `worker` child named after the `application_id`, no environment variables, dependencies or service links. `name` is the `application_id` and `version` defaults to `1.0.0`.

**ApplicationSpec Usage**:
- The ApplicationSpec is passed to `WasmApplication::new(application_id, version, module_hash, runtime, Some(spec))`, which implements the `Application` trait
- Used for supervisor tree initialization (if specified)
- Used for environment variables (if specified)
- Follows the same pattern as the `wasm-calculator` example

**Deployment via HTTP (Recommended for Large Files >5MB):**
```bash
# Deploy with auto-generated ApplicationSpec (zip holds only the WASM module)
zip -j /tmp/calculator-app.zip calculator_actor.wasm
curl -v -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=calculator-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/calculator-app.zip"

# Deploy with custom ApplicationSpec (app-config.toml inside the zip)
zip -j /tmp/calculator-app.zip calculator_actor.wasm app-config.toml
curl -v -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=calculator-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/calculator-app.zip"
```

**Deployment via CLI (For Small Files <5MB):**
```bash
cargo run --release --bin plexspaces -- deploy \
  --node localhost:8000 \
  --app-id rust-app \
  --version 1.0.0 \
  --wasm <component>.wasm   # the componentized output of build.sh
```

**⚠️ Critical Notes**:
- **Application ID**: The application's name is its `application_id`; it is the unique key used by `ApplicationManager` and by the HTTP DELETE endpoint.
- **WASM Components (Python, TypeScript)**: ✅ **Fully Supported** - Components built with `componentize-py` (Python) or `jco componentize` (TypeScript) use the `actor-world` WIT interface from `wit/plexspaces-actor`
  - Uses protobuf bytes plus typed WIT results for actor-world payloads and errors
  - TypeScript: build with `jco componentize ... --disable all` so the component only imports `plexspaces:actor/host` (no WASI)
  - See `examples/python/` and `examples/typescript/apps/bank_account/` for working examples
  - See `wit/plexspaces-actor/` for the WIT interface
- **Traditional WASM Modules** (Rust, Go): ✅ **Supported** - Use standard actor interface
- **ApplicationSpec is Required**: All WASM deployments must include an ApplicationSpec (auto-generated or provided). This ensures applications follow the Erlang-style application model.

**Testing WASM Deployment**:
- The integration test (`cargo test --package plexspaces-node --test http_wasm_deployment`) creates a working traditional WASM module and successfully deploys it

## Auto-Deploy and Persistence

### Auto-Deploy on Startup

PlexSpaces automatically deploys WASM applications from the `wasm_apps_directory` on node startup. This enables Tomcat-style auto-deployment where applications persist across restarts.

**File Structure**:
Applications are stored per tenant: `<tenant>/<application_id>/`.

```
{wasm_apps_directory}/
  acme/                          # tenant
    payment-handler/             # application id
      app.wasm                   # Required: WASM module
      application-spec.toml      # Optional: ApplicationSpec config (records tenant_id)
    calculator/
      app.wasm
      application-spec.toml
```

**Configuration**:
- Environment variable: `PLEXSPACES_WASM_APPS_DIR` (default: `${base_dir}/apps`)
- Config file: `runtime.wasm_apps_directory` in `release.yaml`

**How It Works**:
1. Node scans `wasm_apps_directory` on startup
2. Finds every `<tenant>/<application_id>/` directory containing an `app.wasm` (names must be valid: `[A-Za-z0-9._-]`, at most 128 bytes, not only dots; hidden and symlinked directories are skipped)
3. Automatically deploys each valid WASM application under its tenant; a spec whose `tenant_id` differs from its tenant directory is skipped with an error
4. Errors are logged but don't prevent node startup

A flat layout (`<wasm_apps_directory>/<application_id>/app.wasm`) is not read: each application must be in its tenant's directory. See [Security: Persisted Applications](security.md#persisted-applications).

### Saving WASM Files on API Deployment

When deploying via HTTP/gRPC API, you can optionally save WASM files to disk for persistence.

**Configuration**:
- Environment variable: `PLEXSPACES_SAVE_WASM_APPS=1` (default: disabled)
- There is no release YAML key for this setting (the environment variable is the only switch)

**Important**:
- ⚠️ **Only saves during API deployments** (HTTP/gRPC) - NOT during auto-deploy
- ⚠️ **Disabled by default** - only enable for testing/development
- ⚠️ **Production**: Use proper deployment pipelines
- Files are saved atomically to prevent corruption
- Format: `{wasm_apps_directory}/{tenant}/{application-id}/app.wasm` and `.../application-spec.toml` (the tenant is the deploying tenant and is written into the spec as `tenant_id`)
- The spec is written with a TOML serializer, so values such as the version or seed nodes cannot inject keys; a version with control characters is rejected at deploy.
- The namespace is always the application id (there is no `namespace` key), so actor IDs and app isolation are stable across deploy and restart.

**Example Workflow**:
```bash
# 1. Enable saving (testing only)
export PLEXSPACES_SAVE_WASM_APPS=1

# 2. Deploy via API as tenant "acme" - files are saved to apps/acme/payment-handler/app.wasm and application-spec.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=payment-handler" \
  -F "version=1.0.0" \
  -F "app_file=@payment-handler.zip"   # zip -j payment-handler.zip payment-handler.wasm app-config.toml

# 3. On next restart, payment-handler is auto-deployed automatically from the subdirectory
```

See [Installation Guide](installation.md#wasm-applications-auto-deploy-and-persistence) for complete details.
- For manual testing, use an example's `test.sh` (Rust/Go WASM modules or TypeScript/Python components, actor-world WIT)

### 4. Verify Deployment

**Check Dashboard Stats:**
```bash
# Check dashboard summary (should show 1 application now)
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/api/v1/dashboard/summary | jq '.total_applications'
# Should return: 1
```

**List applications** (gRPC; gRPC and HTTP share the same port, e.g. 8000):
```bash
cargo run --bin plexspaces -- list --node localhost:8000 --json
```
Use the same `ListApplications` RPC with `grpcurl` or other gRPC clients if you are not using the CLI.

**View Dashboard:**
```bash
# Open in browser
open http://localhost:8000/
# Or
http://localhost:8000/dashboard/node/test-node
```

**Complete Dashboard Workflow:**
1. Start empty node → Check dashboard (0 applications)
2. Deploy WASM application → Check dashboard (1 application)
3. Undeploy application → Check dashboard (0 applications)

See [Complete Deployment Workflow](#complete-deployment-workflow) for the full sequence.

### 5. Undeploy Application

**Important**: Use `application_id` for undeployment and dashboard correlation.

**HTTP:**
```bash
# Use application_id
curl -X DELETE -H "Authorization: Bearer $TOKEN" http://localhost:8000/api/v1/applications/calculator-app
```

**CLI:**
```bash
cargo run --release --bin plexspaces -- undeploy \
  --node localhost:8000 \
  --app-id calculator-app
```

**Verify Undeployment:**
```bash
# Check dashboard (should show 0 applications again)
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/api/v1/dashboard/summary | jq '.total_applications'
# Should return: 0
```

## Troubleshooting

### "Message length too large" Error

**Problem**: WASM file exceeds gRPC 5MB limit

**Solution**: 
- **CLI**: Automatically handles this - if you see this error, the CLI should have automatically switched to HTTP. Check CLI version.
- **Manual**: Use HTTP multipart upload:
```bash
zip -j /tmp/large-app.zip large_file.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=large-app" \
  -F "app_file=@/tmp/large-app.zip"
```

### "Failed to parse multipart/form-data" Error

**Problem**: HTTP multipart parsing fails when uploading WASM files

**Solution**: 
- **Server Configuration**: The server is configured with a 200MB body size limit via `DefaultBodyLimit` middleware. If you see this error:
  1. Verify the file size is ≤200MB
  2. Check that the `Content-Type` header is `multipart/form-data`
  3. Ensure all required fields are present (`application_id` and the `app_file` zip; `version` defaults to `1.0.0`)
  4. Check server logs for detailed error messages

**Example with proper curl syntax**:
```bash
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=calculator-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/calculator-app.zip"   # zip of calculator_actor.wasm + app-config.toml
```

### "Payload too large" Error

**Problem**: WASM file exceeds HTTP 200MB limit

**Solutions**:
1. Use `wasm-opt` to reduce size
2. Consider Rust/Go for smaller files
3. Split the application into multiple smaller modules

### "PyObject_SetItem" Error (Python WASM Components)

**Problem**: Python WASM components crash during initialization with:
```
error while executing at wasm backtrace:
    ...
    libpython3.12.so!PyObject_SetItem
    libcomponentize_py_runtime.so!set_item::inner
```

**Root Cause**: componentize-py's pyo3 runtime tries to call `os.putenv()` during Python initialization. WASI doesn't support runtime environment variable modification, causing the crash.

**Solution**: The PlexSpaces runtime is configured to NOT inherit environment variables. Instead, it explicitly sets only the minimal env vars Python needs:

```rust
// In crates/wasm-runtime/src/instance.rs
let wasi_ctx = wasmtime_wasi::WasiCtxBuilder::new()
    .inherit_stdio()
    // Don't use inherit_env() - causes PyObject_SetItem errors
    .env("PYTHONDONTWRITEBYTECODE", "1")
    .env("PYTHONUNBUFFERED", "1")
    .env("HOME", "/")
    .env("PATH", "/")
    .build();
```

The runtime applies this to every Python component it instantiates.

### Python 3.14 WASM Memory Bugs (Critical)

**Problem**: Python WASM actors crash with memory deallocation errors:
```
error while executing at wasm backtrace:
    0: libpython3.14.so!tuple_dealloc
    1: libpython3.14.so!_Py_Dealloc
    ...
```

**Error Types**:
| Error | Symptom | Cause |
|-------|---------|-------|
| `match_dealloc` | Crash when using pattern matching or hashlib | `hashlib.md5()` and similar functions |
| `tuple_dealloc` | Crash when returning from functions | Complex return values, `json.dumps()` |
| `func_dealloc` | Crash during function cleanup | Helper function calls |

**Root Cause**: The Python 3.14 runtime in componentize-py has memory management bugs in the WASM environment.

**Workarounds**:

```python
# ❌ CRASHES - hashlib causes match_dealloc
import hashlib
h = hashlib.md5((flag + user).encode()).hexdigest()

# ✅ WORKS - simple inline hash
h = 0
for c in (flag + user):
    h = (h + ord(c)) % 100

# ❌ MAY CRASH - json.dumps with complex nested data
return json.dumps({"status": "ok", "data": {"nested": "value"}})

# ✅ WORKS - string literal for simple responses
return '{"status":"ok"}'

# ❌ MAY CRASH - helper function call
def my_hash(s):
    return sum(ord(c) for c in s) % 100
h = my_hash(flag + user)

# ✅ WORKS - inline the logic
h = 0
for c in (flag + user):
    h = (h + ord(c)) % 100
```

**Best Practices for Stable Python WASM Actors**:
1. **Avoid hashlib entirely** - Use simple arithmetic hash functions
2. **Use string literals for simple JSON** - `'{"ok":true}'` instead of `json.dumps({"ok": True})`
3. **Inline calculations** - Don't extract logic into helper functions
4. **Flat control flow** - Avoid nested try-except blocks
5. **Simple return values** - Keep data structures flat and simple

**Reference**: See `examples/python/apps/feature_flags/` for a working example with all workarounds applied.

### WASM File Too Large

**Problem**: Python WASM files are 30-40MB

**Solutions**:
1. Use `wasm-opt` to reduce size (20-30% reduction)
2. Consider Rust/Go for smaller files
3. Use HTTP multipart (supports up to 200MB)

### Deployment Fails

**Check**:
1. Node is running: `curl http://localhost:8000/api/v1/nodes` (add `-H "Authorization: Bearer $PLEXSPACES_TOKEN"` with authentication on)
2. WASM file is valid: `wasm-validate calculator_actor.wasm` (if wasm-validate is installed)
3. WIT interface matches: Check `wit/plexspaces-actor/actor.wit`
4. HTTP gateway is running: it shares the gRPC port, so `curl -I http://localhost:8000/dashboard` (a public page) answers and the node log shows no bind error

### HTTP Gateway Not Accessible

**Problem**: Cannot connect to HTTP endpoint

**Check**:
1. gRPC and HTTP share a single port — check the node log for a bind error and that the node process is running
2. Verify the port in `--listen-addr` matches your curl commands
3. Verify firewall allows connections to HTTP port

## Python WASM Development

### Prerequisites

```bash
# Create Python 3.12+ virtual environment
python3.12 -m venv ~/venv
source ~/venv/bin/activate

# Install componentize-py
pip install componentize-py
```

### WIT Interface (actor-world)

Python components use the `actor-world` WIT world located at `wit/plexspaces-actor/world.wit`.
This interface uses protobuf wire bytes for complex request/response bodies and WIT `result`
for failures. SDKs generate the protobuf models and hide the raw byte handling from app code:

```wit
package plexspaces:actor@0.1.0;

interface actor {
    init: func(config: payload) -> result<_, actor-error>;
    handle: func(from-actor: string, msg-type: string, payload: payload) -> result<payload, actor-error>;
    get-state: func() -> result<payload, actor-error>;
    set-state: func(state: payload) -> result<_, actor-error>;
}

// The host API is organized into namespaced interfaces (the world below lists them).
// Key interfaces shown here; see wit/plexspaces-actor/ for the complete surface.

interface host-actor {
    send: func(to: string, msg-type: string, payload: payload) -> result<_, actor-error>;
    ask: func(to: string, msg-type: string, payload: payload, timeout-ms: u64) -> result<payload, actor-error>;
    self-id: func() -> string;
    spawn: func(module-ref: string, actor-name: string, role: string, args-json: string) -> result<string, actor-error>;
    stop: func(actor-id: string) -> result<_, actor-error>;
    send-after: func(delay-ms: u64, msg-type: string, payload: payload) -> result<string, actor-error>;
    // + link, unlink, monitor, demonitor, pg-join, pg-leave, pg-members, pg-broadcast
    // `forward` is a plain send: the receiver sees this actor as the sender. The
    // `original-sender` argument is never used as the sender (a guest must not be able to name
    // another actor); it is only logged, truncated, at debug level.
}

interface host-logging {
    log: func(level: string, message: string);
    now-ms: func() -> u64;
}

interface host-kv {
    kv-get: func(key: string) -> result<payload, actor-error>;
    kv-put: func(key: string, value: payload) -> result<_, actor-error>;
    kv-delete: func(key: string) -> result<_, actor-error>;
    kv-list: func(prefix: string) -> result<list<string>, actor-error>;
    kv-put-with-ttl: func(key: string, value: payload, ttl-seconds: u64) -> result<_, actor-error>;
    kv-get-ttl: func(key: string) -> result<u64, actor-error>;
    kv-cas: func(key: string, expected: payload, new-value: payload) -> result<bool, actor-error>;
    kv-increment: func(key: string, delta: s64) -> result<s64, actor-error>;
    kv-multi-get: func(keys-json: payload) -> result<payload, actor-error>;
    kv-multi-put: func(entries-json: payload) -> result<_, actor-error>;
    // Alarm functions are co-located in host-kv for implementation convenience.
    // Use host.alarm / host.Alarm() in SDK code for the clean alarm namespace API.
    alarm-set: func(timestamp-ms: u64) -> result<_, actor-error>;
    alarm-get: func() -> result<u64, actor-error>;
    alarm-delete: func() -> result<_, actor-error>;
}

interface host-ts {
    ts-write: func(tuple-data: payload) -> result<_, actor-error>;
    ts-read: func(pattern-data: payload) -> result<payload, actor-error>;
    ts-take: func(pattern-data: payload) -> result<payload, actor-error>;
    ts-read-all: func(pattern-data: payload) -> result<payload, actor-error>;
}

// Additional namespaced interfaces: host-locks, host-blob, host-pool, host-shard, host-http,
// host-durability, host-tasks (background tasks: submit, get, cancel), and the shared channels,
// outbox and registry interfaces. `outbox-dispatch` reports `accepted`, `queued` (stored in the
// node outbox after the direct send gave up, when `runtime.outbox` is enabled) and `rejected`.
// See wit/plexspaces-actor/ for complete definitions.

world actor-world {
    import host-actor;
    import host-logging;
    import host-kv;
    import host-ts;
    import host-locks;
    import host-blob;
    import host-pool;
    import host-shard;
    import host-http;
    import host-durability;
    import host-tasks;
    import channels;
    import outbox;
    import registry;
    export actor;
}
```

### TupleSpace (host.ts / host-ts interface) for WASM

WASM actors using the actor-world WIT call **`host.ts.write`** (Python/TypeScript) or **`host.TS().Write`** (Go) with protobuf `WriteRequest` bytes and read/take using protobuf `ReadRequest` bytes. The runtime decodes those bytes once and delegates to the same TupleSpace backend as native code. Use this for event streams, audit logs, or coordination without keyvalue.

**When to use `host.ts.write`**: Prefer tuplespace writes for fire-and-forget event or audit streams when WASM integration is stable; it avoids reentrancy and readonly issues that can occur when WASM calls into the keyvalue backend during message handling.

**Deprecated flat name**: `host.ts_write` is the old flat API name; use `host.ts.write` / `host.TS().Write` instead.

### Elastic pool (WASM host)

WASM actors using the actor-world WIT can use the **elastic pool** API to checkout workers from a named pool, send them work, and check them in when done. The node registers the pool service; the pools a guest can use are the templates under `runtime.pools` ([Installation](installation.md#worker-pools)), created in the guest's own tenant and namespace on its first checkout, with real actors as workers. A name without a template is `PoolNotFound`; application code can fall back to process group broadcast.

| WIT function | Description |
|--------------|-------------|
| `pool-checkout(pool-name, timeout-ms)` | Returns protobuf `plexspaces.pool.v1.ActorHandle` on success or typed `actor-error` on failure/timeout. |
| `pool-checkin(pool-name, actor-id, checkout-id, healthy)` | Returns success/error result. |
| `pool-get-metrics(pool-name)` | Returns protobuf `plexspaces.pool.v1.PoolMetrics`. |

**SDK usage**: Python `host.pool_checkout` / `host.pool_checkin` / `host.pool_get_metrics`; Go `host.PoolCheckout` / `host.PoolCheckin` / `host.PoolGetMetrics`; TypeScript `host.poolCheckout` / `host.poolCheckin` / `host.poolGetMetrics`. See [Parameter sweep (migrating_merlin)](../examples/python/apps/migrating_merlin/README.md) (Python, Go, TypeScript, Rust) for a full example combining pool, tuple space (work queue), and process group fallback.

### ShardGroup scatter-gather (WASM host)

Deployable WASM apps can also use the framework shard-group APIs through the actor-world host. This keeps leader-worker apps on the same core `ActorService` path used by native Rust.

| WIT function | Description |
|--------------|-------------|
| `create-shard-group(request)` | Uses protobuf `CreateShardGroupRequest` / `CreateShardGroupResponse`. |
| `bulk-update-shard-group(request)` | Uses protobuf `BulkUpdateShardGroupRequest` / `BulkUpdateShardGroupResponse`. |
| `map-shard-group(request)` | Uses protobuf `MapShardGroupRequest` / `MapShardGroupResponse`. |
| `scatter-gather(request)` | Uses protobuf `ScatterGatherRequest` / `ScatterGatherResponse`. |

Use this for WASM leader-worker applications that need framework-owned scatter/gather without dropping down to gRPC or hand-written host bindings. See [Heat Diffusion](../examples/rust/apps/heat_diffusion/README.md) for a Rust WASM example that deploys to multiple nodes and drives workers through the host shard-group surface.

### Object Registry (WASM)

WASM actors can register, discover, and look up services through the **object registry** host surface. All registry WIT functions use **protobuf wire-encoded payloads** (`list<u8>`) so the data model stays proto-first across the WASM boundary. Message definitions live in `proto/plexspaces/v1/registry/object_registry.proto`.

| WIT function | Proto request type | Proto response type | Description |
|---|---|---|---|
| `register(request)` | `plexspaces.object_registry.v1.RegisterRequest` | _(unit)_ | Register this actor in the service registry. |
| `unregister(request)` | `plexspaces.object_registry.v1.UnregisterRequest` | _(unit)_ | Remove a registration. |
| `lookup(request)` | `plexspaces.object_registry.v1.LookupRequest` | `plexspaces.object_registry.v1.LookupResponse` | Look up a single object by id and type. |
| `lookup-by-alias(alias)` | _(string)_ | `plexspaces.object_registry.v1.LookupResponse` | Resolve an alias string to a registered object. |
| `discover(request)` | `plexspaces.object_registry.v1.DiscoverRequest` | `plexspaces.object_registry.v1.DiscoverResponse` | Filter-based discovery of multiple objects. |
| `heartbeat(request)` | `plexspaces.object_registry.v1.HeartbeatRequest` | _(unit)_ | Refresh the liveness timestamp of a registration. |

**Tenant isolation** is enforced at the host layer — the actor cannot forge a different tenant:

- `tenant_id` in the host context is **always injected from the deployment** (from the JWT at gRPC deploy time, or from `tenant_id` in `app-config.toml` for file-copy deploys). The guest-supplied `tenant_id` field inside the proto payload is **always ignored**, and so are the `tenant-id`, `namespace` and `headers` of the WIT `context` record that blob, key-value, locks, durability and other host calls take: the record stays for ABI stability, and the host-set scope of the actor always applies (a guest-supplied tenant is never trusted).
- `namespace` is **always** the application's deployed namespace. A namespace named in a request (or in a registration) is ignored for `lookup`, `discover`, `heartbeat`, `unregister` and `lookup-by-alias`, and a `register` whose registration names another namespace is refused, so a guest cannot read or write registry entries of another namespace.

**SDK usage** (SDKs handle proto encoding/decoding):

```python
# Python
host.registry.register(ctx, actor_id, "actor", "", object_category="worker")   # empty grpc_address: the host fills in the node's address
page = host.registry.discover(ctx, object_type="actor", object_category="worker")   # one DiscoverPage
for reg in page.registrations:
    print(reg["object_id"], reg["grpc_address"])
if page.has_more:                                    # more matches than this page returned
    page = host.registry.discover(ctx, object_type="actor", object_category="worker",
                                  page_token=page.next_page_token)
# Every match, following next_page_token (raises instead of returning a truncated list)
workers = host.registry.discover_all(ctx, object_type="actor", object_category="worker", health_status="healthy")
```

```go
// Go
host.Registry().Register(plexspaces.ObjectRegistration{
    ObjectID: cfg.ActorID, ObjectType: "actor", ObjectCategory: "worker",
})
// One page: DiscoverPage{Registrations, NextPageToken, HasMore, TotalCount}
page, _ := host.Registry().Discover(plexspaces.DiscoverOptions{
    ObjectType: plexspaces.ObjectType.ACTOR,
    PageSize:   50,
})
for _, reg := range page.Registrations {
    fmt.Println(reg.ObjectID, reg.GRPCAddress)
}
// Every match, following NextPageToken (maxPages 0 = default of 100; errors instead of truncating)
regs, _ := host.Registry().DiscoverAll(plexspaces.DiscoverOptions{
    ObjectType: plexspaces.ObjectType.ACTOR,
}, 0)
```

```typescript
// TypeScript
host.registry.register({ objectId: actorId, objectType: "actor", objectCategory: "worker" });
// One page: { registrations, nextPageToken, hasMore, totalCount }
const page = host.registry.discover({ objectType: RegistryObjectType.ACTOR, pageSize: 50 });
if (page.hasMore) {
  host.registry.discover({ objectType: RegistryObjectType.ACTOR, pageSize: 50, pageToken: page.nextPageToken });
}
// Every match, following nextPageToken (throws instead of returning a truncated list)
const regs = host.registry.discoverAll({ objectType: RegistryObjectType.ACTOR });
```

`discover` returns one **page**, not a list: the host returns `next_page_token` and `has_more` with each page (`page_size` defaults to 100, at most 1000), so a single call can return only part of the matches. Use the `discover_all` / `DiscoverAll` / `discoverAll` helper (100 pages at most by default) unless the first page is enough.

**Name rules** (all SDKs reject anything else before calling the host):

- **Object types** are the lowercase names `actor`, `tuplespace`, `service`, `vm`, `application`, `workflow`, `node`, `process_group`, or the exact proto names (`OBJECT_TYPE_ACTOR`, ...). `ACTOR` is rejected. Registering requires a type; Go and TypeScript discover filters take the enum values (`plexspaces.ObjectType.ACTOR`, `RegistryObjectType.ACTOR`), Python takes the name string, and omitting the type means no filter. Registrations returned by the host always carry the lowercase name.
- **Health statuses** (`health_status`, `health_statuses`) are the lowercase names `healthy`, `degraded`, `dead`, `starting`, `stopping`, `unknown`, or the exact proto names (`HEALTH_STATUS_HEALTHY`, ...). An object matches if its status is in the union of the given values.

**For file-copy / embedded deploys** — set `tenant_id` in `app-config.toml` to enable tenant isolation:

```toml
# apps/acme/my-app/app-config.toml  (the application name is the directory name)
version   = "1.0.0"
tenant_id = "acme"        # optional; must equal the tenant directory when given
```

The apps-directory loader is the one place where the file may carry `tenant_id`: it must equal the tenant directory (`apps/<tenant>/<app>/`), and when it is omitted the deploy takes the directory's tenant, so a deploy never has an empty tenant. An API deployment (HTTP route or CLI) takes the tenant from the token and answers `400 Bad Request` to a file that has a `tenant_id` key. `name` and `namespace` are not keys (they are rejected as unknown): the application is identified by its `application_id` (the directory name for a file-copy deploy). See [Auto-Deploy and Persistence](#auto-deploy-and-persistence) for the full file-copy deploy workflow.

### Key-Value Storage (WASM)

WASM actors using `actor-world` can persist data via the host **keyvalue** API. This avoids
in-actor state serialization issues and provides reliable storage across the WASM boundary.

**Choosing storage**: For event streams or audit logs, prefer tuplespace writes with protobuf `WriteRequest` payloads. Key-value values are actor-world bytes, so SDKs typically persist protobuf messages or application-owned binary payloads without JSON adapters.

SDK namespace accessors: Python `host.kv.*`, Go `host.KV().*`, TypeScript `host.kv.*`.

| WIT function (host-kv interface) | SDK — Python | SDK — Go | SDK — TypeScript | Description |
|---|---|---|---|---|
| `kv-get(key)` | `host.kv.get(key)` | `host.KV().Get(key)` | `host.kv.get(key)` | Returns raw value bytes on success, or a typed actor error. |
| `kv-put(key, value)` | `host.kv.put(key, value)` | `host.KV().Put(key, value)` | `host.kv.put(key, value)` | Stores raw value bytes. Returns success/error as a WIT result. |
| `kv-put-with-ttl(key, value, ttl_seconds)` | `host.kv.put_with_ttl(k,v,ttl)` | `host.KV().PutWithTTL(k,v,ttl)` | `host.kv.putWithTtl(k,v,ttl)` | Like `kv-put` but the key expires after `ttl_seconds`. |
| `kv-get-ttl(key)` | `host.kv.get_ttl(key)` | `host.KV().GetTTL(key)` | `host.kv.getTtl(key)` | Returns remaining TTL in seconds, or 0 if no TTL / key not found. |
| `kv-delete(key)` | `host.kv.delete(key)` | `host.KV().Delete(key)` | `host.kv.delete(key)` | Removes a key (idempotent). |
| `kv-list(prefix)` | `host.kv.list(prefix)` | `host.KV().List(prefix)` | `host.kv.list(prefix)` | Returns all keys matching `prefix`. |
| `kv-cas(key, expected, new_value)` | `host.kv.cas(key,exp,new)` | `host.KV().CAS(key,exp,new)` | `host.kv.cas(key,exp,new)` | Compare-and-swap: sets value only if current matches `expected`. Returns bool. Pass empty bytes for `expected` when key must not exist. |
| `kv-increment(key, delta)` | `host.kv.increment(key,n)` | `host.KV().Increment(key,n)` | `host.kv.increment(key,n)` | Atomically increments a numeric key by `delta` (creates key at `delta` if absent). Returns new value. |
| `kv-multi-get(keys_json)` | `host.kv.multi_get(keys)` | `host.KV().MultiGet(keys)` | `host.kv.multiGet(keys)` | Fetches multiple keys. Accepts JSON-encoded `[string]` array; returns JSON array of base64-encoded values or `null` for missing keys. |
| `kv-multi-put(entries_json)` | `host.kv.multi_put(entries)` | `host.KV().MultiPut(entries)` | `host.kv.multiPut(entries)` | Stores multiple key-value pairs. Accepts JSON object mapping key → base64-encoded value string. |

**Scope**: Keys are scoped to the application's tenant and namespace (the namespace of the actor ID), so they are shared by all actors of the application, not private to one actor; prefix keys yourself to separate actors. The node provides an in-memory keyvalue store for WASM actors by default.

**`kv-multi-get` / `kv-multi-put` encoding note**: Because TinyGo cannot pass WIT `list<string>` as host-import inputs, both batch functions use `payload` (list<u8>) at the WIT boundary. The caller JSON-encodes the key list / entry map, and binary values are base64-encoded within the JSON.

**Deprecated flat API**: The old flat names (`host.kv_get`, `host.kv_put`, `host.KVGet`, `host.KVPut`, `host.kvGet`, etc.) remain for backward compatibility but are deprecated. Use the `host.kv` / `host.KV()` namespace accessor instead.

**Example (Python SDK)**:

```python
from plexspaces import actor, handler, host

@actor
class SensorStream:
    @handler("ingest")
    def ingest(self, sensor_id: str = "", value: str = "0") -> dict:
        raw = host.kv.get("readings")
        data = ReadingList().from_bytes(raw) if raw else ReadingList()
        data.items.append(Reading(sensor_id=sensor_id, value=value))
        host.kv.put("readings", data.to_bytes())
        return {"reading_count": len(data.items)}

    @handler("count")
    def count(self) -> dict:
        raw = host.kv.get("readings")
        data = ReadingList().from_bytes(raw) if raw else ReadingList()
        return {"reading_count": len(data.items)}
```

**Best practice**: Have handlers return protobuf-backed models or SDK-native values and let the SDK decorator own actor-world serialization. Keep business logic in handlers and keep the WIT boundary thin.

### Durable Alarms (WASM)

WASM actors can schedule a single durable alarm per actor instance — equivalent to Cloudflare Durable Objects `state.storage.setAlarm(timestamp)`. The alarm is stored as a durable reminder (the reserved name `__alarm__`) in the node's journal storage and survives actor deactivation and restarts. The node-level reminder service (`ReminderService`) is the only deliverer: `alarm-set` stores the reminder and wakes the service, which claims it with a lease, activates the actor if it was deactivated or the node restarted, and sends one `__alarm__` message. Delivery is at-least-once (a crash between the send and the reminder being advanced redelivers), so alarm handlers must be idempotent. There is no per-alarm in-process timer.

| Operation | WIT Function | Go | Python | TypeScript |
|---|---|---|---|---|
| Set alarm | `alarm-set` | `host.Alarm().Set(tsMs)` | `host.alarm.set(ts_ms)` | `host.alarm.set(tsMs)` |
| Get alarm | `alarm-get` | `host.Alarm().Get()` | `host.alarm.get()` | `host.alarm.get()` |
| Delete alarm | `alarm-delete` | `host.Alarm().Delete()` | `host.alarm.delete()` | `host.alarm.delete()` |

**Descriptions:**
- `alarm-set(timestamp_ms)`: Schedule the alarm to fire at `timestamp_ms` (Unix milliseconds). Replaces any existing alarm for this actor. A time that is not representable as a reminder fire time (beyond year 9999, or overflowing) is rejected with an error to the guest.
- `alarm-get()`: Returns the scheduled alarm timestamp in ms, or 0 if no alarm is set. While the reminder service is delivering the alarm it holds a short lease by moving the stored fire time forward, so a read during that window reports the lease expiry rather than the alarm time.
- `alarm-delete()`: Cancels the pending alarm (idempotent).

When the alarm fires, the runtime delivers a `"__alarm__"` message to the actor's `handle()` function. Actors handle it like any other message type:

```python
# Python SDK
@handler("__alarm__")
def on_alarm(self) -> dict:
    # process batch, flush buffer, etc.
    return {}
```

```typescript
// TypeScript SDK
@handler("__alarm__")
async onAlarm(payload: any) {
    // process batch
    return {};
}
```

```go
// Go SDK — switch on message type in your handler
case "__alarm__":
    // process batch
```

**Replacing an alarm**: Calling `alarm-set` while an alarm is already pending atomically replaces it with the new timestamp. The old pending delivery is cancelled.

**Cloudflare equivalence**: `alarm-set(Date.now() + 10_000)` + `case "__alarm__"` maps directly to Cloudflare DO `state.storage.setAlarm(Date.now() + 10_000)` + `async alarm() { ... }`.

### Building Python Actors

```bash
cd examples/python/apps/calculator
./build.sh
```

The build script runs `plexspaces-py build calculator_actor.py -o calculator_actor.wasm --wit-dir
wit/plexspaces-actor` (the SDK CLI in `sdks/python/plexspaces_cli/build.py`), which:
1. Reads the `@actor` classes of the Python file and generates the `actor-world` wrapper
2. Generates the WIT bindings with `componentize-py ... bindings`
3. Compiles the wrapper to a WASM component with `componentize-py ... componentize` (the
   component bundles the Python runtime, so it is tens of MB)

### Example Python Actor

```python
from plexspaces import actor, handler, state

@actor
class Calculator:
    invocation_count: int = state(default=0)

    @handler("add")
    def add(self, operands: list = None) -> dict:
        self.invocation_count += 1
        return {"result": sum(operands or []), "operation": "add"}
```

See `examples/python/README.md` for complete documentation.

### TypeScript WASM Development

TypeScript actors use the same **actor-world** WIT world as Python. Use the
[TypeScript SDK](sdk.md#typescript-sdk): extend `PlexSpacesActor<TState>`, implement
`getDefaultState()` and `on<Op>(payload)` handlers, then build with **jco componentize**
(not Javy).

**SDK Simplification**: The SDK automatically generates WIT TypeScript types during build - client code doesn't need to run `jco types` or import generated files. The SDK abstracts all WIT details away, keeping client code simple.

**Build** (from `examples/typescript/apps/bank_account`):

1. Install deps: `npm install` (includes `@plexspaces/sdk`, `esbuild`, `jco`)
2. Build: `./scripts/build.sh` — runs tsc, esbuild bundle (actor + SDK → single ESM), then `jco componentize account_actor_bundle.mjs --wit wit/plexspaces-actor -o account_actor.wasm --disable all`

**Important**: Use `--disable all` so the component only imports `plexspaces:actor/host`; the PlexSpaces runtime does not provide WASI 0.2.3 that jco would otherwise add.

**SDK Simplification**: 
- WIT TypeScript types are automatically generated by the SDK during build (`npm run build` in SDK)
- Client code doesn't need to run `jco types` or import generated files
- SDK uses iterative JSON serialization to avoid WASM recursion issues
- Just extend `PlexSpacesActor` and implement handlers - SDK handles all WIT details

See [examples/typescript/apps/bank_account/README.md](../examples/typescript/apps/bank_account/README.md) and [sdks/typescript/README.md](../sdks/typescript/README.md) for full docs.

## WASM Actor State Persistence (Durability)

WASM actors support **checkpoint-based durability** via the `get-state()` and `set-state()` WIT interface functions. This follows the [Cloudflare Durable Objects](https://developers.cloudflare.com/durable-objects/) pattern.

### How It Works

1. **Actor manages state internally**: Your WASM actor maintains state in memory
2. **Framework calls `get-state()`**: On shutdown or checkpoint interval, framework gets state
3. **State is persisted**: Framework stores state snapshot in SQLite/PostgreSQL
4. **On restart, `set-state()` is called**: Framework restores state from checkpoint

### Implementing State Persistence

```python
from generated.state_pb2 import ActorState

class StatefulActor:
    def __init__(self):
        self.data = ActorState()

    def get_state(self) -> bytes:
        """Called by framework to checkpoint state."""
        return self.data.SerializeToString()

    def set_state(self, state_bytes: bytes) -> None:
        """Called by framework to restore state on restart."""
        if state_bytes:
            self.data.ParseFromString(state_bytes)
```

### Key Points

- **Proto-first state**: State snapshots are raw bytes, typically protobuf messages defined alongside the actor
- **Typed errors**: `set-state()` and `get-state()` use actor-world `result<_, actor-error>`
- **Graceful degradation**: `set-state()` should handle empty input
- **Size matters**: Keep state small for fast checkpointing

### State Serialization: Float Safety

Float values in actor state are automatically sanitized for WASM safety. The runtime detects special IEEE 754 float values (`NaN`, `Infinity`, `-Infinity`) that are not valid in JSON and replaces them with safe defaults before serialization. On deserialization, these values are restored transparently.

This means actors can use float arithmetic freely (including operations that produce `NaN` or infinity) without worrying about state serialization failures. The sanitization and restoration process is fully transparent to the actor -- no special handling is required in actor code.

### Inter-Actor Ask Pattern (Request-Reply)

WASM actors can communicate with each other using the **ask** pattern (request-reply), following the same semantics as Erlang's `gen_server:call/2`. The Python SDK exposes this via `host.ask()`.

**How it works:**

1. Caller actor invokes `host.ask(target_id, msg_type, payload, timeout_ms)`
2. The SDK serializes the payload and calls the WIT `host.ask` function
3. The Rust runtime creates a **temporary sender** actor with a canonical temporary-sender `ActorId` and a `ReplyWaiter`
4. A request message is created with `id = req-{ULID}` and routed to the target actor
5. Target actor's `handle()` method processes the message and returns a result
6. The runtime wraps the result in a reply message with `id = res-{ULID}` and sends it back to the temporary sender
7. The `ReplyWaiter` receives the reply and returns it to the caller

**Message ID conventions:**
- Request messages: `req-{ULID}` (e.g., `req-01JMXYZ...`)
- Reply messages: `res-{ULID}` (e.g., `res-01JMXYZ...`)
- These prefixes enable tracing request/reply flows in logs

**Example (Python):**
```python
from plexspaces import actor, handler, host, state

@actor
class Coordinator:
    @handler("run")
    def run(self) -> dict:
        # Ask a worker to compute something (request-reply)
        result = host.ask("worker-0//worker::my-app@node-1", "compute", {"x": 42}, timeout_ms=5000)
        return {"status": "ok", "worker_result": result}

@actor
class Worker:
    @handler("compute")
    def compute(self, x: int = 0) -> dict:
        return {"result": x * 2}
```

**Debugging ask flow:** Enable debug logging to trace the full message flow:
```
RUST_LOG=plexspaces_application=debug,plexspaces_actor::actor_registry=debug
```

This will show:
```
WASM ask: sending request via ActorRef  message_id=req-01JMX...  sender_id=coordinator//worker::app@node  recipient_id=worker-0//worker::app@node
registry ask: routing request to target  message_id=req-01JMX...  sender_id=ask_CORR//temp_sender::app@node  correlation_id=CORR
WasmActor handle_message: sending reply  request_id=req-01JMX...  reply_id=res-01JMX...  reply_to=ask_CORR//temp_sender::app@node
registry ask: reply received  request_id=req-01JMX...  reply_id=res-01JMX...
WASM ask: reply received  request_id=req-01JMX...  reply_id=res-01JMX...
```

### Float Handling in Inter-Actor Messages

**Important:** The Python SDK's `handle()` return path uses `json.dumps()` directly, which serializes Python floats as JSON numbers. This ensures that inter-actor `host.ask()` responses preserve numeric types correctly.

Float sanitization (converting floats to strings) is **only** applied in the `get_state()` path for checkpoint persistence safety. The `set_state()` path reverses this with `_desanitize_from_wasm()`. This sanitization is **not** applied to `handle()` responses to avoid corrupting numeric values in inter-actor communication.

If you encounter `"unsupported operand type(s) for +=: 'float' and 'str'"` errors in inter-actor ask responses, ensure your WASM module is built with the latest SDK (>= v0.2.0) where this fix is applied.

### Actor Instance Lifecycle (wasmtime Component Model)

A component-model actor owns **one component instance and one wasmtime Store for its whole
life**. `init()` runs once at birth and every message is one guest call on the same instance, so
the guest keeps its own state between messages and a message does not pay for a new store or a
guest-runtime start (for Python, a whole interpreter). An instance is never shared or reused
across actors, which keeps tenant isolation simple.

Decisions:
1. **No per-message re-instantiation.** The old workaround (a fresh Store after every call, state
   carried by `get_state()`/`set_state()`) was based on wasmtime#8943, which was a missing
   `post_return` in the reporter's code, not a runtime defect: wasmtime 25 already serves
   consecutive calls on one store (test `one_store_serves_consecutive_calls_and_keeps_guest_state`).
   Removing it dropped per-message latency and per-actor memory (numbers in
   [wasm-performance.md](wasm-performance.md)) and ended the loss of in-guest fields that
   `state()` did not declare.
2. **A trap crashes the actor** (let it crash). A guest *error* (the `Err` of `handle`) is an
   ordinary failure and the actor continues. A *trap* (out of fuel, out of memory,
   `unreachable`) leaves the component instance unusable by design, so the call fails with the
   typed `WasmError::GuestTrapped` (`WASM_ERROR_CODE_GUEST_TRAPPED`), which poisons the actor;
   its supervisor restarts it with a fresh instance (`init`, then durable-journal replay when
   durability is on). A non-durable guest therefore loses its in-memory state on a trap.
3. **Fuel is a per-message budget**, refilled before every call (`max_fuel`).
4. **`get_state()`/`set_state()` remain** for checkpoints, durable recovery and migration; the
   runtime no longer calls them around each message.

**Concurrency control:**
- **Global instantiation cap**: `WasmRuntime` holds a semaphore around every instantiation (actor
  start or restart); its size is **`WasmConfig.max_concurrent_instantiations`**, so a spawn burst
  cannot exhaust CPU and memory.
- **Sequential processing per actor**: the Store is behind one lock; messages queue in the mailbox.

### Metrics

State operations are fully instrumented with Prometheus metrics:

- `plexspaces_wasm_get_state_total`: Total checkpoint calls
- `plexspaces_wasm_set_state_total`: Total state restore calls
- `plexspaces_wasm_state_size_bytes`: Size of persisted state

See [Durability Documentation](durability.md#wasm-actor-durability-cloudflare-durable-objects-pattern) for complete details.

## Supervisor Integration for WASM Actors

WASM actors are deployed under a supervisor tree that provides automatic restart on failure. This follows the Erlang/OTP supervision model.

### Default Supervisor Configuration

When deploying a WASM application without explicit supervisor configuration, the server automatically creates a default supervisor:

```
Strategy: OneForOne (restart only the failed actor)
Max Restarts: 5
Children: The WASM actor as a permanent worker
```

### How Supervisor Integration Works

The supervisor integration for WASM actors uses a unified approach:

1. **Factory Function Pattern**: Each WASM actor has a factory function (`StartFn`) that can recreate the actor
2. **`build_wasm_actor` Helper**: Single entry point for building WASM actors with full service wiring
3. **`Supervisor.add_child()`**: Adds WASM actors to the supervisor with proper ChildSpec
4. **Automatic Restart**: When an actor crashes, the supervisor calls the factory to recreate it

### Architecture

```
WasmApplication
  └── Root Supervisor (one-for-one)
       ├── worker-1 (WASM actor) ← Factory can recreate on crash
       └── worker-2 (WASM actor) ← Factory can recreate on crash
```

### Supervisor Tree Actor ID Format

Applications with supervisor trees create actors whose IDs incorporate the child **`name`**, behavior **`actor_type`**, namespace, and node ID. The format is:

**`name//actor_type::namespace@node_id`**

For example, given an application with namespace `my-app` deployed to `node-1` with child identity `name = worker-1`, `actor_type = my_worker`, the actor ID will be:

```
worker-1//my_worker::my-app@node-1
```

This format ensures that all actors within a supervisor tree are uniquely identifiable and properly scoped to their namespace, even when multiple applications share the same node.

### Key Components

**Runtime `plexspaces_actor::ChildSpec`** — created by the WASM layer with a factory, using the child’s resolved canonical identity:
```rust
// `child_actor_id` is the full canonical ActorId (from proto ActorIdentity + namespace + node).
// The supervisor has its own `ActorId` via Supervisor::new(supervisor_id, ...); it must not equal
// this child's ActorId.
let spec = ChildSpec::worker(child_actor_id, start_fn);
```

**`build_wasm_actor()`** - Unified helper that:
- Wires up all services (TupleSpace, ObjectRegistry, JournalStorage, etc.)
- Creates unstarted Actor with proper context
- Returns (Actor, ActorRef) for supervisor management

**Factory Function** - Captured context for restart:
- node, proto_child_spec, module_hash, runtime
- Called by supervisor when actor needs restart

### Supervision Strategies

| Strategy | Behavior | Use Case |
|----------|----------|----------|
| OneForOne | Restart only failed actor | Independent workers |
| OneForAll | Restart all actors | Tightly coupled actors |
| RestForOne | Restart failed + started after | Dependency chain |

### Example: Feature Flags with Supervisor

```bash
# Deploy feature flags service (supervisor auto-created)
./target/debug/plexspaces deploy \
  --node localhost:8000 \
  -i feature-flags-test \
  -w examples/python/apps/feature_flags/feature_flags_actor.wasm
```

The deployed application automatically has:
- OneForOne supervisor
- Automatic restart on crash (up to 5 times)
- Full service access (TupleSpace, ObjectRegistry, etc.)

### Custom Supervisor Configuration

To customize supervisor settings, provide a config TOML file:

```toml
# app-config.toml (the name is the application_id, not a key of the file)
version = "1.0.0"

[supervisor]
strategy = "one_for_one"
max_restarts = 10
max_restart_window_seconds = 60

[[supervisor.children]]
name = "worker-1"
actor_type = "my_worker"
role = "worker"
restart = "permanent"
shutdown_timeout_seconds = 5
```

`name` and `actor_type` are the declaration-time slice (`ActorIdentity`); the server combines them with deploy **namespace** and **node_id** into the canonical `ActorId` string (`name//actor_type::namespace@node_id`). Use a lowercase **`actor_type`** slug matching `plexspaces.common.v1.ActorIdentity` (same pattern as the `actor_type` field on `ActorId`).

Optional **`behavior_kind`** on the same child is **OTP-style metadata only** (for example `GenServer`, `GenEvent`, `Workflow`). It must not be reused as `actor_type`: the behavior class / WASM dispatch key and `BehaviorRegistry` factory key is always the **`actor_type`** slug.

Deploy with custom config:
```bash
zip -j /tmp/my-app.zip my_actor.wasm app-config.toml
curl -X POST http://localhost:8000/api/v1/applications/deploy \
  -H "Authorization: Bearer $TOKEN" \
  -F "application_id=my-app" \
  -F "version=1.0.0" \
  -F "app_file=@/tmp/my-app.zip"
```

## Best Practices

1. **Use HTTP for Large Files**: Always use HTTP multipart for files >5MB
2. **Optimize Before Deploy**: Run `wasm-opt` on all WASM files
3. **Version Control**: Tag WASM files with version numbers
4. **Content-Addressable**: Use module hash for caching (automatic)
5. **Language Selection**: Choose language based on size/performance requirements
6. **Test Locally First**: Verify WASM file works before deploying to production
7. **Monitor Deployment**: Check dashboard after deployment to verify application is running

## Integration Tests

HTTP multipart deployment is covered by
`crates/node/tests/suite/wasm_application_spec_integration_tests.rs`. The module is part of the
`node_integration_tests` test target (`crates/node/tests/integration_tests.rs`, which includes
`suite/`), so it also runs as part of `make test`:

```bash
# Run the WASM application deployment tests
cargo test -p plexspaces-node --test node_integration_tests wasm_application_spec_integration_tests
```

The tests start in-memory nodes with authentication disabled and need no WASM build step: they
upload the checked-in fixture `crates/wasm-runtime/tests/fixtures/calculator_actor.wasm` (a zip
wrapping it) through the multipart deploy endpoint and verify the result through the application
manager and the dashboard service.

Tests cover:
- Empty node shows zero applications
- Deployment creates an `ApplicationSpec` from `app-config.toml` or auto-generates one from `application_id` and `version`
- Dashboard reflects deploy and undeploy
- Undeployment by `application_id`; an ignored `name` form field is neither a lookup key nor a registry entry
- Multiple applications on one node
- Error handling for the unsupported component case

## References

- **[SDK Guide](sdk.md)** - Python and TypeScript SDKs for building WASM actors
- **[Polyglot WASM Development Guide](polyglot.md)** - Polyglot development (Python, TypeScript, Rust, Go) with WIT abstractions
- **[Python WASM Examples](../examples/python/README.md)** - Python WASM actors with componentize-py
- **[TypeScript Bank Account Example](../examples/typescript/apps/bank_account/README.md)** - TypeScript WASM with jco and actor-world WIT
- [WIT Specification](https://github.com/WebAssembly/component-model/blob/main/design/mvp/WIT.md)
- [componentize-py](https://github.com/bytecodealliance/componentize-py) - Python to WASM Component compiler
- [jco](https://bytecodealliance.github.io/jco/) - JavaScript/TypeScript componentize (componentize-js)
- [wasm-opt Documentation](https://github.com/WebAssembly/binaryen)
- [HTTP Multipart Upload Best Practices](https://developer.mozilla.org/en-US/docs/Web/HTTP/Methods/POST)

---

## TinyGo WASM Constraints and Known Issues

Go examples in PlexSpaces use [TinyGo](https://tinygo.org/) compiled to WASM. TinyGo is a subset of the
Go runtime with specific limitations that affect how actor code must be written.

### JSON Marshaling of NaN / Infinity (Critical)

**Issue**: TinyGo's `encoding/json` traps (WASM `unreachable` instruction) when it encounters a
`NaN` or `Inf` `float64` value during marshaling. Standard Go would return an `UnsupportedValueError`
— TinyGo panics instead, which surfaces as a WASM handle_message failure with a backtrace showing
`strconv.ryuDigits32` → `reflectlite.Value.IsNil` → the actor function.

**Symptom**:
```
WASM handle_message failed: … wasm backtrace:
    strconv.rightShift (strconv/decimal.go)
    (*reflectlite.RawType).Kind / (reflectlite.Value).IsNil
    strconv.ryuDigits32 (strconv/ftoaryu.go)
    main!(*main.MyActor).OnRun
```

**Fix**: Sanitize every `float64` returned from the actor before passing it to `json.Marshal`:

```go
func safeFloat(f float64) float64 {
    if math.IsNaN(f) || math.IsInf(f, 0) {
        return 0.0
    }
    return f
}

// Guard division-by-zero paths that produce NaN:
granularity := 0.0
if totalCoordMs > 0 {
    granularity = float64(totalComputeMs) / float64(totalCoordMs)
}

// Wrap all float64 fields before returning:
return map[string]interface{}{
    "granularity_ratio": safeFloat(granularity),
    "final_loss":        safeFloat(loss),
}
```

### Large `numFeatures` With Struct-Slice JSON Marshaling

**Issue**: Increasing `numFeatures` significantly (e.g. 100) in compute-heavy actors causes the same
`reflectlite.Value.IsNil` WASM trap even when individual float values look finite. The root cause
is interaction between large heap allocations (multiple `make([]float64, 100)` per scatter-gather
round), TinyGo's conservative GC, and reflection-based JSON marshaling of `[]SomeStruct` slices
embedded in `map[string]interface{}`.

**Workaround**: Keep `numFeatures` small (≤ 10) and scale compute work by increasing
`samples_per_client` and `local_epochs` instead. For example, `samples=50000, epochs=20,
features=10` yields ~10M float ops per client per round, which registers clearly in ms-level
timestamps without triggering the marshaling trap.

### Excessive Per-Iteration Allocations

**Issue**: Allocating a slice inside a hot loop (e.g. `for i := 0; i < count; i++ { buf :=
make([]float64, n) }`) creates enormous GC pressure in TinyGo. With 5000 iterations × 100 float64
elements, this is ~4 MB of garbage per scatter-gather call. TinyGo's WASM GC may fail to reclaim
fast enough, causing an allocator trap.

**Fix**: Allocate once outside the loop and reuse or zero the slice:

```go
// ❌ Allocates count × numFeatures slices
for i := 0; i < count; i++ {
    trueWeights := make([]float64, numFeatures)
    // ...
}

// ✅ Allocate once, reuse
trueWeights := make([]float64, numFeatures)
for i := 0; i < count; i++ {
    // use trueWeights
}
```

### Stack Size

TinyGo uses a per-goroutine heap stack (not a native call stack). Deep recursion is possible but
allocates heap memory. Avoid mutual recursion or deeply recursive data processing within a single
actor call. Iterative approaches are preferred for WASM actors.

### No `fmt.Sprintf` for Critical Paths

`fmt.Sprintf` is notably slow in TinyGo WASM. For string formatting in hot paths, use manual
string concatenation or `strconv.AppendInt` / `strconv.AppendFloat`.

### `regexp` Package Causes WASM Trap (CRITICAL)

**Issue**: Importing `"regexp"` in a TinyGo WASM actor causes a WASM trap during `_start`
(the Go runtime initialization phase). The PlexSpaces framework catches the trap and reports it
as `"ERROR: no actor registered for actor_type=… role=…"`, which is misleading. The actual root
cause is the `regexp` package's initialization failing in TinyGo's WASM runtime.

**Symptom**:
```
WASM instantiation failed: Actor function call failed: actor-world init() error:
ERROR: no actor registered for actor_type='your_wasm' role='your_role'
```

**Fix**: Replace all `regexp` usage with strings-based scanning:

```go
// ❌ DO NOT USE - causes WASM trap in TinyGo
import "regexp"
var tsRegex = regexp.MustCompile(`(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})`)

// ✅ Use strings-based scanning instead
func extractTimestamp(s string) string {
    for i := 10; i < len(s)-8; i++ {
        if s[i] == 'T' {
            c := s[i-10 : i+9]
            if len(c) == 19 && c[4] == '-' && c[7] == '-' && c[13] == ':' && c[16] == ':' {
                return c
            }
        }
    }
    return ""
}
```

**Rule**: Never import `"regexp"` in a TinyGo WASM actor. Use `strings.Contains`,
`strings.Index`, `strings.HasPrefix`, character scanning, or pre-computed string logic instead.

### `float64` in `map[string]any` Causes WASM Trap (CRITICAL)

**Issue**: Putting a `float64` value in a `map[string]any` and calling `json.Marshal` crashes TinyGo
WASM (SDK host calls encode their map arguments with `SafeMarshal`, so they are not affected):

```
WASM trap: strconv.genericFtoa / strconv.bigFtoa / strconv.rightShift
```

**Root cause**: TinyGo's `strconv.genericFtoa` (float-to-string) has a broken slow-path in its
WASM build. Any float64 that requires the extended decimal representation (including most
non-trivial floats) crashes.

**Recommended fix**: Use `plexspaces.SafeMarshal` instead of `json.Marshal` for actor response
maps. `SafeMarshal` converts float64 values using integer arithmetic, avoiding the broken path:

```go
// In your actor file — replace the standard marshal helper:
func marshal(v any) string {
    return plexspaces.SafeMarshal(v)  // ✅ TinyGo WASM safe, handles float64 and nested maps
}

// Example response map — float64 values work safely:
return map[string]any{
    "granularity_ratio": 2.8,   // float64 ✅
    "speedup":           1.75,  // float64 ✅
    "efficiency_pct":    94.0,  // float64 ✅
    "metrics_per_sec":   177000, // int ✅
}
```

**Fallback (no SafeMarshal)**: Integer-scale float values before storing in maps:
```go
granularityX10 := 0
if coord > 0 { granularityX10 = int(compute * 10 / coord) }
// In response: "granularity_ratio": granularityX10  (divide by 10 on the client)
```

### Nested `map[string]any` Marshaling Causes WASM Trap (CRITICAL)

**Issue**: Passing a nested `map[string]any` (a map whose values are themselves `map[string]any`) to
`json.Marshal` crashes TinyGo WASM with the following backtrace pattern. The SDK host calls
(`h.Tell`, `h.ApplicationMetricsAdd`, ...) encode their `map[string]any` arguments themselves
(`marshalPayload` uses `SafeMarshal`; `ApplicationMetricsAdd` writes protobuf), so nested maps are
safe there; the trap needs your own `json.Marshal` of a map or a struct holding one:

```
0: (*encoding/base64.Encoding).decodeQuantum
1: slices.symMergeCmpFunc[internal/fmtsort.KeyValue]
2: <your actor function>
```

**Root cause**: TinyGo's WASM function-table dispatch is broken for certain generic
instantiations of `slices.SortStableFunc`. When `json.Marshal` sorts the keys of a nested
`map[string]any`, it triggers `internal/fmtsort.Sort` → `slices.SortStableFunc[fmtsort.KeyValue]`.
TinyGo calls the wrong function-table entry, landing in `base64.decodeQuantum` and trapping.

**Symptom**:
```
WASM handle_message failed: Actor function call failed: Simple actor handle() call failed:
error while executing at wasm backtrace:
    0: (*encoding/base64.Encoding).decodeQuantum
    1: slices.symMergeCmpFunc[internal/fmtsort.KeyValue]
    2: (*main.YourActor).yourMethod
```

**Recommended fix**: Use `plexspaces.SafeMarshal` (see above). It iterates map keys without
calling `fmtsort.Sort`, so nested maps are safe:

```go
func marshal(v any) string { return plexspaces.SafeMarshal(v) }

// ✅ Nested maps work with SafeMarshal:
return map[string]any{
    "status":   "ok",
    "severity": map[string]any{"critical": 2, "warning": 5},
}
```

**Fallback (no SafeMarshal)**: Use flat maps (no map values that are themselves maps):

```go
// ❌ CRASHES: nested map[string]any passed to json.Marshal
body, _ := json.Marshal(map[string]any{
    "counter_metrics": map[string]any{"events": 100},  // nested map — crashes
})
// ✅ SafeMarshal, or the SDK call itself, which encodes the map safely
body := plexspaces.SafeMarshal(map[string]any{
    "counter_metrics": map[string]any{"events": 100},
})
```

Also avoid `fmt.Sprintf("%v", someMap)` or any `fmt` verb that prints a map — these trigger the
same `fmtsort.Sort` path:

```go
// ❌ CRASHES: fmt.Sprintf with a map triggers fmtsort.Sort
batchBytes += len(fmt.Sprintf("%v", event))  // event is map[string]any

// ✅ Use direct field access
if sz, ok := event["_size"].(int); ok {
    batchBytes += sz
}
```

**Rule**: In TinyGo WASM actors, use `plexspaces.SafeMarshal` for actor response maps. It handles
both float64 values and nested maps safely. Never pass nested `map[string]any` to raw `json.Marshal`,
and never use `fmt` verbs to format a map value.

In the WASM build `SafeMarshal` (`sdks/go/plexspaces/safe_marshal_wasm.go`) writes map keys in
iteration order (unsorted) and encodes a type it has no case for (a struct, a pointer) as `null`,
so response values must be maps, slices of basic types or basic types.

### Debugging WASM Traps

TinyGo WASM backtraces show symbol names at the crash address, not a Go-style stack trace. Frames
are listed lowest to highest address, not caller order. The **last** frame is the actor function;
the first frames are library internals in the crash path. To narrow down the crash location, add
explicit checkpoint returns early in the function and binary-search the failing region.
- [WASM Calculator Example](../examples/rust/apps/calculator/README.md)
