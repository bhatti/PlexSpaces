# plexspaces-elastic-pool

Auto-scaling pools of worker actors with checkout/checkin (like a connection pool), plus durable background task queues that run on those workers.

```mermaid
flowchart LR
  Caller -->|checkout / checkin| Pool[ElasticPool]
  Pool -->|spawn / stop| F[ActorFactory]
  Scaler[auto-scaler task] -->|add / remove idle| Pool
  Reg[PoolRegistry] -->|one pool per tenant, namespace, name| Pool
  Tasks[TaskService] -->|check out a worker| Reg
  Tasks --> Q[(task queue + KV record)]
```

See [Architecture](../../docs/architecture.md) and the [Elastic pool section of the detailed design](../../docs/detailed-design.md#elastic-pool).

## What is here

- `ElasticPool`: a cheap, clonable handle to one pool. The background auto-scaler stops when the last handle is dropped or `delete()` is awaited.
- `PoolRegistry`: named pools implementing `ElasticPoolService` (from `plexspaces-service-traits`) for ServiceLocator / WASM host use.
- Types (`PoolConfig`, `PoolMetrics`, `ActorHandle`) come from `proto/plexspaces/v1/pool/pool.proto`.

## Scaling semantics

- `current_load = min(1.0, (busy + waiting) / total)`, a `0.0..=1.0` ratio, same unit as the thresholds.
- Scale up when load is strictly above `scaling_threshold` (0.8), down when strictly below `scale_down_threshold` (0.3); always within `min_size..=max_size` and the policy step bounds.
- Strategies: incremental, percentage, exponential (`ScalingPolicy` in `pool.proto`); custom is not implemented.
- `cooldown` (default 30s) gates repeated scaling in one direction; `scaling_check_interval` defaults to 10s with a 10ms minimum. Durations use seconds plus nanos; negatives are rejected.

## Usage

```rust,no_run
use plexspaces_elastic_pool::{ElasticPool, WorkerHost};
use plexspaces_proto::pool::v1::{ActorConfig, PoolConfig};
use plexspaces_service_traits::PoolServiceError;
use std::time::Duration;

# async fn run(host: WorkerHost) -> Result<(), PoolServiceError> {
let pool = ElasticPool::new(
    PoolConfig {
        name: "workers".into(),
        min_size: 2,
        max_size: 10,
        initial_size: 5,
        scaling_threshold: 0.8,
        scale_down_threshold: 0.3,
        actor_config: Some(ActorConfig { actor_type: "Worker".into(), ..Default::default() }),
        ..Default::default()
    },
    host, // the actor factory and the scope the workers run in
)
.await?;

let handle = pool.checkout(Duration::from_secs(5)).await?;
// ... use the worker ...
pool.checkin(handle, true).await?;
# Ok(())
# }
```

## Testing

Tests use paused tokio time (`start_paused = true`, `tokio::time::advance`); no real sleeps.

```bash
cargo test -p plexspaces-elastic-pool
```

## Background tasks

The crate also runs background tasks (`src/tasks/`): durable queues drained by the workers of a pool template. `TaskService` implements `BackgroundTaskService` from `plexspaces-common`; the node builds it from `runtime.tasks` and the gRPC front is `TaskService` in `plexspaces-services`. The queue row's claim is the authority and the key-value record is a read model written by the claim holder. See [Detailed design](../../docs/detailed-design.md#event-bus-outbox-and-background-tasks) and [Installation](../../docs/installation.md#background-tasks).

## On a node

The node registers a `PoolRegistry` built from `runtime.pools` and `runtime.pool_quota` ([Installation](../../docs/installation.md#worker-pools)). Pools are scoped by tenant and namespace, workers are real actors spawned through the node's actor factory, and a checkin must name its checkout. The `PoolService` gRPC server (`plexspaces-services`) serves remote clients; there is deliberately no `pool-create` host call (guests use templates). Design and rejected alternatives: [Detailed design](../../docs/detailed-design.md#elastic-pool).

## Dependencies / dependents

Depends on `plexspaces-proto`, `plexspaces-common`, `plexspaces-service-traits` and `plexspaces-channel` (task queues, with the `outbox` and `sql-backend` features). `plexspaces-services` is the only crate that depends on it directly; the node reaches it through there. The WASM host and SDK use pools through the `ElasticPoolService` trait.

Not implemented: custom scaling functions, worker affinity (workers are handed out round-robin), and detecting a crashed worker before its next use.
