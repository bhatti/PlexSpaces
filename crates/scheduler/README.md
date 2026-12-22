# plexspaces-scheduler

Decides **where** work runs. Layer 1 places actors on nodes that fit their resource needs and
labels. Layer 2 routes tasks to the members of a shard group. It runs on every node.

```mermaid
flowchart LR
    C[Caller] -->|ScheduleActor| S[SchedulingServiceImpl]
    S -->|store PENDING + publish wake-up| DB[(State store)]
    B[BackgroundScheduler] -->|claim_request| DB
    B --> N[NodeSelector]
    N --> CT[CapacityTracker]
    CT --> OR[ObjectRegistry<br/>node heartbeats]
    B -->|finish_request: SCHEDULED or FAILED| DB
    T[TaskRouter] -.->|shard group choice| SG[SendToShard]
```

## Parts

| Part | File | Job |
|---|---|---|
| `SchedulingServiceImpl` | `service.rs` | gRPC `ScheduleActor`, `GetSchedulingStatus`, `GetNodeCapacity`, `ListNodeCapacities`. |
| `BackgroundScheduler` | `background.rs` | Worker that claims stored requests and picks a node. |
| `NodeSelector` | `node_selector.rs` | Label match, resource fit, bin-packing score, preferred/avoided nodes. |
| `CapacityTracker` | `capacity_tracker.rs` | Node capacity from ObjectRegistry registrations (heartbeat metrics). |
| `SchedulingStateStore` | `state_store/` | Requests and status: SQL (SQLite, PostgreSQL) or DynamoDB (`ddb-backend`). |
| `TaskRouter` | `task_router.rs` | Shard group membership, member choice, task delivery. |

## Multiple schedulers, one store

Any number of nodes can run a `BackgroundScheduler` over the same store. A request's own row
is the only coordination:

1. The worker sweeps for PENDING requests, and CLAIMED ones whose claim lapsed, on start, every
   poll interval and when a request is published. The published message is only a wake-up.
2. `claim_request` is one conditional write; exactly one scheduler wins.
3. The winner selects a node and calls `finish_request`, which succeeds only while the claim is
   still its own. A lost claim is logged and counted in `plexspaces_scheduler_claim_lost_total`.
4. A scheduler that dies leaves a CLAIMED request; the next sweep takes it over once the lease
   lapses. The lease must outlast one request: claims are never renewed.

Rejected: a per-request lock in the key-value lock manager (a second system to keep consistent
with the row) and one lease per node (it coordinated nothing).
`SchedulerLimits` caps attempts per request (then FAILED) and the sweep size;
`plexspaces_scheduler_requests_abandoned_total` counts abandoned requests.

```rust,ignore
let scheduler = Arc::new(BackgroundScheduler::new(
    node_id, state_store, capacity_tracker, request_channel,
    Duration::from_secs(60), // claim lease
    Duration::from_secs(5),  // poll interval
    SchedulerLimits::from_config(None),
));
scheduler.start().await?; // returns after `stop()`; the request in flight finishes first
```

## Tenancy and auth

Every state-store method takes a `RequestContext` and filters by tenant and namespace; the
request key is `(tenant_id, namespace, request_id)`, and a reused `request_id` is
`ALREADY_EXISTS`. The gRPC service builds the caller's context from the verified auth metadata
(the auth layer's `AuthLayerApplied` marker): a request that skipped the layer is
`UNAUTHENTICATED`, and a caller outside its namespace grant is `PERMISSION_DENIED` before
anything is stored. See [Security](../../docs/security.md#namespace-authorization).

## Task routing

`TaskRouter` state (groups, round-robin counters, load) is keyed by tenant, namespace and group
id, so two tenants can reuse a group id. `route_task` has two delivery modes:

- `Broadcast`: every subscriber of the group channel gets the task.
- `Queue`: one competing consumer; a worker pulls it with `channel.receive(1)` at its own pace.

`select_shard_actor` picks one member and sends nothing (`RoundRobin`, `LeastLoaded`,
`Random`). A member without a known mailbox depth (on another node) looks idle until
`update_actor_load` reports one. There is no hash strategy: key routing is `SendToShard` with a
`partition_key`. No RPC exists for `Queue`; remote and guest senders use `SendToShard`. See
[Detailed design](../../docs/detailed-design.md#scheduler).

```rust,ignore
let ctx = RequestContext::new_without_auth("tenant".into(), "namespace".into());
let router = TaskRouter::new(|scope, name| async move { /* channel `name` in `scope` */ });
router.register_group(&ctx, shard_group).await?;
let delivered = router.route_task(&ctx, "workers", payload, TaskDelivery::Queue).await?;
```

## Features, dependencies, dependents

Features: `sqlite-backend` (default), `postgres-backend`, `ddb-backend`, `all-backends`.
Depends on `plexspaces-proto`, `-actor`, `-common`, `-channel` and, for the
SQLite backend, `plexspaces-db`. Used by `plexspaces-node` and `plexspaces-services`.

Proto: `proto/plexspaces/v1/scheduling/scheduling.proto`. Tests: `tests/sqlite_integration.rs`.
More: [Architecture](../../docs/architecture.md), [Actor system](../../docs/actor-system.md).
