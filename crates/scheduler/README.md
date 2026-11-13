# Scheduler - Resource-Aware Task Scheduling

**Purpose**: Implements two-layer resource-aware scheduling:
- **Layer 1 (Actor-Level)**: Place actors on nodes that match resource requirements and labels
- **Layer 2 (Task-Level)**: Route tasks to appropriate actors based on groups and load

## Overview

This crate provides the scheduling service that runs on every node:
- **gRPC Service**: SchedulingService for actor placement requests
- **Background Scheduler**: Processes requests asynchronously with lease-based coordination
- **State Store**: Tracks scheduling requests and status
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
pub enum RoutingStrategy { RoundRobin, LeastLoaded, Random, Hash, Broadcast }

// TaskRouter::new(|scope: ChannelScope, group_id: String| async { /* channel in `scope` */ })
async fn register_group(&self, ctx: &RequestContext, group: ShardGroup) -> TaskRouterResult<()>;
async fn route_task(&self, ctx: &RequestContext, group_id: &str, payload: Vec<u8>,
                    strategy: RoutingStrategy) -> TaskRouterResult<u32>;
```

### Background Scheduler

Processes scheduling requests asynchronously:

```rust
pub struct BackgroundScheduler {
    state_store: Arc<dyn SchedulingStateStore>,
    lock_manager: Arc<dyn LockManager>,
}
```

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
use plexspaces_scheduler::{RoutingStrategy, TaskRouter};

let ctx = RequestContext::new_without_auth("tenant".into(), "namespace".into());
let router = TaskRouter::new(|scope, name| async move { /* get channel `name` in `scope` */ });

router.register_group(&ctx, shard_group).await?;
let delivered = router
    .route_task(&ctx, "workers", vec![1, 2, 3], RoutingStrategy::LeastLoaded)
    .await?;
```

## Dependencies

This crate depends on:
- `plexspaces_proto`: Protocol buffer definitions
- `plexspaces_keyvalue::locks`: Distributed locks for coordination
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
