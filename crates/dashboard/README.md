# PlexSpaces Dashboard

Dashboard service and UI for monitoring PlexSpaces nodes, applications, tenants, and actors.

## Features

- **Home Page**: Aggregated metrics across all nodes with tenant and application inventories
- **Node Page**: Detailed metrics and data for an individual node
- **Application Page**: Full-page application view with namespace-first identity, application metrics, and filtered actors
- **Tenant Page**: Full-page tenant view with application inventory and filtered actors
- **Real-time Updates**: Embedded JavaScript polling for live data and chart refresh; polling stops while the tab is hidden (`dashboardPoll` in `layout.js`)
- **Design**: one stylesheet (`static/dashboard.css`): dark navigation rail, KPI tiles, cards, tables; charts are drawn by a small dependency-free SVG helper (`PlexCharts` in `layout.js`), so the pages need no external scripts and work offline
- **Search & Filter**: Filter by tenant, node, cluster with datetime support
- **Pagination**: Support for large datasets
- **Actor Actions**: View actor metrics and stop actors directly from node, tenant, and application tables
- **Build Metadata**: Footer shows embedded PlexSpaces version, optional git commit, and last refresh time
- **Multi-node Support**: Aggregate metrics from multiple nodes in a cluster
- **Tenant Isolation**: Role-based filtering (admin vs non-admin)
- **System Metrics**: Process-local CPU and memory for node dashboard views, plus host/system metrics where explicitly requested
- **Dependency Health Monitoring**: Monitor external dependencies (PostgreSQL, Redis, Kafka, object-store, DynamoDB, SQS) with circuit breaker state

## Architecture

- **DashboardService**: gRPC service for aggregating metrics from local and remote nodes
- **Dashboard Handlers**: HTTP handlers for serving HTML pages and static assets
- **Static Assets**: HTML templates, CSS, and JavaScript embedded in binary
- **Actor behavior filtering**: Dashboard actor views use runtime `behavior_kind` carried by live actor refs and filter it at query time rather than maintaining dashboard-specific behavior registries

## Source Layout

`src/dashboard_handlers.rs` only holds the gateway state type and the route table (`create_dashboard_router`); handlers live in one module per resource area under `src/dashboard_handlers/`.

| File | Purpose |
|------|---------|
| `dashboard_handlers.rs` | `HttpGatewayState`, `create_dashboard_router`, module declarations |
| `dashboard_handlers/pages.rs` | HTML pages and embedded static assets (CSS/JS) |
| `dashboard_handlers/request.rs` | Shared helpers: scope-header forwarding, pagination parsing, page/timestamp JSON |
| `dashboard_handlers/nodes.rs` | Cluster summary, nodes list, node dashboard (node address visibility rule) |
| `dashboard_handlers/applications.rs` | Applications list and detail, per-application node count |
| `dashboard_handlers/tenants.rs` | Tenant listing from the object registry |
| `dashboard_handlers/actors.rs` | Actors list, detail, stop |
| `dashboard_handlers/registry.rs` | Object registry, key/value and tuplespace views |
| `dashboard_handlers/blobs.rs` | Blob list, presigned URL, tenant-scoped download |
| `dashboard_handlers/metrics.rs` | Local recorder chart summary and metrics table |
| `dashboard_handlers/system.rs` | Dependency health, service links, system info |

Unit tests live in `#[cfg(test)]` modules next to the code they cover; integration tests are in `tests/suite/`.

## Usage

The dashboard is the `dashboard` feature of `plexspaces-node`, which is in that crate's default
features (`default = ["dashboard"]` in `crates/node/Cargo.toml`). The node binary is `plexspaces`
(from `crates/cli`), so the dashboard is part of every `plexspaces start`:

```toml
[dependencies]
plexspaces-node = { path = "../node" }  # "dashboard" is a default feature
```

## Routes

