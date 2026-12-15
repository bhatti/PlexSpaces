# Metrics and Observability

PlexSpaces uses a unified metrics pipeline built on the Rust [`metrics`](https://docs.rs/metrics) crate with a Prometheus backend. All counters, gauges, and histograms across the framework flow through a single process-wide recorder and are accessible via gRPC API, Prometheus text exposition, and the dashboard.

## Architecture

```
Call sites (metrics::counter!, gauge!, histogram!)
        │
        ▼
┌─────────────────────────────────┐
│  metrics-exporter-prometheus    │  ← single process-wide recorder
│  (OnceLock<PrometheusHandle>)   │    installed at node startup
└─────────────────────────────────┘
        │
        ├──► MetricsService gRPC API     (ExportPrometheus, GetMetrics, ...)
        ├──► HTTP /metrics endpoint      (via MetricsServiceAccess)
        ├──► DashboardService            (overlay on NodeMetrics)
        └──► NodeService.GetMetrics      (operational counters from exposition)
```

The recorder is installed once during `ServiceLocator` initialization by calling `metrics_service::install_metrics_recorder(&MetricsConfig)`. Every `metrics::counter!` / `gauge!` / `histogram!` call site across all crates records into this shared backend with zero additional wiring. The recorder is process-global, so the first installer's `MetricsConfig` wins.

### Histogram quantiles

Histograms render as Prometheus summaries, and every quantile is a separate series per label set. By default only `0.5` and `0.9` are emitted. Override them for all histograms with `RuntimeConfig.metrics.quantiles` (values in `0.0..=1.0`):

```toml
[runtime.metrics]
quantiles = [0.5, 0.9, 0.99]
```

```yaml
runtime:
  metrics:
    quantiles: [0.5, 0.9, 0.99]
```

Quantiles are global; per-metric overrides are not supported by the Prometheus exporter.

## Accessing metrics

### Prometheus text format

**gRPC**: `MetricsService.ExportPrometheus` (`SystemOnly`: the whole node-wide registry, for the node itself; no user token may call it when authentication is on)
**HTTP**: `GET /metrics` (tenant-scoped, see below)

Returns standard Prometheus text exposition format, ready for scraping by Prometheus, Grafana Agent, or any compatible collector.

```bash
# node without authentication: the whole registry
curl http://localhost:8000/metrics

# node with authentication: a bearer token is required and only that token's tenant is returned
curl -H "Authorization: Bearer $PLEXSPACES_TOKEN" http://localhost:8000/metrics
```

#### Scraping with authentication

The registry holds every tenant's series (labelled `tenant_id`) next to node-level series that carry no tenant, so with authentication on `/metrics` is not anonymous: it needs a valid bearer token (a user JWT or an API token, checked like every `/api/*` route, including revocation) and returns only the series whose `tenant_id` label is the token's tenant. Prometheus scrapes it with a long-lived API token (create one as described in the [security guide](security.md)), one scrape job per tenant:

```yaml
scrape_configs:
  - job_name: plexspaces-tenant-a
    metrics_path: /metrics
    authorization:
      type: Bearer
      credentials_file: /etc/prometheus/plexspaces-tenant-a.token
    static_configs:
      - targets: ["node1:8000", "node2:8000"]
```

Node-level series (process CPU and memory, topology, node counters without a tenant) are not part of any tenant's view. There is no platform-operator role, so with authentication on they are not reachable over HTTP; a node with authentication disabled serves everything, through `GetMetrics`, `GET /metrics` and the dashboard alike. The same tenant scoping applies to the dashboard (`GetDashboardMetrics`, `GetMetricsTable`): a `tenant_id` label filter in the request is replaced by the caller's own tenant.

**Namespace visibility.** One rule (`MetricsVisibility`) decides what a caller reads through `MetricsService.GetMetrics`, the dashboard metric views and `GET /metrics`. A caller who may name the empty namespace (an admin, a holder of the `"*"` grant, a delegated peer call) sees all of its tenant's series. A token whose grant lists namespaces sees the tenant's series labelled with one of them **and** the tenant's user series (`RecordMetric`: `plexspaces_user_*`, which carry no `namespace` label; the prefix is reserved for them, so no framework series uses it, and a test guards that). Any other tenant series without a `namespace` label is hidden from such a token, because it may aggregate namespaces it was not granted; a token with no grant sees only the user series. A `namespace` request field or `namespace` label filter outside the grant is `PermissionDenied`, not an empty answer. `GetMetrics` learns whether the auth layer authenticates from the request's own marker (a request without it is `Unauthenticated`).

**`RecordMetric` is tenant-wide.** It is a `Member` call and the series it creates carries the tenant label but no namespace label (the label is reserved), so a token restricted to some namespaces can create or overwrite a user series that every token of the tenant reads back, whatever its grant. Treat user series as tenant-level data.

### Structured query

**gRPC**: `MetricsService.GetMetrics` (users: `SystemOnly`; peer nodes: `internal` calls see every series, `delegated` calls only the forwarded tenant's, all of its namespaces; the forwarding dashboard filters the rows for its own caller)

Returns filtered metrics as structured protobuf `Metric` messages. Supports filtering by name pattern (glob) and label key-value pairs. Tenants read their series through the dashboard RPCs or `GET /metrics`; there is no `GET /api/v1/metrics` route.

### Metric definitions

**gRPC**: `MetricsService.ListMetricDefinitions`

Returns the catalog of the framework's core metric definitions with name, type, help text, labels, and histogram buckets. The catalog covers the actor routing, activation and lifecycle series, the channel series, the gRPC server series, the node and application deploy/undeploy series, the application startup/shutdown/supervisor series and the outbox series. The other `plexspaces_*` series in the tables below (journaling, tuple space, shard groups, process groups and so on) are emitted by their own components and are read through `GetMetrics` or `/metrics`, not described by this call. A test checks that every catalog entry has a unique name and bounded labels, and that the labels the typed recorders emit match their entries.

### Typed recording RPCs

Three typed RPCs map structured requests with namespace dimensions to R.E.D. series. They write the framework's own `plexspaces_*` series, which dashboards and alerts trust, so they are `SystemOnly` with no node access: no tenant and no peer node can call them remotely (the node records these series in process, and a node without authentication leaves every RPC open). They exist for in-process and test use; remote callers record their own series with `RecordMetric`.

| RPC | Records |
|-----|---------|
| `RecordMessageRouting` | Message routing rate, errors, and duration |
| `RecordActorActivation` | Actor activation rate, errors, and duration; `activation_type` is folded into the closed set `lazy`, `eager`, `prewarm`, `virtual` (empty is `unknown`, anything else `other`) |
| `RecordChannelMetrics` | Channel operation rate, errors, and duration |

`MetricsService.RecordMetric` records a counter or gauge of the caller's choosing. It is exported as `plexspaces_user_<name>`; names starting with `plexspaces_` are rejected (they are reserved for the framework), the name and label keys must be snake-case identifiers, at most 4 labels of at most 64 characters are accepted, the label keys `tenant_id`, `namespace` and `node_id` are reserved, and at most 128 distinct user series per tenant and 1024 per node are accepted (`RESOURCE_EXHAUSTED` beyond that). Every user series carries the `tenant_id` label of the caller, so tenants cannot overwrite each other's values, and a metric name keeps the type (counter or gauge) it was first recorded with by the same tenant (`FAILED_PRECONDITION` for the other; another tenant's use of the name does not matter and is never revealed). Refused requests allocate nothing, so forged tenant ids cannot grow the registry.

### In-process access

Any crate that depends on `metrics` (workspace dependency) can emit metrics directly:

```rust
metrics::counter!("plexspaces_actor_messages_routed_total", "tenant_id" => tenant, "namespace" => ns).increment(1);
metrics::histogram!("plexspaces_actor_message_routing_duration_seconds", "tenant_id" => tenant, "namespace" => ns).record(secs);
```

For reading metrics programmatically, take an `Arc<dyn MetricsServiceAccess>` in your constructor (the node injects its one `MetricsServiceImpl`): `export_prometheus_text()` renders the Prometheus text, and readers derive samples from it with the service's visibility rule. Components that give a verified scope its own series take an `Arc<dyn MetricScopeAdmission>` the same way (`NoMetricScopes` where no metrics service runs). The `ServiceLocator` holds neither.

---

## Metric reference

All metrics follow Prometheus naming conventions: `snake_case`, `_total` suffix for counters, `_seconds` suffix for duration histograms. `tenant_id` and `namespace` labels scope a series to its tenant and namespace for multi-tenant isolation. Actor-owned series use the `plexspaces_actor_*` prefix; histograms exist only where a consumer reads them (routing and handler latency).

### Label rules for actor-owned series

Every `plexspaces_actor_*` series is labelled by `tenant_id` and `namespace` plus closed enums (`outcome`, `reason`, `operation`, `action`, `phase`, `kind`) and, for message series, `message_type`. Actor ids, actor types, parent/child/supervisor ids, monitored ids, group names, signal names and error text are never labels (they appear in span and log fields). `message_type` is bounded per scope: the first 64 distinct values seen in a tenant and namespace (across all its actors) keep their own series, later ones are counted under `other`. The `namespace` of routing series (`plexspaces_actor_messages_routed_total`, `plexspaces_actor_registry_tell_total`, `plexspaces_actor_ref_ask_total`, `plexspaces_actor_ask_errors_total`, `plexspaces_actor_tell_reliable_total`, `plexspaces_actor_messages_failed_total`) is the namespace of the *target* actor, never request input; only scopes with a registered actor get their own series (at most 2048), anything else is counted under `tenant_id="__other__"`, `namespace="__other__"` (a tenant or namespace named `__other__` never gets its own series, and one tenant gets at most 64 namespaces, so it cannot crowd the others out). `reason` on error series is the variant name of the error enum or a closed cause listed below. The routing and registry counters resolve their handles once per `(tenant_id, namespace)` scope, so the hot path allocates nothing. Series are created when first used; a counter that is never incremented does not exist, except the routing group, which is created together on a scope's first message.

### Message routing

Follows R.E.D. methodology (Rate, Errors, Duration). Emitted by `ActorRef::tell`/`ask` and the registry.

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_actor_messages_routed_total` | counter | `tenant_id`, `namespace` | Messages routed by `ActorRef::tell` (success + failure) |
| `plexspaces_actor_messages_failed_total` | counter | `tenant_id`, `namespace`, `reason` | Failed routings; `reason` is one of `actor_not_found`, `invalid_actor_id`, `send_failed`, `mailbox_full`, `actor_terminated`, `actor_stopping`, `timeout`, `remote_not_implemented`, `visibility_denied`, `namespace_not_allowed`, `successor_queue_full`, `successor_delivery_failed`, `successor_abandoned`. `actor_stopping` is a draining actor refusing new mail; the registry queues that message for a fresh incarnation of a virtual actor (`plexspaces_actor_deferred_to_successor_total`). `successor_queue_full`: the instance's successor queue was full and the send failed; `successor_delivery_failed`: queued mail could not be delivered to the next incarnation and was dropped; `successor_abandoned`: the actor kept refusing mail, so the queue was dropped (one count per message) |
| `plexspaces_actor_deferred_to_successor_total` | counter | `tenant_id`, `namespace` | Messages a draining virtual actor refused that were queued for its next incarnation instead of failing; the sender returned at once. Same bounded target-actor scope as the routing series |
| `plexspaces_actor_message_routing_duration_seconds` | histogram | `tenant_id`, `namespace` | Routing latency (read by the dashboard) |
| `plexspaces_actor_ref_ask_total` | counter | `tenant_id`, `namespace`, `outcome` (`ok`, `error`) | `ActorRef::ask` calls |
| `plexspaces_actor_ref_ask_errors_total` | counter | `tenant_id`, `namespace`, `reason` | Failed asks, same `reason` set as routing failures |
| `plexspaces_actor_lifecycle_events_dropped_total` | counter | none | Lifecycle events a subscriber missed because its bounded queue (1024) was full |
| `plexspaces_actor_registry_tell_total` | counter | `tenant_id`, `namespace`, `outcome` (`ok`, `error`) | `ActorRegistry::tell` calls, local and remote |
| `plexspaces_actor_tell_reliable_total` | counter | `tenant_id`, `namespace`, `outcome` (`direct`, `outbox`, `failed`) | `tell_reliable` calls by delivery path |
| `plexspaces_actor_ask_errors_total` | counter | `tenant_id`, `namespace`, `reason` (`dispatch`, `channel_closed`, `timeout`) | Failed registry-level local asks |
| `plexspaces_actor_liveness_unowned_total` | counter | `tenant_id`, `namespace` | Entries the liveness sweep was handed that this node does not own (a registry backend ignoring the `node_id` filter); they are skipped, never judged. The scope labels are bounded (own series for the first 2048 scopes and 64 per tenant the sweep meets, else `__other__`), and a page logs one error however many entries it skipped. The sweep reads only its own node's actors, so this stays 0. Other nodes' actors are never probed |
| `plexspaces_actor_remote_state_failures_total` | counter | `reason` (`node_unknown`, `connect`, `rpc`, `timeout`) | A node the stale-monitor GC could not ask for actor states (`GetActorStates`) |
| `plexspaces_actor_pending_asks_inflight` | gauge | none | Node-wide in-flight local asks (no scope: the correlation table is shared) |
| `plexspaces_actor_pending_asks_expired_total` | counter | none | Node-wide asks swept after their timeout |

Buckets: 0.0001, 0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0

The `MetricsService.RecordMessageRouting` RPC records the same three routing series for components outside the actor runtime (in process or on an open node; it is `SystemOnly` with no node access, see [Typed recording RPCs](#typed-recording-rpcs)). Its samples carry `tenant_id` and `namespace` of the request's bounded scope and `reason`, folded into the closed set above or `other`.

### Actor lifecycle

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_actor_spawn_total` | counter | `tenant_id`, `namespace` | Actors registered on this node |
| `plexspaces_actor_active` | gauge | `tenant_id`, `namespace` | Actors with a live sender; moves only on registration and removal of the sender, so failed spawns and passivated virtual actors are not counted |
| `plexspaces_actor_activations_total` | counter | `tenant_id`, `namespace`, `activation_type` (`lazy`, `eager`, `prewarm`, `virtual`, `unknown`, `other`) | Actor activations, written by `MetricsService.RecordActorActivation` |
| `plexspaces_actor_activation_errors_total` | counter | `tenant_id`, `namespace` | Failed activations (same RPC) |
| `plexspaces_actor_activation_duration_seconds` | histogram | `tenant_id`, `namespace`, `activation_type` | Activation duration (same RPC; buckets 0.001 to 5 s) |
| `plexspaces_actor_init_total` | counter | `tenant_id`, `namespace`, `outcome` (`success`, `failure`) | `Actor::init` results |
| `plexspaces_actor_init_errors_total` | counter | `tenant_id`, `namespace`, `reason` | Failed inits by error variant |
| `plexspaces_actor_facets_ready_errors_total` | counter | `tenant_id`, `namespace`, `reason` | `on_facets_ready` failures (non-fatal) |
| `plexspaces_actor_facets_detaching_errors_total` | counter | `tenant_id`, `namespace`, `reason` | `on_facets_detaching` failures (non-fatal) |
| `plexspaces_actor_terminate_total` | counter | `tenant_id`, `namespace`, `reason` (`shutdown`, `linked_exit`, `exit_handler_failed`, `poisoned`, `owner_dropped`) | Terminations; every cause runs the same teardown |
| `plexspaces_actor_drain_dropped_total` | counter | `tenant_id`, `namespace` | Messages still queued in an in-memory mailbox when a graceful stop (passivation, LRU eviction, explicit stop) or an owner-dropped teardown ended its drain, either at the drain deadline (`MESSAGE_DRAIN_TIMEOUT`, 5 s: the queued messages) or because the handler running at that point was cancelled after the further grace period (the queued messages plus the cancelled in-flight message, which an in-memory mailbox cannot redeliver). A durable mailbox keeps such messages for the next incarnation and counts none |
| `plexspaces_actor_terminate_errors_total` | counter | `tenant_id`, `namespace`, `reason` | `Actor::terminate` failures by error variant |
| `plexspaces_actor_state_transitions_total` | counter | `tenant_id`, `namespace`, `from`, `to` | Lifecycle state transitions (closed state names) |
| `plexspaces_actor_exit_handled_total` | counter | `tenant_id`, `namespace`, `action` (`propagate`, `handle`, `error`) | `handle_exit` outcomes of trapping actors |
| `plexspaces_actor_exit_propagated_total` | counter | `tenant_id`, `namespace` | Non-trapping actors terminated by a linked exit |
| `plexspaces_actor_exit_handle_errors_total` | counter | `tenant_id`, `namespace`, `reason` | `handle_exit` failures by error variant |
| `plexspaces_actor_facet_exit_total` / `plexspaces_actor_facet_exit_errors_total` | counter | `tenant_id`, `namespace` | EXIT signals delivered to facets / facet hooks that failed |
| `plexspaces_actor_facet_hook_errors_total` | counter | `tenant_id`, `namespace`, `operation` (`on_init_complete`, `on_terminate_start`, `on_detach`), `reason` | Facet lifecycle hooks that failed (non-fatal) |
| `plexspaces_actor_after_method_errors_total` | counter | `tenant_id`, `namespace`, `phase` (`after_method`, `on_error`) | Facet errors raised after a handler ran (for example a failing journal write); the handler's outcome is unchanged |
| `plexspaces_actor_facet_down_total` / `plexspaces_actor_facet_down_errors_total` | counter | `tenant_id`, `namespace` | DOWN notifications run through the monitoring actor's facets / facet hooks that failed (by count) |
| `plexspaces_actor_parent_child_registered_total` / `..._unregistered_total` | counter | `tenant_id`, `namespace` | Supervision hierarchy links created / removed |

The init, terminate and facet-hook durations are not metrics; they appear in the log lines and spans of the lifecycle.

### Actor message loop

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_actor_messages_received_total` | counter | `tenant_id`, `namespace`, `message_type` | Messages taken from the mailbox |
| `plexspaces_actor_messages_processed_total` | counter | `tenant_id`, `namespace`, `message_type`, `outcome` (`success`, `error`, `rejected`) | Handler results; `rejected` is a message a facet refused |
| `plexspaces_actor_messages_short_circuited_total` | counter | `tenant_id`, `namespace`, `message_type` | Messages a facet answered instead of the handler (also counted as processed) |
| `plexspaces_actor_messages_rejected_total` | counter | `tenant_id`, `namespace`, `facet` (facet type), `code` (`invalid_argument`, `failed_precondition`, `permission_denied`, `resource_exhausted`, `aborted`, `unspecified`) | Messages a facet refused with `InterceptResult::Reject`; the handler never ran. Also counted as `processed_total{outcome="rejected"}`, never as `success` |
| `plexspaces_actor_message_processing_errors_total` | counter | `tenant_id`, `namespace`, `message_type`, `reason` | Handler failures by error variant |
| `plexspaces_actor_facet_intercept_errors_total` | counter | `tenant_id`, `namespace`, `reason` | Facet failures before the handler, including a facet returning an `InterceptResult` its stage cannot use (`not_found`, `configuration_error`, `already_attached`, `invalid_config`, `attachment_failed`, `detachment_failed`, `interception_failed`) |
| `plexspaces_actor_ping_total` | counter | `tenant_id`, `namespace` | Answered `__PING__` control messages |
| `plexspaces_actor_message_processing_duration_seconds` | histogram | `tenant_id`, `namespace` | Handler latency across message types (read by the dashboard) |

Mailbox depth is read from `Mailbox::get_stats`; the channel crate publishes the mailbox series (below).

### Behaviors and process groups

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_actor_workflow_reply_errors_total` | counter | `tenant_id`, `namespace`, `kind` (`run`, `query`), `reason` (`no_sender`, `send_failed`) | Workflow replies that could not be sent |
| `plexspaces_process_groups_created_total` / `_deleted_total` / `_joins_total` / `_leaves_total` / `_publish_total` | counter | `tenant_id`, `namespace` | Process group operations. Group names are never labels; a scope gets its own series, here and in the metrics service, once a group operation in it succeeded for an authenticated tenant (at most 2048 scopes, 64 per tenant); refused or failed requests take no slot, and anything not admitted is counted under `__other__` |
| `plexspaces_process_groups_create_errors_total` / `_join_errors_total` / `_leave_errors_total` / `_publish_errors_total` | counter | `tenant_id`, `namespace`, `reason` (`already_exists`, `group_not_found`, `actor_not_in_group`, `deserialization`) | Failed process group operations |

### Object registry

The `object_registry` module of `plexspaces-actor` counts every `ObjectRegistryImpl` operation (all backends: SQLite, PostgreSQL, DynamoDB).

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_object_registry_operations_total` | counter | `tenant_id`, `namespace`, `operation`, `outcome` | Registry operations. `operation` is one of `register`, `register_unique_alias`, `unregister`, `lookup`, `lookup_by_alias`, `discover`, `count`, `heartbeat`, `heartbeat_failure`, `update_health`, `find_stale`, `list_tenants`, `count_tenants`, `mark_dead_by_node`; `outcome` is one of `ok`, `not_found` (missing object, or an empty `lookup` / `lookup_by_alias`), `conflict` (`register_unique_alias` refused because an active instance holds the alias), `invalid_input` (rejected before reaching storage), `error` (storage or serialization failure). `register_unique_alias` is counted once and does not also count as `register`. |

`tenant_id` and `namespace` come from the caller's request context. Object ids, aliases, node ids and error strings are never labels (they appear in span fields), so cardinality is bounded by tenants and namespaces times the closed `operation` and `outcome` sets. There is no duration histogram because nothing consumes one; repository latency is visible in the `#[instrument]` spans.

**Node death.** A node registration is stale after three heartbeat intervals without a heartbeat. The stale scan runs on its own task of each node, once per heartbeat interval (it does not run inside the heartbeat tick, so a slow scan cannot delay the node's own heartbeat), and the scanning nodes elect one recorder per stale peer (the live node that follows the stale one in the sorted ring of live node ids), so each interval adds exactly one `heartbeat_failure` operation for that peer however many nodes run. The registration is DEAD, and its objects with it, after `max_heartbeat_failures` (default 3) such intervals, i.e. about six heartbeat intervals after the last heartbeat, regardless of the number of nodes. On a graceful shutdown a node unregisters only itself (`mark_dead_by_node` for its own id); the registrations of its peers are left alone.

### Channel operations

The `plexspaces-channel` crate is the **source of truth** for channel metrics. All backends (InMemory, SQLite, NATS, SQS, …) emit via the crate's `observability` helpers. The WASM runtime and SDKs are thin wrappers — they do not duplicate these metrics.

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_channel_backend_operations_total` | counter | `tenant_id`, `namespace`, `backend`, `operation`, `outcome` | Backend operations. `operation` is one of `send`, `receive`, `publish`, `subscribe`, `ack`, `nack`, `expire`; `outcome` is one of `ok`, `error`, `requeued`, `dead_lettered`, `dropped`, `redelivered`. Queue-contract events: `receive`/`ok` = a call claimed messages (calls); `receive`/`redelivered` = claimed messages that had been delivered before (messages); `expire`/`requeued`, `expire`/`dead_lettered`, `expire`/`dropped` = claims whose visibility timeout expired and were released or ran out of retry budget (messages); `nack`/* = explicit nacks (calls). The counter handle of each (`operation`, `outcome`) pair is resolved once per channel, so recording allocates nothing per call. On the SQL providers `expire` events are counted when the (rate-limited) expiry sweep runs, not at the instant the timeout passes. |

Channel names, message ids and error strings are never labels (they appear only in log fields), and the per-channel queue depth and average send latency are reported by `Channel::get_stats()` rather than as metrics.

R.E.D. variants (emitted via `RecordChannelMetrics` RPC):

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_channel_operations_total` | counter | `tenant_id`, `namespace`, `operation`, `backend` | Channel operations |
| `plexspaces_channel_errors_total` | counter | `tenant_id`, `namespace`, `operation`, `backend` | Channel operation errors |
| `plexspaces_channel_operation_duration_seconds` | histogram | `tenant_id`, `namespace`, `operation`, `backend` | Channel operation latency |

The three `Record*` RPCs (`RecordMessageRouting`, `RecordActorActivation`, `RecordChannelMetrics`) take their labels from caller input, so every label is folded into a closed set. They are not callable by tenants or peer nodes when authentication is on (`SystemOnly`, no node access), so these limits matter mostly on a node without authentication. `tenant_id` is the tenant the request carries (on an open node the unverified header or the no-auth tenant). The `(tenant_id, namespace)` pair is bounded like every other scope, and a request never admits a scope: the RPCs only select among scopes that node code admitted through `MetricScopeAdmission::admit_scope` (implemented by `MetricsServiceImpl`; the node has one instance, shared by the gRPC server, the service locator and the actor registry). The admitting points are all trusted: the actor registry when an actor (or a passivated virtual actor index) registers, the application manager when an application registers, the tuple-space service once it opened a space for an authenticated tenant, the application service when a deploy or undeploy succeeded, and the process group service when a group operation succeeded. Components without a metrics service pass `NoMetricScopes` and admit nothing. A request that fails authentication, a failed deploy and a metrics RPC never admit. Where the tenant comes from the request (tuple spaces, application deploys) the per-tenant cap of 64 and the global cap of 2048 bound what one verified tenant can take. On a node with authentication disabled the tenant header is not verified by anything, so that bound is the only protection there. A caller flooding distinct tenants or namespaces through the `Record*` RPCs or unauthenticated requests can neither use up the 2048 slots nor push real tenants out of them. A tenant gets its own series for at most 64 namespaces (2048 per node); any other scope is counted under `tenant_id="__other__"`, `namespace="__other__"`, and a tenant or namespace literally named `__other__` is never given its own series. `operation` is one of `send`, `receive`, `publish`, `subscribe`, `ack`, `nack`, `expire` and `backend` one of `in_memory`, `redis`, `kafka`, `sqlite`, `nats`, `udp`, `sqs`, `process_group`, `postgres`, `custom`; anything else is counted as `other`. `activation_type` is one of `lazy`, `eager`, `prewarm`, `virtual` (`unknown` when empty, `other` otherwise) and the routing failure `reason` one of the closed routing reasons (`unknown`, `other`). Delivery counts and free-text reasons are not labels.

**WASM host-call boundary** — the WASM runtime emits one thin counter, `plexspaces_wasm_channel_operations_total{tenant_id,namespace,operation,outcome}`, solely to count host–guest boundary crossings (`operation` is one of `send`, `receive`, `publish`, `subscribe`, `unsubscribe`, `ack`, `nack`; `outcome` is one of `success`, `empty`, `error`, `unsupported`, where `unsupported` counts refused `ack`/`nack`/`subscribe`/`unsubscribe` calls; the guest-chosen channel name is never a label). Counter handles are resolved once per actor. Latency is measured by `plexspaces_channel_operation_duration_seconds` above; there is no separate boundary histogram because nothing consumes one. These are supplementary to the crate metrics above; they are not a replacement and do not duplicate business logic counters.

### Mailbox

| Metric | Type | Labels | Meaning |
|--------|------|--------|---------|
| `plexspaces_mailbox_enqueue_total` | counter | `tenant_id`, `namespace`, `backend`, `outcome` | Data-message enqueue results. `outcome` is one of `accepted`, `accepted_evicted_oldest`, `dropped_newest`, `rejected_full`, `rejected_closed` (the actor is draining for a graceful stop and handed the message back), `duplicate`, `stale_overwrite`, `consumer_gone`. |
| `plexspaces_mailbox_delivery_total` | counter | `tenant_id`, `namespace`, `backend`, `outcome` | What happened to messages on the way to and back from the actor. `outcome` is one of `delivered`, `redelivered` (after a nack, claim expiry or restart), `skipped_in_flight` (duplicate copy of a message still held), `skipped_completed` (redelivery of a completed idempotency key, acked and not run), `acked`, `nacked` (returned to the channel, or released on an in-memory mailbox or for a control message that has no channel claim), `ack_failed`, `nack_failed`. Requeues and dead letters are counted by `plexspaces_channel_backend_operations_total` (`outcome` `requeued` / `dead_lettered`). |
| `plexspaces_mailbox_ctrl_enqueued_total` | counter | `tenant_id`, `namespace`, `backend` | Control messages accepted. |
| `plexspaces_mailbox_ctrl_dequeued_total` | counter | `tenant_id`, `namespace`, `backend`, `message_type` | Control messages delivered; `message_type` is `__DOWN__`, `__EXIT__`, `__PING__`, `__PONG__` or `other`. |
| `plexspaces_mailbox_persist_failed_total` | counter | `tenant_id`, `namespace`, `backend` | Staged messages a durable writer dropped: it retried the channel `send` 8 times with backoff and still failed, or the channel was closed (after which `enqueue` also starts failing). |

### Outbox

Every `ConcurrencyLimiter` and `OutboxRelay` is built for the tenant scope of a `RequestContext`, resolves its metric handles once at construction and labels every series with that scope. Labels are bounded by the number of scopes that create an outbox component. Components of one scope share their series: counters add up; gauges are last-writer-wins (the partitions of a `PartitionedOutboxRelay` share them; use `status()` for per-partition values).

| Metric | Type | Labels | Meaning |
|--------|------|--------|---------|
| `plexspaces_outbox_limiter_success_total` | counter | `tenant_id`, `namespace` | Permits completed successfully (additive increase). |
| `plexspaces_outbox_limiter_rejection_total` | counter | `tenant_id`, `namespace` | `RESOURCE_EXHAUSTED` rejections (multiplicative decrease). |
| `plexspaces_outbox_limiter_acquire_rejected_total` | counter | `tenant_id`, `namespace` | Permit acquisitions refused at capacity. |
| `plexspaces_outbox_limiter_current_limit` | gauge | `tenant_id`, `namespace` | Current AIMD concurrency limit. |
| `plexspaces_outbox_limiter_in_flight` | gauge | `tenant_id`, `namespace` | Permits currently held. |
| `plexspaces_outbox_relay_delivered_total` | counter | `tenant_id`, `namespace` | Messages delivered and acknowledged. |
| `plexspaces_outbox_relay_errors_total` | counter | `tenant_id`, `namespace` | Non-congestion delivery failures. |
| `plexspaces_outbox_relay_backpressure_total` | counter | `tenant_id`, `namespace` | `RESOURCE_EXHAUSTED` responses from targets. |
| `plexspaces_outbox_relay_retries_total` | counter | `tenant_id`, `namespace` | Messages requeued with backoff. |
| `plexspaces_outbox_relay_dead_lettered_total` | counter | `tenant_id`, `namespace` | Messages dead-lettered after the retry budget. |
| `plexspaces_outbox_relay_lease_abandoned_total` | counter | `tenant_id`, `namespace` | Claimed messages left undelivered because the batch outlived half the channel's visibility timeout; the channel redelivers them when their claims expire. |
| `plexspaces_outbox_relay_pending` | gauge | `tenant_id`, `namespace` | Size of the last batch read from the channel. |
| `plexspaces_outbox_enqueued_total` | counter | `tenant_id`, `namespace` | Messages stored by the node outbox service (`OutboxService::enqueue`). |
| `plexspaces_outbox_expedited_total` | counter | none | Deferred messages made due because their destination was seen reachable (WebSocket connect or SWIM probe). |

### Background tasks

Emitted by the task service (`crates/elastic-pool/src/tasks`). Queue names are operator-configured and are not labels.

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_task_submitted_total` | counter | `tenant_id`, `namespace` | Tasks accepted by `submit` (an idempotent resubmit is not counted). |
| `plexspaces_task_completed_total` | counter | `tenant_id`, `namespace`, `outcome` (`succeeded`, `failed`, `cancelled`) | Tasks that reached a terminal status. |
| `plexspaces_task_retries_total` | counter | `tenant_id`, `namespace` | Failed attempts requeued with backoff. |

### WASM outbox host calls

The WASM runtime emits a thin set of series for the guest-facing `outbox` host functions (`crates/wasm-runtime/src/outbox_host.rs`). Each series carries only the actor scope's `tenant_id` and `namespace` (never an actor, target or guest-chosen value); the counter handles, the AIMD limiter and the `outbox_status` counts are shared by all actors of the scope (`crates/wasm-runtime/src/outbox_scopes.rs`, a bounded registry owned by `WasmRuntime`), so a guest only ever sees its own scope's traffic. The limiter's own state is on the `plexspaces_outbox_*` series above.

| Metric | Type | Labels | Meaning |
|--------|------|--------|---------|
| `plexspaces_wasm_outbox_dispatch_total` | counter | `tenant_id`, `namespace` | Guest `outbox_dispatch` calls. |
| `plexspaces_wasm_outbox_dispatch_success_total` | counter | `tenant_id`, `namespace` | Messages accepted by dispatch (incremented by the accepted count). |
| `plexspaces_wasm_outbox_limiter_wait_total` | counter | `tenant_id`, `namespace` | Dispatch attempts that waited because the AIMD limiter had no free permit. |
| `plexspaces_wasm_outbox_backpressure_total` | counter | `tenant_id`, `namespace` | `RESOURCE_EXHAUSTED` responses seen by dispatch. |
| `plexspaces_wasm_outbox_status_total` | counter | `tenant_id`, `namespace` | Guest `outbox_status` calls. |

### Journaling and durability facets

All series use the `plexspaces_journaling_` prefix and carry only `tenant_id` and `namespace` (taken from the facet's attach config) plus the closed enum labels listed; no actor, monitored actor or count-valued labels. Handles are resolved once per attach. Durations are the only histograms (consumed for append, replay and checkpoint latency).

| Metric | Type | Labels | Meaning |
|--------|------|--------|---------|
| `plexspaces_journaling_entries_appended_total` | counter | `tenant_id`, `namespace` | Journal entries written by the durability facet (messages, `ctx.run` steps, promises). |
| `plexspaces_journaling_append_duration_seconds` | histogram | `tenant_id`, `namespace`, `phase` (`message_received`, `message_processed`) | Time to append a journal write. |
| `plexspaces_journaling_replays_total` | counter | `tenant_id`, `namespace`, `outcome` (`success`, `error`) | Journal replays on activation. |
| `plexspaces_journaling_replay_duration_seconds` | histogram | `tenant_id`, `namespace` | Replay time. |
| `plexspaces_journaling_checkpoints_created_total` | counter | `tenant_id`, `namespace`, `trigger` (`interval`, `stop`, `exit`) | Checkpoints actually written. |
| `plexspaces_journaling_checkpoint_duration_seconds` | histogram | `tenant_id`, `namespace`, `trigger` | Checkpoint write time. |
| `plexspaces_journaling_checkpoint_errors_total` | counter | `tenant_id`, `namespace`, `trigger` | Failed checkpoint attempts. |
| `plexspaces_journaling_storage_duration_seconds` | histogram | `backend` (`dynamodb`), `operation` (`append`, `replay`, `checkpoint`), `outcome` | DynamoDB journal storage latency (the storage trait has no request context, so no tenant labels). |
| `plexspaces_journaling_timer_exit_cancelled_total` | counter | `tenant_id`, `namespace` | Timers cancelled because the actor received an EXIT (incremented by the timer count). |
| `plexspaces_journaling_timer_down_total` | counter | `tenant_id`, `namespace` | DOWN notifications seen by the timer facet. |
| `plexspaces_journaling_reminders_total` | counter | `tenant_id`, `namespace`, `outcome` (`delivered`, `failed`, `claim_lost`, `retired`) | Outcomes of the node-level reminder dispatcher, per tenant and namespace of the reminder. `delivered`: sent and advanced or retired. `failed`: the claim, the activation or the send failed or timed out (5 s each); the lease keeps the reminder and it is retried when the lease expires, after an exponentially growing delay (30 s doubling to 1 h). `claim_lost`: another dispatcher claimed or rescheduled it first. `retired`: the reminder was deleted because it can never be delivered (its actor id is not canonical) or because it failed 10 consecutive delivery attempts (the last of those is also counted as `failed`). |
| `plexspaces_journaling_virtual_actor_exit_total` | counter | `tenant_id`, `namespace` | EXIT signals seen by the virtual-actor facet. |
| `plexspaces_journaling_virtual_actor_down_total` | counter | `tenant_id`, `namespace` | DOWN notifications seen by the virtual-actor facet. |
| `plexspaces_journaling_schema_validation_rejections_total` / `_warnings_total` | counter | `tenant_id`, `namespace` | Messages rejected or flagged by schema validation. |
| `plexspaces_journaling_execution_trace_exported_total` | counter | `tenant_id`, `namespace`, `outcome` (`completed`, `error`, `killed`) | Execution traces exported. |

### gRPC server

Emitted by a middleware on the node's final router (`node/grpc_metrics_layer.rs`) for every gRPC request (HTTP routes are not counted). The same call lifecycle ends the OpenTelemetry server span of `runtime.grpc.tracing` (one body wrapper serves both). A call ends with its response body: the `grpc-status` of a trailers-only response (an error) is read from the headers, any other from the trailers, and a call dropped before its trailers is counted as `grpc_code` 1 (cancelled), so a long stream is active for its whole life. `grpc_code` is the numeric gRPC status. Labels are extracted from the method path (e.g. `/plexspaces.actor.v1.ActorService/SpawnActor` yields `grpc_service=ActorService`, `grpc_method=SpawnActor`); only the methods of the node's policy table get labels (a request path is the client's choice, so a made-up path is labelled `unknown` and cannot use up the label set).

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `grpc_server_started_total` | counter | `grpc_service`, `grpc_method` | Requests started |
| `grpc_server_handled_total` | counter | `grpc_service`, `grpc_method`, `grpc_code` | Requests completed |
| `grpc_server_handling_seconds` | histogram | `grpc_service`, `grpc_method` | Request handling latency |
| `grpc_server_active_requests` | gauge | `grpc_service`, `grpc_method` | In-flight requests |
| `grpc_server_msg_received_total` | counter | `grpc_service`, `grpc_method` | Messages read from the request stream of a client-streaming or bidirectional method |
| `grpc_server_msg_sent_total` | counter | `grpc_service`, `grpc_method` | Messages written to the response stream of a server-streaming or bidirectional method |
| `plexspaces_http_connection_limit_reached_total` | counter | none | Times a listener (main port or blob REST port) stopped accepting because `runtime.grpc.max_connections` connections were open; clients wait in the kernel backlog until one closes |
| `grpc_server_rate_limited_total` | counter | none | Calls refused with `RESOURCE_EXHAUSTED` by `runtime.grpc.rate_limit` (no tenant label: tenants are unbounded). Emitted inside the authentication layer, so these calls are also counted in `grpc_server_handled_total` with `grpc_code` 8 |

**Stream message counters.** `grpc_server_msg_received_total` and `grpc_server_msg_sent_total` count completed gRPC messages, found by an incremental scanner of the 5-byte message prefix (flag, big-endian length), so a message split across body chunks or several messages in one chunk each count once, and a gRPC-Web trailer frame is not a message. Only the methods the node lists as streaming (`STREAMING_METHODS` in `grpc_auth.rs`, test-checked against the protos; it also decides which responses are cut off at token expiry) are scanned, so a unary call and a made-up path pay nothing and count nothing. Binary gRPC-Web is counted like gRPC; text gRPC-Web (base64) is not counted. Rejected: counting the handler's stream items (not visible from a middleware, and gRPC-Web would differ). The count is of messages that crossed the wire, so a message of a stream the client cancels half way counts only if it completed.

Buckets: 0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 10.0

### Authentication and authorization

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_grpc_auth_rejections_total` | counter | `reason` (`auth_unavailable`, `unauthenticated`, `header_too_large`, `method_unlisted`, `user_class_denied`, `node_call_kind_invalid`, `node_method_denied`, `node_tenant_invalid`, `scope_name_invalid`, `namespace_denied`) | gRPC requests refused by the authentication layer before reaching a handler. The label set is closed; `namespace_denied` counts requests whose `x-namespace` header names a namespace outside the caller's grant |
| `plexspaces_http_namespace_denials_total` | counter | none | HTTP requests refused with 403 because the `x-namespace` header or the namespace in an actor route path is outside the caller's namespace grant |
| `plexspaces_auth_grants_changed_total` | counter | none | Successful `SetUserGrants` calls (one per call, after the grants are stored and uncovered API tokens are revoked) |
| `plexspaces_auth_failures_counted_total` | counter | `surface` (`http`, `grpc`, `ws`) | Failed authentications counted toward the per-address limit: bad-signature, bad-format or revoked tokens and failed OIDC callbacks. Expired tokens, requests without a credential and failures of the session cookie are not counted; see [Failed-auth limiter](security.md#failed-auth-limiter) |
| `plexspaces_auth_rate_limited_total` | counter | `surface` | Requests refused (429 / `ResourceExhausted`) because the client address used up its failures. No address label |
| `plexspaces_auth_limiter_keys` | gauge | none | Networks the limiter tracks (IPv4 addresses, IPv6 /64 and /48 networks; at most 10,000); updated on a failure and when an ended window is dropped |
| `plexspaces_auth_limiter_unkeyed_requests_total` | counter | `reason` (`no_peer`, `proxy_without_client`) | Requests passed without counting or blocking because no client address could be keyed: no peer address, or a trusted proxy that named no client |
| `plexspaces_auth_limiter_evictions_total` | counter | none | Addresses dropped, least recently used first, to stay within the cap; a steady rate means an address flood |
| `plexspaces_auth_limiter_poisoned_total` | counter | none | Requests admitted unchecked because the limiter's lock was poisoned (it fails open) |
| `plexspaces_auth_token_rejections_total` | counter | none | HTTP gateway requests whose bearer token or session cookie failed JWT validation (401), or whose credential exceeded the size bound |
| `plexspaces_auth_revocation_unavailable_total` | counter | `cause` (`no_repository`, `lookup_failed`) | API tokens (with a `jti`) refused with 503 because their revocation status could not be proved: no revocation repository, or the lookup failed. The check fails closed |
| `plexspaces_auth_logins_total` | counter | `status` (`success`, `created`, `existing`, `oidc_success`, `oidc_failed`) | `created` / `existing`: `GetOrCreateByEmail` calls that created or found a user; `oidc_success` / `oidc_failed`: OIDC callbacks that completed or failed |
| `plexspaces_swim_gossiped_thin_refused_total` | counter | none | Gossip entries about a thin node id that were ignored (thin ids are never gossiped); a steady rate means a peer is sending them |
| `plexspaces_swim_peer_identity_rejected_total` | counter | none | Ping responses whose node id claim was refused: a thin id, this node's id, a different id than the one probed, or an id already known at another address. The probed identity and address are kept |
| `plexspaces_ws_sessions_closed_total` (reasons incl. `stale`, `replaced`), `plexspaces_ws_revocation_recheck_errors_total`, `plexspaces_ws_thin_node_registry_timeouts_total`, `plexspaces_ws_upgrades_refused_total` | counter | see [Node and delivery](#node-and-delivery) | WebSocket session cutoff at token expiry or revocation; see [WebSocket](websocket.md#session-cutoff) |

Rejections by the per-service namespace checks inside `ActorService` and the process-group service surface as a `PermissionDenied` response, not in the series above. See [Security: Namespace authorization](security.md#namespace-authorization).

### Node and delivery

The `node_id` label is always the id of the node that emits the series (one value per process, never a peer id taken from a request). It is bounded by the cluster size, but with ephemeral node ids (for example pod names) the number of series over time grows with node restarts; give nodes stable ids, or drop the label at scrape time (`metric_relabel_configs`) when the scraper already adds `instance`.

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_node_messages_routed_total` | counter | `node_id` | Messages routed on this node |
| `plexspaces_node_local_deliveries_total` | counter | `node_id` | Successful local deliveries |
| `plexspaces_node_remote_deliveries_total` | counter | `node_id` | Successful remote deliveries |
| `plexspaces_node_failed_deliveries_total` | counter | `node_id` | Failed deliveries |
| `plexspaces_node_health_requests_total` | counter | none | Health check requests |
| `plexspaces_node_readiness_checks_total` | counter | `source` (`probe`, `background`) | Readiness evaluations. `source="probe"`: one per external probe (`grpc.health.v1` `Check` of the whole node, `SystemService` `ReadinessProbe`, `GetHealth` and `GetDetailedHealth`). `source="background"`: one per run of the health evaluator, which re-runs the readiness checkers every `monitoring_interval` (5 s by default, clamped to 1-60 s, +-10% jitter). Publishing a status change, internal calls (`is_ready`) and a probe that refreshes stale dependency results do not count, so the two series show probe pressure and evaluator cadence separately |
| `plexspaces_node_liveness_checks_total` | counter | `source` (`probe`, `background`) | Liveness evaluations, counted like the readiness series (`LivenessProbe` counts here with `source="probe"`; a whole-node `Check` counts one liveness and one readiness evaluation, a `Check` of the service name `liveness` or `readiness` one of that kind, and `startup` none; each evaluator run counts one of each with `source="background"`) |
| `plexspaces_node_application_info_requests_total` | counter | `tenant_id`, `namespace` | `GetApplicationInfo` lookups of a deployed application. The application name is caller input and never a label; the namespace is the bounded scope of the application (own series once registered, at most 2048 and 64 per tenant, else `__other__`). A listing reads every application's info under one lock and does not count here |
| `plexspaces_node_application_list_requests_total` | counter | `tenant_id`, `namespace` | `ListApplications` calls, under the bounded scope of the request (a scope nobody established counts under `__other__`) |
| `plexspaces_node_connect_attempts_total` / `_connect_success_total` / `_connect_failures_total` | counter | `node_id`; failures also `reason` (`node_id_not_in_registry`, `registration_failed`, `probe_timeout`, `probe_failed`, `transport_unavailable`) | `ConnectNodes` entries. A seed address counts as a success once its ping was answered within the request timeout; the failure reasons mirror the texts in the response's `failed` map |
| `plexspaces_node_stale_heartbeat_failures_total` | counter | `outcome` (`recorded`, `already_recorded`) | Missed-heartbeat records made by the stale-node scan; `already_recorded` counts elected recorders that found the interval already counted (election rings disagreed) |
| `plexspaces_node_shutdown_requests_total` | counter | none | `SystemService.Shutdown` calls (accepted or not a first call). The series has no labels: the shutdown sequence is the same for every call |
| `plexspaces_node_shutdown_stage_duration_seconds` | histogram | `stage` (`prepare`, `quiesce`, `drain`, `applications`, `teardown`) | Time each stage of a graceful node shutdown took; see [Shutdown time budget](detailed-design.md#shutdown-time-budget) |
| `plexspaces_node_shutdown_stage_timeouts_total` | counter | `stage` (as above) | Shutdowns in which the stage ran out of time: it was cut off by its deadline, the drain reached its cap with requests still in flight, or an application used its limit or was not reached before the grace period ended. A stage that merely finished at its deadline is not counted |
| `plexspaces_node_shutdown_total` | counter | `result` (`completed`, `forced`) | Node shutdowns: `completed` ran every stage (an application may still have failed to stop), `forced` was ended by `global_timeout_seconds` (in `prepare`, `quiesce` or `teardown`, or with a zero bound) with the later stages skipped. A hung application is cut off 2 s before the bound (the teardown reserve) and still counts as `completed`, with `plexspaces_node_shutdown_stage_timeouts_total{stage="applications"}` incremented |
| `plexspaces_ws_sessions_closed_total` | counter | `reason` (`client`, `expired`, `revoked`, `stale`, `replaced`, `error`) | Registered WebSocket (`/ws`) sessions that ended: `client` closed (or the stream ended), `expired` hit the token's `exp`, `revoked` was found revoked by the 60 s recheck, `stale` had no heartbeat in time, `replaced` was taken over by the same user's new connection, `error` the socket failed. Handshakes that never registered are not counted. See [security](security.md) |
| `plexspaces_ws_revocation_recheck_errors_total` | counter | none | Revocation rechecks of WebSocket sessions that failed (lookup error) or could not run (no revocation list); the session stays open each time |
| `plexspaces_ws_thin_nodes_active` | gauge | none | Thin-node sessions currently registered in the `WsRegistry` (set when a session opens or closes; the stale scan only signals a session to end) |
| `plexspaces_actor_quota_refusals_total` | counter | `tenant_id` (bounded by the authenticated tenants) | Spawns and shard-group creations refused because the tenant's actor cap (`node.actor_quota`) was reached; see [security](security.md#actor-quota) |
| `plexspaces_ws_thin_node_registry_timeouts_total` | counter | `operation` (`register`, `unregister`, `end`) | Calls of a thin session to the node registry that ran out of time (10 s for register and unregister, 25 s for the end of the membership task) |
| `plexspaces_ws_stale_sessions_reaped_total` | counter | none | Sessions the stale-session scan signalled to end because no heartbeat arrived within the timeout; counted once per session (a session already signalled is skipped until it leaves) |
| `plexspaces_ws_upgrades_refused_total` | counter | `reason` (`tenant_cap`, `global_cap`, `origin`) | `/ws` upgrades refused over `max_thin_sessions_per_tenant` (HTTP 429) or `max_thin_sessions` (HTTP 503), upgrades from a foreign browser `Origin` (HTTP 403, see [security](security.md#browser-access-cors)), and registrations refused after the handshake with `WsError` code 8 because the session replaced nothing and did not fit; a same-user replace at a cap is not counted; see [security](security.md#thin-node-registration) |
| `plexspaces_ws_thin_node_registered_total` / `_thin_node_registration_errors_total` | counter | none | Thin-node registrations in the `NodeRegistry` that succeeded or failed |
| `plexspaces_ws_thin_node_unregistered_total` / `_thin_node_unregistration_errors_total` | counter | none | Thin-node removals from the `NodeRegistry` at disconnect that succeeded or failed |
| `plexspaces_node_wasm_apps_loader_apps_total` | counter | `tenant_id`, `namespace`, `outcome` | One count per application found in the WASM apps directory at each run of the loader. `outcome` is one of `started`, `skipped_running`, `start_failed`, `rolled_back`, `rollback_failed`, `not_attempted`, `register_failed`; the scope is bounded like the deploy counters (an application that failed to register is counted under `__other__`) |
| `plexspaces_node_application_deploy_attempts_total` / `_deploy_success_total` / `_undeploy_attempts_total` / `_undeploy_success_total` | counter | `tenant_id`, `namespace` | Application deployments and undeployments. Application names and ids are never labels; the namespace is the bounded scope (own series once a deployment succeeded for an authenticated tenant, at most 2048 and 64 per tenant, else `__other__`; attempts only look the scope up) |

**In-flight requests.** There is no series for the count of requests being handled: it is the `total_queue_depth` of the readiness status (and the `Queue depth N exceeds threshold M` reason when it passes `queue_depth_threshold`), fed by the node's server layer; see [Detailed Design: In-flight requests and the drain](detailed-design.md#in-flight-requests-and-the-drain).

**Health evaluation (design decisions).** Probes read a shared cache of the readiness checkers' results instead of running the checkers per call: `Check` is unauthenticated and used to drive live dependency I/O on every request. The cache is read through: a probe accepts results younger than twice the evaluation interval and otherwise re-runs the checkers itself (one run for any number of concurrent probes), so correctness never depends on the background evaluator being alive. The run happens in a task the reporter owns and every caller awaits its shared result, so a probe whose client went away does not discard the run: the cache is still filled and the statuses are still published (the task is aborted when the reporter is dropped). Each checker runs concurrently in its own task, so a panicking one shows up as an unhealthy dependency, and the 5 s timeout is enforced inside the checker wrapper (the node's circuit breaker, so a hung dependency counts as a failure and opens its circuit) with the evaluator's own cut-off 1 s later for checkers that are not wrapped. The node registers every readiness checker before it starts the evaluator; registering one later clears the cache and publishes `NOT_SERVING` until the next refresh has seen it, without waking the evaluator and without waiting for a run in flight. Once shutdown began nothing publishes `SERVING` again, even if startup completes or a refresh finishes afterwards. The `source` label is a closed set (`probe`, `background`). Effect on circuit breakers wrapped around a checker (default: 5 consecutive failures to open, 60 s before a trial): the checker is called once per evaluator run instead of once per probe, so a breaker opens after about 20 s of continuous failure (the fifth failing run) and readiness lags a dependency failure by up to one evaluation interval (about 5 s). The node runs the evaluator as a task of its own from `Node::start` until after the final `NOT_SERVING` is published at shutdown, so the cache stays fresh while requests drain. `get_detailed_health` counts one readiness probe; `startup_probe` and `get_node_readiness` count nothing. `Health/Watch` only follows the published statuses and counts nothing (neither `probe` nor `background`). See [security](security.md) for `Health/Watch`.

### Shard groups

Emitted by the shard-group service through `plexspaces_actor::monitoring`.

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_actor_shard_groups_created_total` | counter | `node_id`, `tenant_id`, `namespace` | Shard groups created |
| `plexspaces_actor_shard_messages_sent_total` | counter | `node_id`, `tenant_id`, `namespace` | Messages sent to shard actors |
| `plexspaces_actor_shard_messages_received_total` | counter | `node_id`, `tenant_id`, `namespace` | Messages received from shards |
| `plexspaces_actor_shard_operations_total` | counter | `node_id`, `tenant_id`, `namespace` | Shard collective operations |
| `plexspaces_actor_shard_operations_failed_total` | counter | `node_id`, `tenant_id`, `namespace` | Failed shard operations |

### Supervision

All supervisor series carry `tenant_id` and `namespace` of the child (restart and shutdown series use the child's scope); neither the supervisor id nor the child id is a label.

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_supervisor_child_started_total` | counter | `tenant_id`, `namespace` | Child starts |
| `plexspaces_supervisor_child_restarted_total` | counter | `tenant_id`, `namespace` | Child restarts |
| `plexspaces_supervisor_child_shutdown_total` | counter | `tenant_id`, `namespace` | Child shutdowns |
| `plexspaces_supervisor_child_shutdown_errors_total` | counter | `tenant_id`, `namespace` | Child shutdowns that returned an error |
| `plexspaces_supervisor_facets_attached_total` / `plexspaces_supervisor_facet_attach_errors_total` | counter | `tenant_id`, `namespace` | Facets from a child spec attached (first start and every restart) / failing to attach |
| `plexspaces_supervisor_events_dropped_total` | counter | `tenant_id`, `namespace`, `event_type` | Supervisor events dropped because the subscriber channel was full; `event_type` is the proto `SupervisorEventType` name (closed set) |
| `plexspaces_supervisor_retire_timeouts_total` | counter | `tenant_id`, `namespace` | Old instances whose teardown exceeded the retire timeout during a restart |
| `plexspaces_supervisor_restart_turn_seconds` | histogram | `tenant_id`, `namespace` | Time one failure held the supervisor's restart turn (a group restart stops its old generation within one 15 s deadline) |

`SupervisorStats.failure_patterns` is keyed by exit-reason kind (`EXIT_REASON_ERROR`, `EXIT_REASON_KILLED`, ...), a closed set; the failure text is carried by the `CHILD_FAILED` supervisor event and the logs.

### Application lifecycle

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_application_startup_total` | counter | `tenant_id`, `namespace` | Startup attempts |
| `plexspaces_application_startup_duration_seconds` | histogram | `tenant_id`, `namespace` | Startup latency |
| `plexspaces_application_startup_success_total` | counter | `tenant_id`, `namespace` | Successful startups |
| `plexspaces_application_startup_errors_total` | counter | `tenant_id`, `namespace` | Failed startups |
| `plexspaces_application_shutdown_total` | counter | `tenant_id`, `namespace` | Shutdown attempts |
| `plexspaces_application_shutdown_duration_seconds` | histogram | `tenant_id`, `namespace` | Shutdown latency |
| `plexspaces_application_shutdown_success_total` | counter | `tenant_id`, `namespace` | Successful shutdowns |
| `plexspaces_application_shutdown_errors_total` | counter | `tenant_id`, `namespace`, `error_type` | Failed shutdowns |
| `plexspaces_application_supervisor_tree_init_total` | counter | `tenant_id`, `namespace` | Supervisor tree initialization attempts (applications with a supervisor spec) |
| `plexspaces_application_supervisor_tree_init_duration_seconds` | histogram | `tenant_id`, `namespace` | Supervisor tree initialization latency |
| `plexspaces_application_supervisor_tree_init_success_total` | counter | `tenant_id`, `namespace` | Successful supervisor tree initializations |
| `plexspaces_application_supervisor_tree_init_errors_total` | counter | `tenant_id`, `namespace`, `error_type` | Failed supervisor tree initializations |
| `plexspaces_application_supervisor_shutdown_total` | counter | `tenant_id`, `namespace` | Root supervisor shutdown attempts |
| `plexspaces_application_supervisor_shutdown_duration_seconds` | histogram | `tenant_id`, `namespace` | Root supervisor shutdown latency |
| `plexspaces_application_supervisor_shutdown_errors_total` | counter | `tenant_id`, `namespace`, `error_type` | Failed root supervisor shutdowns |
| `plexspaces_application_cascaded_restarts_total` | counter | `tenant_id`, `namespace` | Dependents stopped and restarted because an application they depend on lost its supervision tree (their own restart budget is not charged) |

Buckets: 0.1, 0.5, 1.0, 5.0, 10.0, 30.0, 60.0

The application manager emits every series above, including the supervisor-tree ones: an application only reports its supervisor-tree outcomes (`LifecycleReport`) and the manager publishes them once under the scope labels below. Applications never emit metrics with their own `application` label.

An application's name is its namespace, and the deploy request chooses it, so it is not used as a label directly. The application manager admits the `(tenant_id, namespace)` of an application when it registers successfully (at most 2048 scopes, 64 per tenant, never evicted); every other application reports under `tenant_id="__other__", namespace="__other__"`.

Per-application gauges (`tenant_id`, `namespace`): `plexspaces_application_tracked_actors`, `plexspaces_application_tracked_supervisors`, `plexspaces_application_message_count_snapshot`, `plexspaces_application_error_count_snapshot`, `plexspaces_application_uptime_seconds_snapshot`. For an admitted application the gauge is that application's value. The `__other__` series is the sum over all applications folded into it (each application adds its change since its last report and removes its share when unregistered), so its uptime is a sum of uptimes, not an uptime. Admitted applications' gauges drop to 0 on unregister rather than disappearing. Applications are named per tenant, so two tenants deploying the same name get separate series (`tenant_id` differs) and each application's last published value is tracked per `(tenant, name)`: unregistering one never retracts the other's contribution.

### Workflow runner

Emitted by the node's workflow runner (present when the node opened workflow storage at start; see
[Workflow runner](installation.md#workflow-runner)).

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_workflow_runs_active` | gauge | `tenant_id`, `namespace` | Workflow runs live on this node |
| `plexspaces_workflow_runs_total` | counter | `tenant_id`, `namespace`, `outcome` | Runs that ended; `outcome` is `completed`, `failed`, `cancelled`, `ownership_lost` (another node owns the execution now, or someone else finished it) or `aborted` (the node stopped and aborted the run; a run that PANICS is `failed`, not `aborted`) |
| `plexspaces_workflow_recovery_scans_total` | counter | `result` | Stale scans; `result` is `ok`, `error` (a storage error, the next scan is delayed with a backoff) or `no_capacity` (no free resume capacity, nothing was read) |
| `plexspaces_workflow_claims_total` | counter | `result` | Attempts to take over a stale execution; `result` is `won`, `lost` (another node was first, expected), `error` or `exhausted` (the execution had been taken over `max_resume_attempts` times and this node failed it instead of resuming it) |
| `plexspaces_workflow_executions_exhausted_total` | counter | `tenant_id`, `namespace` | Executions failed because they were taken over too often (poison executions); alert on a rise: each one is a workflow that never completes. The execution id is not a label; the `error` of the failed execution carries the reason |

`tenant_id` and `namespace` are bounded like the application series above (the runner admits a
scope when an execution of it starts or is claimed: at most 2048 scopes, 64 per tenant, the rest
under `__other__`); the execution id is never a label. `outcome` of a run that returned normally
costs one read of its execution to tell COMPLETED from FAILED; if that read fails the run counts as
`completed`. Aborts at node shutdown count as `aborted`, not as failures. `run_started` is
called while the runner holds its state lock, so a metrics sink must be cheap and must not call
back into the runner.

### Facet system

| Metric | Type | Labels | Description |
|--------|------|--------|-------------|
| `plexspaces_facet_attach_total` | counter | `facet_type`, `outcome` | Attach attempts by outcome (`ok`, `already_attached`, `failed`) |
| `plexspaces_facet_active_total` | gauge | `facet_type` | Currently active facets |
| `plexspaces_facet_detach_total` | counter | `facet_type`, `outcome` | Detach attempts by outcome (`ok`, `not_found`, `failed`) |
| `plexspaces_facet_intercept_total` | counter | `phase` (`before`, `after`, `error`), `outcome` (`continue`, `short_circuit`, `error`) | Interceptions through a facet container |
| `plexspaces_facet_locks_operations_total` | counter | `operation`, `outcome`, `tenant_id`, `namespace` | Lock facet operations |
| `plexspaces_facet_process_groups_operations_total` | counter | `operation`, `outcome`, `tenant_id`, `namespace` | Process group facet operations |
| `plexspaces_facet_registry_operations_total` | counter | `operation`, `outcome`, `tenant_id`, `namespace` | Registry facet operations |
| `plexspaces_facet_metrics_calls_total` / `plexspaces_facet_metrics_errors_total` | counter | none | Calls and errors seen by `MetricsFacet` |

See [crates/facet/README.md](../crates/facet/README.md#metrics) for the cardinality bounds.

### Host system metrics

`SystemService.GetMetrics` and the `system_metrics` field of the dashboard's `GetNodeDashboard` return a `SystemMetrics` message describing the machine the node runs on. One builder (`build_system_metrics` in `crates/services/src/host_metrics.rs`) produces it for both. These are not Prometheus series; they are read through the two RPCs only.

**Sampling.** The node creates one `HostMetricsSampler` and gives the same instance to the system service and the dashboard service. It owns a long-lived `sysinfo` state, refreshes it on the blocking pool at most once per 2 seconds (`HOST_SAMPLE_TTL`), and serves the cached snapshot to every caller inside that window. Refreshing is single-flight: after the window expires the first async caller reads the host on the blocking pool while the concurrent callers wait on an async mutex (parked tasks, not threads) and then reuse the snapshot it stored, so one read of the host occupies one blocking-pool thread however many dashboards poll. Rejected: one `spawn_blocking` per caller queueing on the `std` mutex, which parks a pool thread per waiting caller and starves other blocking users (SQLite, file I/O); a background refresh task, which reads the host when nobody asks. Each snapshot carries the time it was taken. A figure the platform cannot measure is left unset instead of being reported as zero. In protobuf 3 an unset message is absent and an unset scalar inside a present message is `0`, so for the scalars below "unset" means "not measured", not "zero".

| Field | State | Notes |
|---|---|---|
| `cpu.usage_percent` | filled | Global usage. The whole `cpu` message is absent until two CPU refreshes at least 200 ms apart exist (the first dashboard poll after node start can lack it) |
| `cpu.load_average_1m/5m/15m` | filled | `System::load_average()`; zero on Windows, which has none |
| `cpu.active_processes` | unset | Counting processes needs a full process-table refresh |
| `memory.total_mb`, `used_mb`, `usage_percent` | filled | `used` is what `sysinfo` reports and differs by OS (Linux: total minus free, buffers and cache; macOS: active and wired pages; Windows: total minus available), so compare over time on one host, not across platforms. `used <= total` always |
| `memory.free_mb` | filled | Truly unallocated memory, not "available for reuse". On Linux it is much smaller than available memory |
| `memory.cached_mb` | unset | Not exposed on every platform |
| `disk.total_gb`, `used_gb`, `free_gb`, `usage_percent` | filled | Only durable storage is summed, each filesystem once. Skipped: mounts with no size; filesystem types that are RAM-backed, kernel-synthesized or read-only images (`VIRTUAL_FILE_SYSTEMS` in `host_metrics.rs`: `tmpfs`, `ramfs`, `devtmpfs`, `devfs`, `proc`, `sysfs`, `cgroup`, `cgroup2`, `autofs`, `fdescfs`, `squashfs`, `erofs`, `iso9660`, `cd9660`, `udf`); and a mount whose device name, mount point or exact (total, available) size pair was already counted, so bind mounts, repeated overlay mounts and APFS volumes of one container are counted once. A device name counts as a key only when it names a device: `none`, `nodev`, an empty name, or a name equal to the filesystem type (`overlay`, `tmpfs`) is shared by unrelated mounts and is ignored as a key. `overlay` is deliberately counted (it is a container's root and has the host disk's size). `free` is the space available to unprivileged users and `used` is total minus that. Limits: `sysinfo` 0.30 reports no read-only flag, so a read-only mount of a real filesystem is counted; two unrelated filesystems with byte-identical sizes are merged; NFS mounts are not listed on Linux |
| `disk.read_ops_per_sec`, `write_ops_per_sec` | unset | Not available from `sysinfo` |
| `network.bytes_received_per_sec`, `bytes_sent_per_sec` | filled | Average over the interval between the two latest samples summed over physical interfaces only: loopback (`lo`, `lo0`) and software interfaces whose bytes also cross a physical one are excluded by name prefix (`VIRTUAL_INTERFACE_PREFIXES`: `docker`, `br-`, `virbr`, `veth`, `cni`, `flannel`, `cali`, `cilium`, `kube-`, `vxlan`, `tun`, `utun`, `bridge`, `awdl`, `llw`, `gif`, `stf`), otherwise container traffic crossing a `veth`, the bridge and `eth0` would be counted three times. Inside a container `eth0` is the container's own traffic and is counted. A physical interface that happens to start with one of these prefixes would be missed. The `network` message is absent on the first sample, and when an interface disappears or counters reset |
| `network.packets_*_per_sec`, `active_connections` | unset | Not read |
| `components.active_actors_by_type` | dashboard only | Real counts from the actor registry, filtered by tenant visibility. `GetNodeDashboard` walks the registry once per request and reuses the counts for both `summary.actors_by_type` and these, so the two always agree. `SystemService.GetMetrics` has no registry view and returns no `components` |
| `components.active_vms`, `tuplespace_size`, `active_subscriptions`, `active_transactions` | unset | Not tracked |

**Visibility.** Host CPU, memory, disk and network describe the whole machine and so every tenant on it. `SystemService.GetMetrics` is a `SystemOnly` RPC. In the dashboard they appear only in the system scope (a node with authentication disabled, or a system administrator) and only when the requested `node_id` is the node that served the request: a tenant caller gets a `system_metrics` with its own tenant's actor counts and nothing else, and a request naming a remote node never receives the serving node's host numbers.

**Platforms.** Load averages are absent on Windows. Memory `used` and `free` semantics differ by OS as noted above. CPU and network rates need at least two samples, so the first poll after start can lack them.

**Rejected alternatives.** A sampler per service (two refreshes and two CPU baselines for the same host), and a fresh `System` per request (CPU usage is a difference between refreshes, so it could only ever read zero).

---

## Design principles

**R.E.D. methodology** -- Core business operations (message routing, actor activation, channel operations) emit three series each: Rate (total counter), Errors (error counter), Duration (histogram). This provides the minimum observability needed for alerting and SLO tracking.

**Tenant and namespace isolation** -- Actor, message and supervisor metrics carry `tenant_id` and `namespace` labels (and closed enums), never per-instance ids. This enables per-tenant dashboards, alerting and capacity planning without separate metric endpoints and keeps series counts proportional to tenants times namespaces.

**Single recorder** -- All `metrics::` macro calls across all crates flow through one `metrics-exporter-prometheus` recorder. There is no secondary in-memory metrics store; `NodeService.GetMetrics` and the dashboard read from the Prometheus text exposition output, not from duplicate counters.

**Zero-cost when unused** -- The `metrics` crate is a facade. If no recorder is installed (e.g. in unit tests that don't call `install_metrics_recorder`), all macro calls are no-ops with no allocation or synchronization overhead.

---

## Verification

```bash
# Metrics service unit tests
cargo test -p plexspaces-services --lib -- metrics_service

# gRPC server metrics, rate limit and tracing layers
cargo test -p plexspaces-node --lib -- grpc_metrics_layer grpc_rate_limit_layer grpc_tracing

# Channel observability tests
cargo test -p plexspaces-channel --lib -- observability

# Object registry operation counters
cargo test -p plexspaces-actor --lib -- object_registry::tests::metrics_tests

# Label key sets of the actor, registry and supervisor series
cargo test -p plexspaces-actor --lib -- series_carry
```

## Related documentation

- [Services reference -- MetricsService](services.md#metricsservice)
- [Actor system -- Observability](actor-system.md#observability)
- [Architecture -- Metrics, dashboard, and APIs](architecture.md#metrics-dashboard-and-apis)
- [Proto definition](../proto/plexspaces/v1/metrics/metrics.proto)
- [Implementation](../crates/services/src/metrics_service/mod.rs)
