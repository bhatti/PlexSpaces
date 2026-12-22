# plexspaces-dashboard

The web dashboard of a node: HTML pages, static assets and the `/api/v1/dashboard/*` JSON routes.
It is an HTTP front end only. The data comes from `DashboardServiceImpl` in
[`plexspaces-services`](../services/README.md), which asks the other nodes of the cluster.

```mermaid
flowchart LR
    B[Browser or curl] -->|HTTP| R[create_dashboard_router]
    R --> P[pages: HTML and static files]
    R --> H[API handlers]
    H -->|gRPC request with identity headers| S[DashboardServiceImpl]
    S -->|peer calls, 5 s deadline| N[other nodes]
    H -->|direct read| BL[blob store]
```

## Use it

The node serves it when built with the `dashboard` feature (a default feature of
`plexspaces-node`). Open `http://localhost:8000/` on a running node.

| Route | What it shows |
|---|---|
| `/`, `/dashboard` | Cluster summary |
| `/dashboard/node/{node_id}` | One node: actors, applications, dependency health |
| `/dashboard/application/{name}`, `/dashboard/tenant/{tenant_id}` | Application and tenant detail |
| `/dashboard/metrics`, `/dashboard/metrics/{node_id}` | Metrics for this or another node |
| `/dashboard/users`, `/dashboard/tokens` | User and API token pages |
| `/api/v1/dashboard/*` | JSON for the pages: `summary`, `nodes`, `applications`, `tenants`, `actors`, `objects`, `keyvalue`, `tuplespace`, `blobs`, `dependencies`, `system-info`, `service-links`, `metrics-table` |

`DASHBOARD_HTTP_ROUTES` lists every route with its access rule, and a test checks it against the
router in both directions. The full list is in [Security](../../docs/security.md#route-tables).

Stop an actor: `POST /api/v1/dashboard/actor/{actor_id}/stop`. Blobs:
`POST /api/v1/dashboard/blob/{blob_id}/presigned-url` and `GET .../download`.

## Rules worth knowing

- **Pages are public, data is not.** Pages and assets are static, so they need no login. Every
  `/api/` route needs a token (a session cookie from OIDC works too). Pages escape the path
  segment they echo, by where it lands (HTML text or a script string).
- **Tenant and namespace come from the token**, never from the query string. Handlers forward only
  the identity headers the service understands and mark the request as seen by the auth layer. A
  request built any other way is refused as unauthenticated.
- **Paging:** list routes take `offset` and `limit`. An unset or zero `limit` means 100, and the
  maximum is 1000. A negative or non-integer value is a 400 that names the reason. The response has
  a `page` object (`offset`, `limit`, `total_size`, `total_size_known`, `has_next`). Listings that
  cannot count their rows (objects, blobs) set `total_size_known` to false.
- **Node-targeted views** (objects, blobs, key-values, tuple spaces, metrics, node dashboard) only
  dial nodes in the cluster node table. Unknown or unreachable nodes read as `NotFound`.
- **Dependency health** (`/api/v1/dashboard/dependencies`) reports the answering node only: each
  dependency's status, circuit-breaker state and whether it is critical.
- **Security headers** (`nosniff`, no referrer, no framing) are added to every route by one layer.
- Scan limits, peer deadlines and the rejected alternatives are in
  [Services](../../docs/services.md#peer-calls-node-table-and-scan-caps).

## Source map

| Path | Role |
|---|---|
| `src/lib.rs` | Re-exports `create_dashboard_router`, `DASHBOARD_HTTP_ROUTES`, `DashboardServiceImpl` |
| `src/dashboard_handlers.rs` | Route table and shared `HttpGatewayState` (must match the node's, so the routers merge) |
| `dashboard_handlers/request.rs` | Request building, paging, error-to-status mapping |
| `dashboard_handlers/{pages,nodes,applications,tenants,actors,registry,blobs,metrics,system}.rs` | One module per resource area |

## Dependencies

`plexspaces-services` (the service), `plexspaces-grpc-middleware`, `plexspaces-common`,
`plexspaces-actor`, `axum`. The optional `workflow` feature only turns on the `plexspaces-workflow` dependency. Used by
`plexspaces-node`.

## Test it

```bash
cargo test -p plexspaces-dashboard
```

To try it on a running node, deploy an app and call
`curl -H "Authorization: Bearer $TOKEN" localhost:8000/api/v1/dashboard/summary`
(see [CLI](../../docs/cli.md#create-a-jwt) for `jwt-create`).

More: [Architecture](../../docs/architecture.md), [Metrics](../../docs/metrics.md),
[Getting started](../../docs/getting-started.md).
