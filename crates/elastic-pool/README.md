# Elastic Pool - Auto-Scaling Worker Pools

**Purpose**: Auto-scaling worker pools with checkout/checkin semantics, inspired by Erlang poolboy and database connection pools.

See [Architecture](../../docs/architecture.md) and the [Elastic pool section of the detailed design](../../docs/detailed-design.md#elastic-pool).

## Overview

- `ElasticPool`: a cheap, clonable handle to one pool. The background auto-scaler stops when the last handle is dropped or `delete()` is awaited.
- `PoolRegistry`: named pools implementing `ElasticPoolService` (from `plexspaces-service-traits`) for ServiceLocator / WASM host use.
- Types (`PoolConfig`, `PoolMetrics`, `ActorHandle`) come from `proto/plexspaces/v1/pool/pool.proto`.

## Scaling semantics

- `current_load = min(1.0, (busy + waiting) / total)`, a `0.0..=1.0` ratio, same unit as the thresholds.
- Scale up when load is strictly above `scaling_threshold` (0.8), down when strictly below `scale_down_threshold` (0.3); always within `min_size..=max_size` and the policy step bounds.
- `cooldown` (default 30s) gates repeated scaling in one direction; `scaling_check_interval` defaults to 10s with a 10ms minimum. Durations use seconds plus nanos; negatives are rejected.

## Usage

```rust,no_run
use plexspaces_elastic_pool::ElasticPool;
use plexspaces_proto::pool::v1::PoolConfig;
use std::time::Duration;

# async fn run() -> Result<(), plexspaces_elastic_pool::ElasticPoolError> {
let pool = ElasticPool::new(PoolConfig {
    name: "workers".into(),
    min_size: 2,
    max_size: 10,
    initial_size: 5,
    scaling_threshold: 0.8,
    scale_down_threshold: 0.3,
    ..Default::default()
})
.await?;

let handle = pool.checkout(Duration::from_secs(5)).await?;
// ... use the worker ...
pool.checkin(handle).await?;
# Ok(())
# }
```

## Testing

Tests use paused tokio time (`start_paused = true`, `tokio::time::advance`); no real sleeps.

```bash
cargo test -p plexspaces-elastic-pool
```

## Status

TODO: the node does not yet register a `PoolRegistry` as the `ElasticPoolService`, so the WASM host pool functions get `None` on a running node.

## Dependencies / dependents

Depends on `plexspaces-proto` and `plexspaces-service-traits`. Consumed through the `ElasticPoolService` trait by the WASM host and SDK.
