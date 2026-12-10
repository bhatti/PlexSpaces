# Scheduler - Resource-Aware Task Scheduling

**Purpose**: Implements two-layer resource-aware scheduling:
- **Layer 1 (Actor-Level)**: Place actors on nodes that match resource requirements and labels
- **Layer 2 (Task-Level)**: Route tasks to appropriate actors based on groups and load

## Overview

This crate provides the scheduling service that runs on every node:
- **gRPC Service**: SchedulingService for actor placement requests
- **Background Scheduler**: Processes requests asynchronously; schedulers on several nodes
  coordinate through a claim on each request in the state store
- **State Store**: Tracks scheduling requests and status, and arbitrates the claims
- **Node Selector**: Selects best node based on resources and labels
- **Capacity Tracker**: Tracks node capacity via ObjectRegistry

## Key Components

### SchedulingService

gRPC service for scheduling requests:

```rust
pub struct SchedulingServiceImpl {
    state_store: Arc<dyn SchedulingStateStore>,
    request_channel: Arc<dyn Channel>,
    capacity_tracker: Arc<CapacityTracker>,
}
```

`SchedulingServiceImpl::new(state_store, request_channel, capacity_tracker)` takes no authentication
switch: the service has no service locator, and each request carries the auth layer's
`plexspaces_actor::AuthLayerApplied` marker (inserted by the gRPC layer on every path, including a
node with authentication off). `ScheduleActor` and `GetSchedulingStatus` build the caller's context
with `plexspaces_actor::grpc_request_context::authorized_context_from_metadata`, which reads the
marker itself, takes the tenant, namespace and namespace grant from the verified headers and
authorizes the final namespace: a request without the marker skipped the layer and is
`UNAUTHENTICATED`; a caller without a wildcard or admin grant is refused an empty namespace or one
outside its grant with `PERMISSION_DENIED`, before the body is validated and before anything is
stored or published. On a node with authentication off a request without `x-tenant-id` belongs to
the no-auth tenant.
`ScheduleActor` answers `ALREADY_EXISTS` for a `request_id` the tenant and namespace used already
(the key is `(tenant_id, namespace, request_id)`). See
[Security](../../docs/security.md#namespace-authorization).

### TaskRouter

Routes tasks to the actors of a shard group. All routing state (groups, round-robin
counters, actor load) is keyed by tenant, namespace and group id, so two tenants (or two
namespaces of one tenant) can use the same group id without sharing anything. Every method
takes a `&RequestContext` first; an empty tenant fails with `TaskRouterError::MissingTenant`.

```rust
pub enum RoutingStrategy { RoundRobin, LeastLoaded, Random }   // member selection
pub enum TaskDelivery { Broadcast, Queue }                      // channel delivery

// TaskRouter::new(|scope: ChannelScope, group_id: String| async { /* channel in `scope` */ })
async fn register_group(&self, ctx: &RequestContext, group: ShardGroup) -> TaskRouterResult<()>;
// Broadcast: every subscriber of the group channel; Queue: ONE competing consumer.
async fn route_task(&self, ctx: &RequestContext, group_id: &str, payload: Vec<u8>,
                    delivery: TaskDelivery) -> TaskRouterResult<u32>;
// Selects one member and sends nothing; `SendToShard` with `load_balancing` calls it.
async fn select_shard_actor(&self, ctx: &RequestContext, group_id: &str,
                            strategy: RoutingStrategy,
                            queue_depths: &HashMap<String, u32>) -> TaskRouterResult<String>;
```

`select_shard_actor` takes the mailbox depth of each member the caller can read (the actor
service reads it from the `ActorRegistry`). A member without an entry (on another node) uses the
last depth set with `update_actor_load`, else 0, so it looks idle until a load is reported;
rejected: probing remote depth per request. There is no hash strategy: key routing is
`SendToShard` with a `partition_key`, through the partitioners of the actor service. See
[Detailed design](../../docs/detailed-design.md#sendtoshard-key-routing-and-load-balancing).

#### Pull-style work queue over a shard group

`route_task(.., TaskDelivery::Queue)` is the embedded API for a work queue: the task is queued on
the group's channel and the workers pull it with `channel.receive(1)`; each task is claimed by
exactly one of them, so a busy worker simply takes the next task later (competing consumers).
`Broadcast` publishes to every subscriber (`channel.subscribe`) instead. The claim is the
channel's contract (see the queue contract on `Channel` in `plexspaces-channel`; backends
without `explicit_ack` hand the task to one `receive` caller without redelivery). Use `SendToShard` (with `partition_key` or `load_balancing`) when the
sender should pick the member and push to its mailbox; both exist because they differ in who
decides (the sender vs. the worker's own pace). Decision: no RPC for `Queue`; remote and guest
senders use `SendToShard`, so a second network surface for the same job is not added.

```rust
let router = TaskRouter::new(|scope, group| async move { /* the group's channel in `scope` */ });
router.register_group(&ctx, group).await?;
let delivered = router.route_task(&ctx, "workers", payload, TaskDelivery::Queue).await?;
```

### Background Scheduler

Processes scheduling requests asynchronously. It sweeps the state store for requests that need a
scheduler (PENDING, or CLAIMED with a lapsed claim) on start, every poll interval and whenever a
request is published, and calls `claim_request` for each one: the single conditional write in the
store decides which scheduler processes it, so any number of nodes can run one over the same store.

```rust
let scheduler = Arc::new(BackgroundScheduler::new(
    node_id, state_store, capacity_tracker, request_channel,
    Duration::from_secs(60), // claim lease: must outlast one request's processing
    Duration::from_secs(5),  // poll interval
));
scheduler.start().await?; // returns after `stop()`; the request in flight finishes first
```

A finished request (SCHEDULED or FAILED) carries no claim. The outcome is written with
`finish_request(ctx, request, claimant)`, one conditional write that applies only while the
request is still CLAIMED by that scheduler: a worker whose claim lapsed and was taken over gets
`Ok(false)`, writes nothing, logs a warning and counts `plexspaces_scheduler_claim_lost_total`. A
scheduler that dies mid-request leaves a CLAIMED request that the next sweep of any scheduler
takes over once the claim lapses. `wait_stopped()` returns when the worker has ended (node
shutdown awaits it). Rejected: lease renewal as the only guard, a per-request lock in the KV lock
manager and a lease per node (see
[Detailed design](../../docs/detailed-design.md#scheduling-requests-claims-in-the-state-store)).

## Usage Examples

### Schedule Actor Placement

```rust
use plexspaces_scheduler::SchedulingServiceImpl;
use plexspaces_proto::scheduler::v1::ScheduleActorRequest;

let scheduler = SchedulingServiceImpl::new(state_store, request_channel, capacity_tracker);

let request = ScheduleActorRequest {
    actor_id: "counter//gen_server::default@node1".to_string(),
    resource_requirements: Some(ResourceRequirements {
        cpu_millicores: 100,
        memory_bytes: 64 * 1024 * 1024,
        ..Default::default()
    }),
    node_labels: vec!["zone=us-west-1".to_string()],
    ..Default::default()
};

let response = scheduler.schedule_actor(request).await?;
```

### Route Task to Actor

```rust
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_scheduler::{TaskDelivery, TaskRouter};

let ctx = RequestContext::new_without_auth("tenant".into(), "namespace".into());
let router = TaskRouter::new(|scope, name| async move { /* get channel `name` in `scope` */ });

router.register_group(&ctx, shard_group).await?;
let delivered = router
    .route_task(&ctx, "workers", vec![1, 2, 3], TaskDelivery::Queue)
    .await?;
```

## Dependencies

This crate depends on:
- `plexspaces_proto`: Protocol buffer definitions
- `plexspaces_actor::object_registry`: Node capacity tracking
- `sqlx`: SQL backends (optional)

## Dependents

This crate is used by:
- `plexspaces_node`: Node includes scheduler service
- Applications: Applications use scheduler for actor placement

## References

- Implementation: `crates/scheduler/src/`
- Tests: `crates/scheduler/tests/`
- Proto definitions: `proto/plexspaces/v1/scheduling/scheduling.proto`
- [Architecture](../../docs/architecture.md)