The routes are registered by `create_dashboard_router` in `src/dashboard_handlers.rs` and
declared once more as `DASHBOARD_HTTP_ROUTES` (`plexspaces_common::RouteDecl` rows: the 11 pages
and assets are `Public`, the 20 `/api/v1/dashboard/*` rows need a token). The node's gateway reads
the `Public` rows; tests compare the table with the registrations in both directions and with the
live router, and a secondary lint checks that the body of a public handler names no state, headers or identity (it does not follow helper calls it makes). See
[Security: Route tables](../../docs/security.md#route-tables).

Pages:

- `GET /` and `GET /dashboard` - Home page with aggregated metrics
- `GET /dashboard/node/{node_id}` - Node detail page
- `GET /dashboard/metrics` and `GET /dashboard/metrics/{node_id}` - Metrics page of the local node and of a named node
- `GET /dashboard/application/{name}` - Application detail page
- `GET /dashboard/tenant/{tenant_id}` - Tenant detail page
- `GET /dashboard/users` and `GET /dashboard/tokens` - User and API-token management pages

Static assets:

- `GET /static/dashboard.css` - CSS styles
- `GET /static/dashboard/layout.js` - Shared page layout script

API: the `/api/v1/dashboard/*` routes listed below.

## API Endpoints

All endpoints support pagination via `PageRequest` and return `PageResponse`:

- `GET /api/v1/dashboard/summary` - Get aggregated summary metrics
- `GET /api/v1/dashboard/nodes` - List all nodes
- `GET /api/v1/dashboard/node/{node_id}` - Get node dashboard details
- `GET /api/v1/dashboard/applications` - List applications (with filters)
- `GET /api/v1/dashboard/application/{name}` - Get one application plus its actor slice
- `GET /api/v1/dashboard/tenants` - List visible tenants from application registrations
- `GET /api/v1/dashboard/actors` - List actors (with filters)
- `GET /api/v1/dashboard/dependencies` - Get dependency health status with circuit breaker info
- `GET /api/v1/dashboard/actor/{actor_id}` - Get actor detail for table actions
- `POST /api/v1/dashboard/actor/{actor_id}/stop` - Stop a specific actor
- `GET /api/v1/dashboard/system-info` - Get embedded version/build metadata for the footer
- `GET /api/v1/dashboard/objects` - List object registry entries (actors, tuplespaces, services, VMs) with type/health filters
- `GET /api/v1/dashboard/keyvalue` - List key/value store entries with prefix/namespace filters
- `GET /api/v1/dashboard/tuplespace` - Get tuplespace stats and sample tuples
- `GET /api/v1/dashboard/blobs` - List blob storage entries with kind/prefix filters
- `POST /api/v1/dashboard/blob/{blob_id}/presigned-url` - Generate presigned download URL for a blob
- `GET /api/v1/dashboard/blob/{blob_id}/download` - Download a blob

The three blob endpoints use the same scope as the blob REST and gRPC APIs: the **verified tenant**
(`x-tenant-id`, set by the auth layer from the credentials) and the caller's **current namespace**
(`x-namespace` request header; absent or empty is the empty namespace, a scope of its own). Neither
is read from the query string or body, and admin does not widen the scope, so a blob of another
tenant or namespace is never listed, presigned or downloaded. The node page sends its Namespace
filter as `x-namespace`. The namespace is authorized against the token's grant: a token that
holds only some namespaces and names none (or one it does not hold) gets `403`, not an empty list.

**Namespace visibility.** Every handler builds its in-process request with `dashboard_request`,
which forwards the verified identity and inserts the auth layer's `AuthLayerApplied` marker (from
the HTTP middleware's switch); the service reads only the marker, so a request built any other way
is refused (`401`). A token whose grant lists some namespaces sees, in the application, actor,
object and summary views, only rows of those namespaces (applications by their **registered**
namespace, shown as `namespace` in the JSON, which need not equal the application name), and the
metric views show only the series of those namespaces plus the tenant's user series. A `namespace`
query parameter outside the grant is `403` (a refusal is never reported as `500`). The application
detail page's node count and the tenant list read the registry with the same caller context.
See [Security](../../docs/security.md#namespace-authorization).

Listings that take a `tenant_id` parameter (`summary`, `nodes`, `applications`, `actors`)
honor it only in the system scope, which a node without authentication grants (there is no
tenant identity to protect); with authentication everyone, tenant admins included, is confined
to the verified tenant and naming another gets `PERMISSION_DENIED`. Neither `x-admin` nor
`x-user-roles` widens the scope.

- `GET /api/v1/dashboard/service-links` - List service links configured on a node
- `GET /api/v1/dashboard/metrics-table` - List metrics with name/label filters
- `GET /api/v1/dashboard/local-recorder-summary` - Chart summary of the local metrics recorder

`GetWorkflows` is a gRPC method of `DashboardService` only: the proto names the path
`/api/v1/dashboard/workflows`, but `create_dashboard_router` has no route for it. It is **not** in
the system scope, on any node. Workflow storage is only ever read within one tenant and namespace,
so the request must carry both and answers `PERMISSION_DENIED` otherwise (fail closed): with
authentication the tenant is the verified `x-tenant-id` and the namespace is `x-namespace`; on a
node without authentication the caller must send `x-tenant-id` and `x-namespace` itself. A
cross-tenant workflow view would need an explicit read API; it is not offered.

`/api/v1/dashboard/actors` is the shared table source for node, tenant, and application pages. It supports:
- `behavior_kind` for runtime behavior filtering (`builtin`, `custom`, `gen_server`, `gen_event`, `gen_state_machine`, `workflow`, or a custom behavior name)
- `actor_type` for concrete implementation filtering
- `status` for current lifecycle status filtering

Exit status in the UI is derived from the actor lifecycle state so terminated and failed actors remain visible without separate workflow/FSM-specific endpoints.

Nodes, applications, tenants, and actors all expose offset/limit pagination through the dashboard
HTTP API. Tenant pagination is backed by distinct application-tenant discovery in the object
registry instead of reconstructing tenant ids from other dashboard responses.

### Dependency Health Endpoint

The dependency health endpoint provides detailed information about external dependencies:

```bash
curl http://localhost:8000/api/v1/dashboard/dependencies | jq
```

Response includes:
- **Dependency checks**: Status of each dependency (PostgreSQL, Redis, Kafka, object-store, DynamoDB, SQS)
- **Circuit breaker state**: Current state (Closed, Open, Half-Open) for each dependency
- **Circuit breaker metrics**: Error rates, request counts, trip counts, time in state
- **Criticality**: Whether each dependency is critical (affects readiness) or non-critical (degraded mode)
- **Health status**: Overall health (Healthy, Degraded, Unhealthy)

This information is also included in the node dashboard response under `dependency_health`, but only on the dashboard of the node that answers (the dashboard of another node carries none). `GetDependencyHealth` for another node is `InvalidArgument`, and its response always carries the answering node's real id.

Node-targeted views (objects, blobs, key/values, tuple spaces, metrics, node dashboard) resolve their node in the cluster node table (nodes are infrastructure, not tenant-filtered), so only a registered node is dialled; an unregistered or unreachable node reads as one `NotFound` ("Node not found"). A failing peer call keeps the peer's `PermissionDenied`, `NotFound`, `Unavailable`, `DeadlineExceeded` or `ResourceExhausted` kind and every other kind becomes `Internal`; the text is fixed (the peer's message is only logged), and so is the text of a local store failure. Every call to a peer, setting up the channel included, has its own deadline (5 seconds, `PEER_CALL_TIMEOUT`); a peer that does not answer in time is `DeadlineExceeded`.

`GetNodes` sorts and pages the node table first and then asks the peers for metrics only for the rows of the returned page, at most 8 at a time (`PEER_CALL_CONCURRENCY`), so a page view costs at most one peer call per page row however many nodes are registered; a peer that fails keeps a row without metrics. Below the system scope the node row also hides `cluster_name`.

A listing that must scan the registry (forwarded, or local with an `id_pattern`) accepts a window (`offset + limit`) of at most 9,999 rows (`MAX_SCAN_WINDOW`), beyond which it is `InvalidArgument`. The scan itself follows at most 10 pages per namespace and reads at most 10 pages of 1000 rows in total, matching or not (`MAX_SCANNED_PAGES`, `MAX_SCANNED_ROWS`); a row beyond that is `ResourceExhausted` with a fixed text telling the caller to narrow the id pattern or the namespace (a source that ends exactly at the cap is read to its end). A peer that repeats a page token ends the read with `Internal` (fixed text). The remote service-link read follows the same page cap and repeated-token check.

The application scan (`GetApplications` and the application totals) is bounded by the same scanned-rows cap, and the node table fails with `ResourceExhausted` when it holds more rows than the page cap instead of being cut short silently. One page-size constant serves all of these reads.

The live status of an application row on another node is fetched from the address of that node in the cluster node table, never from the `grpc_address` stored in the application registration (a tenant can write its own registrations). The object registry also refuses a tenant's `APPLICATION` row that names another node. A row whose node is not in the table keeps its registry status; a node that fails once is not asked again in the same scan and is logged once, at debug level.

Rationale and rejected alternatives: [Services](../../docs/services.md#peer-calls-node-table-and-scan-caps).

Service links are stored in the canonical form of their `base_url` (trimmed, parsed and written back: lower-case scheme and host, no default port, no trailing slash on a bare origin), validated when a link is added and when the configuration is loaded. `ListServiceLinks` follows the common page rule: an unset or 0 `page_size` is 100, above 1000 is capped to 1000, a negative one is `InvalidArgument`.

## Dependencies

- Embedded HTML/CSS/JavaScript - Dashboard pages and table actions
- Charts: the in-house SVG helper `PlexCharts` in `static/dashboard/layout.js` (no external library)

## Testing

The crate's own tests are described in [tests/README.md](tests/README.md) and follow the rules in
[docs/testing.md](../../docs/testing.md) (no skip paths, ports from `reserve_free_port`). The two
WASM deployment tests are `#[ignore]`d (run with `cargo test -p plexspaces-dashboard --test
all_tests -- --ignored wasm_deployment_with`). The sections below are for trying the dashboard on a cluster.

### Prerequisites

1. **Kubernetes cluster** (local or remote)
   - Minikube, Kind, or cloud Kubernetes (EKS, GKE, AKS)
   - `kubectl` configured and connected

2. **Docker** (for building container images)
   - Docker Desktop or Docker Engine

3. **Build tools**
   - Rust toolchain (`cargo`, `rustc`)
   - `make` (for building project)

4. **Optional tools** (for testing)
   - `curl` - For API testing
   - `jq` - For JSON parsing
   - `grpcurl` - For gRPC testing (optional)

### Step 1: Build the Node Binary

The node binary is `plexspaces` (package `plexspaces-cli`, `crates/cli`); the dashboard is part of it.

```bash
# Build the binary
cargo build --release -p plexspaces-cli

# Or build the whole workspace
make build

# Build the Docker image (the Dockerfile builds plexspaces-cli with plexspaces-node/dashboard)
docker build -t plexspaces:latest .

# Verify the binary
./target/release/plexspaces start --help
```

### Step 2: Start Node Locally (Quick Test)

```bash
./target/release/plexspaces start --node-id test-node --listen-addr 0.0.0.0:8000
```

The flags are `--node-id` (default `node-1`), `--listen-addr` (default `0.0.0.0:8000`) and
`--release-config <FILE>` (`Commands::Start` in `crates/cli/src/main.rs`). gRPC and the dashboard
HTTP routes share the one listen address. Access the dashboard at http://localhost:8000.

A node whose release config enables authentication needs a JWT (see
[Security](../../docs/security.md) and `scripts/gen-test-jwt.sh`); the `curl` examples below omit
the `Authorization` header and apply to a node without authentication.

### Step 2b: Deploy Test Environment (Kubernetes)

`tests/k8s/` holds the manifests for two PlexSpaces nodes (`plexspaces-node-1`,
`plexspaces-node-2`) with an object store and PostgreSQL in the `plexspaces-test` namespace. The
nodes run the image `plexspaces:latest` built in Step 1:

```bash
kubectl apply -f tests/k8s/namespace.yaml
kubectl apply -f tests/k8s/
```

See the [Kubernetes test configs](../../tests/k8s/README.md) for the file list. For a
production-style deployment use `scripts/deploy-k8s.sh` (usage in its header).

### Step 3: Verify Deployment

Check that all pods are running:

```bash
# Check pod status
kubectl get pods -n plexspaces-test

# Expected output:
# NAME                                  READY   STATUS    RESTARTS   AGE
# object-store-xxx                      1/1     Running   0          2m
# postgres-xxx                          1/1     Running   0          2m
# plexspaces-node-1-xxx                1/1     Running   0          1m
# plexspaces-node-2-xxx                1/1     Running   0          1m
```

Check node logs:

```bash
# Node 1 logs
kubectl logs -n plexspaces-test deployment/plexspaces-node-1 --tail=50

# Node 2 logs
kubectl logs -n plexspaces-test deployment/plexspaces-node-2 --tail=50
```

### Step 4: Port Forward to Access Dashboard

Set up port forwarding to access the dashboard from your local machine:

```bash
# Terminal 1: Port forward Node 1
kubectl port-forward -n plexspaces-test svc/plexspaces-node-1 8000:9001

# Terminal 2: Port forward Node 2 (optional, for multi-node testing)
kubectl port-forward -n plexspaces-test svc/plexspaces-node-2 8093:9001
```

### Step 5: Access Dashboard in Browser

Open your browser and navigate to:

- **Node 1 Dashboard**: http://localhost:8000/
- **Node 2 Dashboard**: http://localhost:8093/ (if port-forwarded)

You should see:
- Home page with aggregated metrics (clusters, nodes, tenants, applications)
- Nodes, applications, and tenants tables with drill-down links
- Node, application, and tenant pages with behavior-filtered actor tables

### Step 6: Deploy Test Application

Deploy a WASM application to generate metrics for the dashboard. Build an example WASM application and deploy it with the CLI (`plexspaces deploy`, see
[CLI reference](../../docs/cli.md#deploy-application)). The Go chat room example writes its WASM
to `target/examples/go/chat_room/chat_room_actor.wasm` (`build.sh` needs `tinygo` and
`wasm-tools`) and ships an `app-config.toml`:

```bash
bash examples/go/apps/chat_room/build.sh

./target/release/plexspaces deploy --node localhost:8000 \
  --app-id chat-room --version 1.0.0 \
  --wasm target/examples/go/chat_room/chat_room_actor.wasm \
  --config examples/go/apps/chat_room/app-config.toml
```

`examples/go/apps/chat_room/test.sh` deploys the same application through
`POST /api/v1/applications/deploy`; it takes the port from its first argument or `HTTP_PORT`
(default 8091) and a token from `PLEXSPACES_TEST_TOKEN` or `scripts/gen-test-jwt.sh`. All examples are listed in
[Examples](../../examples/README.md).

**Verify Application Deployment:**

```bash
# Check applications list
curl -s http://localhost:8000/api/v1/dashboard/applications | jq '.applications'

# View in dashboard
open http://localhost:8000/  # macOS
# or
xdg-open http://localhost:8000/  # Linux
```

### Step 7: Test Dashboard APIs

The automated checks are the crate's tests (`cargo test -p plexspaces-dashboard`, see
[Development](#development)). By hand:

```bash
# Test summary API
curl -s http://localhost:8000/api/v1/dashboard/summary | jq '.'

# Test nodes API
curl -s http://localhost:8000/api/v1/dashboard/nodes | jq '.'

# Test node dashboard (replace node-1 with actual node ID)
curl -s http://localhost:8000/api/v1/dashboard/node/node-1 | jq '.'

# Test applications API
curl -s http://localhost:8000/api/v1/dashboard/applications | jq '.'

# Test actors API
curl -s http://localhost:8000/api/v1/dashboard/actors | jq '.'

# Test dependency health API
curl -s http://localhost:8000/api/v1/dashboard/dependencies | jq '.'
```

**Test with Filters:**

```bash
# Filter by tenant
curl -s "http://localhost:8000/api/v1/dashboard/applications?tenant_id=test-tenant" | jq '.'

# Filter by name pattern
curl -s "http://localhost:8000/api/v1/dashboard/applications?name_pattern=calc" | jq '.'

# Filter actors by type
curl -s "http://localhost:8000/api/v1/dashboard/actors?actor_type=calculator" | jq '.'

# Pagination: the HTTP list routes take offset and limit (defaults 0 and 100, limit capped at
# 1000; a negative or non-integer value is a 400 whose body names the reason); the response carries a "page" object with offset, limit, total_size,
# total_size_known and has_next. total_size_known is false for a listing that does not count
# its rows (objects, blobs); total_size is then 0 and the page shows "N+ shown".
curl -s "http://localhost:8000/api/v1/dashboard/actors?offset=10&limit=10" | jq '.'
```

The `DashboardService` gRPC `GetWorkflows` call is different: it is keyset-paged with
`page_size` and an opaque `page_token` (response `next_page_token`; see
[Paging](../../docs/detailed-design.md#paging)). The offset routes above still read the whole
list before slicing; that is a known backlog item.

### Step 8: Verify Dashboard Functionality

**Home Page Tests:**

1. **Metrics Widgets**: Verify counts for clusters, nodes, tenants, apps, actors
2. **Search Box**: Test filtering by tenant-id, node-id, cluster-id
3. **Date Filter**: Test datetime range filtering (default: last 24 hours)
4. **Nodes Table**: Verify node list with IDs, clusters, capabilities, links

**Node Detail Page Tests:**

1. **Node Metrics**: Verify node-specific metrics (CPU, memory, messages, actors)
2. **System Metrics**: Verify system-level metrics (CPU, memory, disk, network)
3. **Summary Metrics**: Verify tenant/app/actor counts for this node
4. **Applications Table**: Test search by application name/ID, namespace
5. **Actors Table**: Test search by actor ID, group, type, namespace, tenant
6. **Status Filter**: Test filtering by running/terminated actors
7. **Durable Actors**: Verify journal size and checkpoint info (if applicable)
8. **Pagination**: Test pagination controls for large datasets

**Browser Console Tests:**

Open browser developer console (F12) and verify:
- No JavaScript errors
- HTMX requests completing successfully
- Charts rendering (PlexCharts, no external script)
- Real-time updates working (if polling enabled)

### Step 9: Test Multi-Node Aggregation

If both nodes are running:

```bash
# Port forward both nodes
# Terminal 1:
kubectl port-forward -n plexspaces-test svc/plexspaces-node-1 8000:9001

# Terminal 2:
kubectl port-forward -n plexspaces-test svc/plexspaces-node-2 8093:9001
```

1. Deploy applications to both nodes
2. Access Node 1 dashboard: http://localhost:8000/
3. Verify aggregated metrics show data from both nodes
4. Click on node links to navigate to individual node pages

### Step 10: Cleanup

Remove test environment:

```bash
# Delete all test resources
kubectl delete -f tests/k8s/

# Or delete namespace (removes everything)
kubectl delete namespace plexspaces-test

# Verify cleanup
kubectl get pods -n plexspaces-test
# Should return: No resources found
```

## Troubleshooting

### Dashboard Not Accessible

**Issue**: Cannot access dashboard at http://localhost:8000

**Solutions**:
1. **Verify port-forward is running**:
   ```bash
   kubectl get pods -n plexspaces-test
   kubectl port-forward -n plexspaces-test svc/plexspaces-node-1 8000:9001
   ```

2. **Check node logs for errors**:
   ```bash
   kubectl logs -n plexspaces-test deployment/plexspaces-node-1 --tail=100 | grep -i dashboard
   ```

3. **Verify the binary includes the dashboard** (a default feature of `plexspaces-node`):
   ```bash
   # Check binary was built
   ls -lh target/release/plexspaces
   
   # Or rebuild
   cargo build --release -p plexspaces-cli
   
   # The Dockerfile builds with plexspaces-node/dashboard
   docker build -t plexspaces:latest .
   ```

4. **Check firewall/network settings**:
   ```bash
   # Test port-forward connectivity
   curl -v http://localhost:8000/
   
   # Check if port is listening
   lsof -i :8000  # macOS/Linux
   ```

5. **Verify HTTP port is exposed**:
   ```bash
   # Check service configuration
   kubectl get svc -n plexspaces-test plexspaces-node-1 -o yaml | grep -A 5 ports
   ```

### No Metrics Showing

**Issue**: Dashboard shows zero metrics

**Solutions**:
1. **Deploy test applications to generate metrics** (Step 6).

2. **Check that actors are registered**:
   ```bash
   kubectl logs -n plexspaces-test deployment/plexspaces-node-1 | grep -i "actor\|application"
   ```

3. **Verify ApplicationManager is working**:
   ```bash
   # List applications via API
   curl -s http://localhost:8000/api/v1/dashboard/applications | jq '.applications | length'
   
   # Should return > 0 if applications are deployed
   ```

4. **Check ActorRegistry for registered actors**:
   ```bash
   # List actors via API
   curl -s http://localhost:8000/api/v1/dashboard/actors | jq '.actors | length'
   
   # Check specific actor
   curl -s http://localhost:8000/api/v1/dashboard/actors | jq '.actors[0]'
   ```

5. **Wait for metrics to populate**:
   - Metrics may take a few seconds to appear after deployment
   - Refresh the dashboard page
   - Check browser console for HTMX polling errors

### API Errors

**Issue**: API endpoints return errors

**Solutions**:
1. **Check the route answers**:
   ```bash
   curl -v http://localhost:8000/api/v1/dashboard/summary
   
   # Should return JSON, not HTML
   ```
   A refusal is a gRPC status mapped to an HTTP status (for example `403` for a namespace outside
   the token's grant); see [Security](../../docs/security.md#http-status-of-a-failed-grpc-call).

2. **Verify proto files are generated**:
   ```bash
   make proto
   # Or
   cargo build -p plexspaces-proto
   ```

3. **Check node logs for gRPC errors**:
   ```bash
   kubectl logs -n plexspaces-test deployment/plexspaces-node-1 | grep -i "error\|grpc\|dashboard"
   ```

4. **Verify the query parameters match the proto definitions**:
   ```bash
   grep -A 10 "message GetSummaryRequest" proto/plexspaces/v1/dashboard/dashboard.proto
   ```
   The dashboard routes are `GET` (except the actor stop and blob presigned-URL `POST`s).

5. **Check the port**: gRPC and the dashboard HTTP routes share the node's one listen address
   (`--listen-addr`).

### Pagination Not Working

**Issue**: Pagination controls not functioning

**Solutions**:
1. Verify `PageRequest` and `PageResponse` are properly serialized
2. Check browser console for JavaScript errors
3. Verify HTMX is loading correctly
4. Test pagination via direct API calls

### Remote Node Queries Failing

**Issue**: Cannot query remote nodes

**Solutions**:
1. **Verify ObjectRegistry has node registrations**:
   ```bash
   # Check if nodes can discover each other
   kubectl logs -n plexspaces-test deployment/plexspaces-node-1 | grep -i "node\|registry\|discovery"
   ```

2. **Check network connectivity between nodes**:
   ```bash
   # Test connectivity from node-1 to node-2
   kubectl exec -n plexspaces-test deployment/plexspaces-node-1 -- \
     curl -s http://plexspaces-node-2.plexspaces-test:9001/api/v1/dashboard/summary
   ```

3. **Verify gRPC client configuration**:
   - Check cluster seed nodes are configured correctly
   - Verify node IDs match in configuration

4. **Check node discovery is working**:
   ```bash
   # Both nodes should see each other
   kubectl logs -n plexspaces-test deployment/plexspaces-node-1 | grep "node-2"
   kubectl logs -n plexspaces-test deployment/plexspaces-node-2 | grep "node-1"
   ```

5. **Note**: Remote node aggregation is implemented: the node and application views ask the
   peers in the node table (see the peer-call rules above), so an unreachable peer shows as a row
   without metrics or as `Unavailable` / `DeadlineExceeded`, not as local-only data.

## Development

### Running Tests

```bash
# Unit and integration tests of the crate
cargo test -p plexspaces-dashboard

# Run with output
cargo test -p plexspaces-dashboard -- --nocapture
```

### Building for Development

```bash
# Run a node locally (debug build)
cargo run -p plexspaces-cli -- start --node-id dev-node --listen-addr 0.0.0.0:8000
```

### Adding New Metrics

1. Update proto definitions in `proto/plexspaces/v1/dashboard/dashboard.proto`
2. Regenerate proto code: `make proto`
3. Update `DashboardServiceImpl` to collect new metrics
4. Update frontend HTML to display new metrics
5. Add tests for new functionality

## Production Deployment

For production deployments:

1. **Build the node binary**:
   ```bash
   # Build the binary
   cargo build --release -p plexspaces-cli
   
   # Or build the Docker image
   docker build -t plexspaces:latest .
   ```

2. **Configure authentication** (dashboard respects tenant filtering):
   - The node's JWT layer sets `x-tenant-id`, `x-user-roles` and `x-admin` from the verified
     token and drops any value a client sent (`crates/grpc-middleware/src/jwt.rs`); the dashboard
     filters by tenant and namespace from those. See [Security](../../docs/security.md).

3. **Set up ingress** for external access (instead of port-forward):
   ```yaml
   apiVersion: networking.k8s.io/v1
   kind: Ingress
   metadata:
     name: plexspaces-dashboard
   spec:
     rules:
     - host: dashboard.example.com
       http:
         paths:
         - path: /
           pathType: Prefix
           backend:
             service:
               name: plexspaces-node-1
               port:
                 number: 9001
   ```
   (`9001` is the node's single gRPC and HTTP port in `tests/k8s/services.yaml`; use the port of
   your own Service.)

4. **Configure TLS** for secure connections:
   - Use cert-manager for automatic certificate management
   - Or configure TLS in ingress with your certificates

5. **Set resource limits** in Kubernetes deployments:
   ```yaml
   resources:
     requests:
       cpu: 500m
       memory: 512Mi
     limits:
       cpu: 2000m
       memory: 2Gi
   ```

6. **Enable monitoring** for dashboard service metrics:
   - Dashboard uses `metrics` crate for observability
   - Integrate with Prometheus/Grafana for metrics collection

7. **Configure caching** for aggregated metrics (if needed):
   - Add caching layer for frequently accessed metrics
   - Use Redis or in-memory cache for dashboard data

8. **Multi-node aggregation**:
   - Configure ObjectRegistry for node discovery
   - Set up cluster seed nodes for automatic discovery
   - Dashboard will aggregate metrics from all discovered nodes

## Quick Reference

### Common Commands

```bash
# Build the binary
cargo build --release -p plexspaces-cli

# Start a node
./target/release/plexspaces start --node-id test-node --listen-addr 0.0.0.0:8000

# Deploy the Kubernetes test environment
kubectl apply -f tests/k8s/namespace.yaml && kubectl apply -f tests/k8s/

# Port forward to access dashboard (Kubernetes)
kubectl port-forward -n plexspaces-test svc/plexspaces-node-1 8000:9001

# Deploy an application
./target/release/plexspaces deploy --node localhost:8000 --app-id my-app --wasm app.wasm

# Test dashboard APIs (manual)
curl http://localhost:8000/api/v1/dashboard/summary | jq

# Check logs (local)
RUST_LOG=info ./target/release/plexspaces start --node-id test-node 2>&1 | tee plexspaces.log

# Check logs (Kubernetes)
kubectl logs -n plexspaces-test deployment/plexspaces-node-1 --tail=50 -f

# Cleanup (Kubernetes)
kubectl delete -f tests/k8s/
```

### API Endpoints Quick Reference

```bash
# Summary (aggregated metrics)
curl http://localhost:8000/api/v1/dashboard/summary

# Nodes list
curl http://localhost:8000/api/v1/dashboard/nodes

# Node details
curl http://localhost:8000/api/v1/dashboard/node/node-1

# Applications (with filters)
curl "http://localhost:8000/api/v1/dashboard/applications?name_pattern=calc"

# Actors (with filters)
curl "http://localhost:8000/api/v1/dashboard/actors?actor_type=calculator&status=running"

# Dependency Health (with circuit breaker info)
curl http://localhost:8000/api/v1/dashboard/dependencies
```

## References

- [PlexSpaces Architecture](../../docs/architecture.md)
- [CLAUDE.md Development Guide](../../CLAUDE.md)
- [Dashboard Proto Definitions](../../proto/plexspaces/v1/dashboard/dashboard.proto)
- Dashboard Testing Guide (archived, not published) - quick start guide for local testing
- [Kubernetes Test Configs](../../tests/k8s/README.md)
- [Examples](../../examples/README.md)
- Dependency Monitoring Implementation (archived, not published) - dependency health monitoring details
