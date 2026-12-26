# Metrics and Observability

Every PlexSpaces component records counters, gauges and histograms into one process-wide Prometheus recorder.
You read them as Prometheus text from `GET /metrics`, through the `MetricsService` gRPC API, or in the dashboard.
Code: `crates/services/src/metrics_service` (recorder, exposition, visibility), `crates/actor/src/prometheus_text.rs`, `crates/dashboard`.

## Contents

1. [How metrics flow](#how-metrics-flow)
2. [Reading metrics](#reading-metrics)
3. [Who sees which series](#who-sees-which-series)
4. [Recording your own metrics](#recording-your-own-metrics)
5. [Dashboard](#dashboard)
6. [Embedding: who owns the recorder](#embedding-who-owns-the-recorder)
7. [Metric families](#metric-families)
8. [Conventions](#conventions)

Related: [services](services.md), [security](security.md), [actor system](actor-system.md), [message routing](message-routing.md), [websocket](websocket.md).

---

## How metrics flow

```mermaid
flowchart LR
    C["metrics::counter! / gauge! / histogram! in any crate"] --> R["One Prometheus recorder per process"]
    R --> H["GET /metrics"]
    R --> G["MetricsService gRPC"]
    R --> D["Dashboard"]
    R --> N["NodeService.GetMetrics"]
```

- The recorder is installed once at node start (`install_metrics_recorder`). The first installer's `MetricsConfig` wins.
- No secondary store: `NodeService.GetMetrics` and the dashboard parse the same Prometheus text. If no recorder is installed (unit tests), the macros do nothing.
- Histograms render as Prometheus summaries; each quantile is its own series. The default is p50 and p90. Change it for all histograms (values `0.0..=1.0`, at most 16):

```yaml
runtime:
  metrics:
    quantiles: [0.5, 0.9, 0.99]
```

---

## Reading metrics

| How | Who may call | Notes |
|---|---|---|
| `GET /metrics` | A bearer token when authentication is on; anyone when off | Prometheus text, filtered to the caller's tenant |
| `MetricsService.ExportPrometheus` | System scope only (no user token) | The whole node registry |
| `MetricsService.GetMetrics` | System scope; peer nodes | Structured `Metric` messages; filter by name glob and labels |
| `MetricsService.ListMetricDefinitions` | Any authenticated member | Catalog of the core series: name, type, help, labels, buckets |
| Dashboard RPCs | Members | `GetDashboardMetrics`, `GetMetricsTable`; tenant scoped |

`docs/openapi.json` lists `GET /api/v1/metrics`, but the node does not mount it: use `/metrics` or gRPC ([services](services.md#rest-gateway-and-openapi)).

```bash
# Node without authentication: the whole registry
curl http://localhost:PORT/metrics
# Node with authentication: only the token's tenant
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:PORT/metrics
```

**Scraping with Prometheus.** The registry mixes every tenant's series with node-level ones, so with authentication on `/metrics` is not anonymous. Create a long-lived API token ([security](security.md)) and run one scrape job per tenant:

```yaml
scrape_configs:
  - job_name: plexspaces-tenant-a
    metrics_path: /metrics
    authorization:
      type: Bearer
      credentials_file: /etc/prometheus/plexspaces-tenant-a.token
    static_configs:
      - targets: ["node1:PORT", "node2:PORT"]
```

Node-level series (process CPU and memory, topology, counters without a tenant) are not part of any tenant's view. There is no platform-operator role yet, so with authentication on they are not reachable over HTTP.

---

## Who sees which series

One rule (`MetricsVisibility`) applies to `/metrics`, `GetMetrics` and the dashboard views:

- With authentication **off**, a caller sees everything.
- A caller who may name the empty namespace (an admin, the `"*"` grant, a delegated peer call) sees all of its tenant's series.
- A token whose grant lists namespaces sees the tenant's series labeled with one of them, plus the tenant's own user series. Any tenant series without a `namespace` label is hidden from it, since it may add up namespaces it was not granted.
- A `namespace` request field or label filter outside the grant is `PermissionDenied`.
- Dashboard `tenant_id` label filters are replaced by the caller's own tenant.

---

## Recording your own metrics

`MetricsService.RecordMetric` (any authenticated member) records a counter or gauge exported as `plexspaces_user_<name>`.

- Names starting with `plexspaces_` are rejected; name and label keys are snake_case identifiers.
- At most 4 labels, each at most 64 characters. The keys `tenant_id`, `namespace` and `node_id` are reserved.
- Limits: 128 distinct user series per tenant, 1024 per node (`RESOURCE_EXHAUSTED` beyond).
- A metric keeps the type (counter or gauge) it was first recorded with (`FAILED_PRECONDITION` otherwise).
- User series carry the caller's `tenant_id` but no `namespace`, so every token of the tenant can read them back. Treat them as tenant-level data.

The three typed RPCs `RecordMessageRouting`, `RecordActorActivation` and `RecordChannelMetrics` write framework series and are system-only; they exist for in-process and test use.

Inside Rust framework code, emit directly:

```rust
metrics::counter!("plexspaces_actor_messages_routed_total",
    "tenant_id" => tenant, "namespace" => ns).increment(1);
```

To read metrics in code, take an `Arc<dyn MetricsServiceAccess>` in your constructor (`export_prometheus_text()`); the service locator does not hold it.

---

## Dashboard

The dashboard is served by the node itself (feature `dashboard`): pages at `/` and `/dashboard`, `/dashboard/metrics`, `/dashboard/node/{node_id}`, `/dashboard/application/{name}`, plus JSON under `/api/v1/dashboard/*` (`summary`, `nodes`, `actors`, `applications`, `dependencies`, `metrics-table`, `local-recorder-summary`, ...). All dashboard routes need authentication when it is on. Metric views follow the visibility rules above. The full route list is in `crates/dashboard/src/dashboard_handlers.rs`; the gRPC form is `DashboardService` ([services](services.md)).

Host CPU, memory, disk and network figures are described under [Host system metrics](#host-system-metrics).

---

## Embedding: who owns the recorder

The `metrics` facade has one recorder per process. By default the node installs a Prometheus recorder, serves it at `/metrics`, and runs a 1-second upkeep task that drains the recorder's histogram buffers. Without that drain memory grows with traffic until someone scrapes, so the upkeep runs whether or not anything scrapes. It stops when the node shuts down.

An application that installs its own recorder (OpenTelemetry, StatsD, ...) before building the node sets `runtime.metrics.external_recorder: true` or calls `NodeBuilder::with_external_metrics_recorder()`. Then:

- the node installs no recorder and starts no upkeep; every `plexspaces_*` series goes to your recorder;
- `/metrics` answers 404 and the gRPC `ExportPrometheus` answers `FAILED_PRECONDITION`, because the node has nothing to render;
- without the flag, a recorder that already exists makes `try_build()` return `ServiceInitError::MetricsRecorderUnavailable` (no panic).

Tests: `crates/services/tests/metrics_recorder_ownership.rs`, `sdks/rust/plexspaces-sdk/tests/embedded_metrics_recorder.rs`.

---

## Metric families

Names are exact (prefix `plexspaces_` unless noted); labels are in braces. `tenant_id` and `namespace` are on every actor-owned series. Verify a name with `grep -rn "<name>" crates`. The catalog from `ListMetricDefinitions` covers the core series (routing, activation, channels, gRPC, node and application deploy, outbox); the rest are read with `GetMetrics` or `/metrics`.

### Message routing
`actor_messages_routed_total`, `actor_messages_failed_total{reason}`, `actor_message_routing_duration_seconds` (sampled: the first delivery of a scope, then 1 in 64; see [performance](performance.md#results)), `actor_registry_tell_total{outcome}`, `actor_ref_ask_total{outcome}`, `actor_ref_ask_errors_total{reason}`, `actor_ask_errors_total{reason}`, `actor_tell_reliable_total{outcome}` (`direct`, `outbox`, `failed`, `rejected_local_full`), `actor_remote_nodes_degraded` (nodes with failure state: a failure was seen and the node has not recovered), `actor_messages_expired_total` (messages skipped because their ttl ran out), `actor_spilled_scopes` (tenant/namespace/node scopes with stored messages ordering later sends), `actor_pending_asks_inflight`, `actor_pending_asks_expired_total`, `actor_deferred_to_successor_total`, `actor_remote_breaker_rejected_total` (sends refused at once because the node's circuit is open). Source: `crates/actor/src/actor_registry/metrics.rs`, `pending_asks.rs`; meaning in [message routing](message-routing.md#reference-limits-and-metrics).

### Actor lifecycle
`actor_spawn_total`, `actor_spawn_with_facets_total`, `actor_activations_total`, `actor_activation_errors_total`, `actor_activation_duration_seconds`, `actor_active`, `actor_init_total`, `actor_init_errors_total`, `actor_terminate_total`, `actor_terminate_errors_total`, `actor_state_transitions_total`, `actor_exit_handled_total`, `actor_exit_propagated_total`, `actor_drain_dropped_total`, `actor_quota_refusals_total`. Message loop: `actor_messages_received_total`, `actor_messages_processed_total`, `actor_message_processing_errors_total`, `actor_message_processing_duration_seconds` (sampled like the routing duration), `actor_messages_rejected_total`, `actor_messages_short_circuited_total`. Source: `crates/actor/src/actor_instance/metrics.rs`.

### Shard groups
`actor_shard_groups_created_total`, `actor_shard_operations_total`, `actor_shard_operations_failed_total`, `actor_shard_messages_sent_total`, `actor_shard_messages_received_total`.

### Supervision
`supervisor_child_started_total`, `supervisor_child_restarted_total`, `supervisor_child_shutdown_total`, `supervisor_restart_turn_seconds`, `supervisor_events_dropped_total`.

### Facet system
`facet_attach_total`, `facet_detach_total`, `facet_active_total`, `facet_intercept_total`, `actor_facets_attached_total`.

### Journaling and durability facets
`journaling_entries_appended_total`, `journaling_append_duration_seconds`, `journaling_checkpoints_created_total`, `journaling_checkpoint_errors_total`, `journaling_checkpoint_duration_seconds`, `journaling_replays_total`, `journaling_replay_duration_seconds`, `journaling_storage_duration_seconds`, `journaling_reminders_total{outcome}`, `journaling_schema_validation_rejections_total`, `journaling_schema_validation_warnings_total`, `journaling_execution_trace_exported_total`, `journaling_timer_exit_cancelled_total`, `journaling_timer_down_total`, `journaling_virtual_actor_exit_total`, `journaling_virtual_actor_down_total`. See [durability](durability.md).

### Channel operations
`channel_operations_total`, `channel_errors_total`, `channel_operation_duration_seconds`, `channel_backend_operations_total` (`crates/channel/src/observability.rs`).

### Mailbox
`mailbox_enqueue_total`, `mailbox_delivery_total`, `mailbox_persist_failed_total`, `mailbox_ctrl_enqueued_total`.

### Outbox
`outbox_enqueued_total`, `outbox_expedited_total`, `outbox_relay_delivered_total`, `outbox_relay_retries_total`, `outbox_relay_dead_lettered_total`, `outbox_relay_pending`, `outbox_relay_holds_total` (a failed delivery held its destination to keep order), `outbox_relay_released_total` (claimed messages given back untried), `outbox_relay_lease_abandoned_total`, `outbox_limiter_current_limit`, `outbox_limiter_in_flight` (`crates/channel/src/outbox`).

### Process groups
`process_groups_created_total`, `process_groups_joins_total`, `process_groups_leaves_total`, `process_groups_publish_total`, `process_groups_fanout_size`.

### Object registry
`object_registry_operations_total`, labeled by operation and outcome.

### Node and delivery
`node_messages_routed_total`, `node_local_deliveries_total`, `node_remote_deliveries_total`, `node_failed_deliveries_total`, `node_connect_attempts_total`, `node_registry_heartbeats_total`, `node_shutdown_total`, `node_application_deploy_attempts_total`, `node_health_requests_total`, `node_token_withheld_total`. Cluster gossip: `swim_members_total`, `swim_joins_total`, `swim_deaths_total`, `swim_suspicions_total`, `swim_direct_pings_total`, `swim_indirect_pings_total`, `swim_probe_latency_seconds`, `swim_round_duration_seconds`.

### Application lifecycle
`application_startup_total`, `application_startup_duration_seconds`, `application_shutdown_total`, `application_supervisor_tree_init_total`, `application_tracked_actors`, `application_cascaded_restarts_total` (`crates/application`).

### Workflow runner
`workflow_runs_total`, `workflow_runs_active`, `workflow_claims_total`, `workflow_recovery_scans_total`, `workflow_executions_exhausted_total`. Scheduler and tasks: `scheduler_claim_lost_total`, `scheduler_requests_abandoned_total`, `task_submitted_total`, `task_completed_total`, `task_retries_total`.

### gRPC server
No `plexspaces_` prefix: `grpc_server_started_total`, `grpc_server_handled_total{grpc_code}`, `grpc_server_handling_seconds`, `grpc_server_active_requests`, `grpc_server_msg_received_total`, `grpc_server_msg_sent_total`, with labels `grpc_service` and `grpc_method` (`crates/node/src/node/grpc_metrics_layer.rs`).

### Authentication and authorization
`auth_logins_total`, `auth_token_rejections_total`, `auth_rate_limited_total`, `auth_failures_counted_total`, `auth_limiter_keys`, `auth_limiter_evictions_total`, `grpc_auth_accepted_total`, `grpc_auth_rejections_total{reason}`, `http_namespace_denials_total`, `api_tokens_created_total`, `api_tokens_revoked_total`. See [security](security.md#failed-auth-limiter).

### WebSocket
`ws_thin_nodes_active`, `ws_sessions_closed_total{reason}`, `ws_upgrades_refused_total{reason}`, and the rest in [websocket](websocket.md#reference). Outbound sessions (a thin worker, the Rust client; `crates/ws-session`, `crates/node/src/ws_gateway.rs`): `ws_gateway_connected` (1 while the worker's session to its leader is up), `ws_gateway_dials_total{outcome}`, `ws_gateway_token_redials_total{reason}` (immediate redials after a long session ended by its token or by the refresh ahead of `exp`), `ws_gateway_metrics_reports_total{outcome}` (`sent`, `queue_full`: the worker's pushes of its metrics to the leader, which serves them with a `thin_node` label), `ws_worker_metrics_parts_total{outcome}` (on the leader: `stored`, `complete`, `dropped`, `too_large` parts of workers' reports), `ws_gateway_asks_failed_total` (asks cut off by a lost session), `ws_session_ended_total{reason}` (`peer_closed`, `token_ended`, `idle`, `stopped`), `ws_inbox_rejected_total{reason}` (`overloaded`, `stopped`), `ws_handler_failures_total{reason}` (`timeout`, `panic`), `ws_transport_unavailable_total` (sends refused while the session is down). Channel operations gain `operation="release"` in `channel_backend_operations_total`.

### Outbound HTTP
`outbound_http_request_seconds`, `outbound_http_success_total`, `outbound_http_errors_total`, `outbound_http_retry_total`, `outbound_http_circuit_reject_total` (`crates/http-client`).

### Storage
`tuplespace_requests_total`, `blob_ddb_requests_total`, `blob_expired_removed_total`.

### WASM host calls
`wasm_active_instances`, plus one group per host-call area, typically a `_total` counter, an `_errors_total` counter and a `_duration_seconds` histogram per call: `wasm_messaging_*`, `wasm_keyvalue_*`, `wasm_tuplespace_*`, `wasm_process_*`, `wasm_durability_*`, `wasm_blob_*`, `wasm_locks_*`, `wasm_registry_*`, `wasm_workflow_*`. Also `wasm_call_timeouts_total`, `wasm_module_cache_*` (hits, misses, evictions, size), `wasm_channel_*` (operations, duration, dropped subscriptions) and `wasm_outbox_*` (dispatch, backpressure, limiter waits, status) (`crates/wasm-runtime/src`).

### Host system metrics
Not Prometheus series. `SystemService.GetMetrics` and the node dashboard return CPU, load average, memory, disk and network for the machine, sampled with `sysinfo` at most every 2 seconds (`crates/services/src/host_metrics.rs`). A figure the platform cannot measure is left unset, not zero. Disk sums durable filesystems only, and network sums physical interfaces only. The values describe the whole machine, so tenants see them only in the system scope, for the node that answered.

---

## Conventions

- Names are `snake_case`; counters end in `_total`, duration histograms in `_seconds`.
- **R.E.D.** for core operations: a rate counter, an error counter and a duration histogram.
- Actor-owned series use closed label enums (`outcome`, `reason`, `operation`, `phase`, `kind`) and `message_type`. Actor ids, parent/child ids, group names and error text are never labels (they go to logs and spans), so series counts grow with tenants times namespaces, not with actors.
- `message_type` is bounded per scope: the first 64 values keep their own series, later ones count as `other`.
- Routing series use the namespace of the **target** actor. Only scopes with a registered actor get a series (at most 2048); anything else counts under `tenant_id="__other__"`, `namespace="__other__"`, and one tenant gets at most 64 namespaces.
- Series appear when first used; a counter never incremented does not exist.
- Routing histogram buckets: 0.0001, 0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0 seconds.

Tests: `cargo test -p plexspaces-services --lib -- metrics_service` and `cargo test -p plexspaces-actor --lib -- series_carry` (label key sets).
