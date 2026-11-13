# Matrix-Vector Multiplication - HPC with MPI-style Collective Operations

## Overview

This example demonstrates **MPI-style collective operations** (scatter, broadcast, gather, barrier) on PlexSpaces. The workers are a framework **shard group** created through the SDK; rows and the vector move through the node's scoped TupleSpace, and the compute phase is closed by the framework **shard-group barrier**. It implements **parallel matrix-vector multiplication** using classical HPC patterns from MPI (Message Passing Interface).

## Key Features

- **SDK Annotations**: Uses `#[event_actor]`, `#[plexspaces_handlers(event)]`, `#[handler]` for clean actor definitions
- **Shard group workers**: `ShardGroupClientLocal::create_shard_group` creates the workers from a behavior registered in the node's `BehaviorRegistry`
- **Framework barrier**: `barrier(group_id, "compute", 0, 0)` returns once every shard has processed the `Compute` cast sent before it (round `0` = next round, `min_acks` `0` = all shards); no polling, no sleeps
- **SDK Message Helpers**: Uses `cast_message()` for the fire-and-forget `Compute` message
- **Scoped TupleSpace for dataflow**: scatter, broadcast and gather use the space from `ServiceLocator::get_tuplespace_factory().space(tenant, namespace)`; workers reach the same space through `ActorContext::get_tuplespace()`
- **ConfigBootstrap**: environment-driven configuration
- **Measured phase timings**: `ComputeMetrics` reports scatter, broadcast, compute (longest worker), barrier and gather

## Problem: Parallel Matrix-Vector Multiplication

### Mathematical Foundation

Given matrix **A** (M×N) and vector **x** (N×1), compute **y** (M×1) where:

```
y[i] = Σ(j=0 to N-1) A[i][j] * x[j]
```

### Parallel Strategy: Row-wise Decomposition

```
Matrix A (8×4):        Vector x (4×1):     Result y (8×1):
┌────────────────┐     ┌───┐              ┌────┐
│ 1  2  3  4     │     │ 1 │              │ 30 │
│ 5  6  7  8     │  ×  │ 2 │         =    │ 70 │
│ 1  1  1  1     │     │ 3 │              │ 10 │
│ 2  2  2  2     │     │ 4 │              │ 20 │
│ 3  3  3  3     │     └───┘              │ 30 │
│ 4  4  4  4     │                        │ 40 │
│ 5  5  5  5     │                        │ 50 │
│ 6  6  6  6     │                        │ 60 │
└────────────────┘                        └────┘

With 2 workers:
Worker 0: Rows 0-3 → [30, 70, 10, 20]
Worker 1: Rows 4-7 → [30, 40, 50, 60]
```

## Architecture: MPI-style Collective Communication

### MPI Primitives Demonstrated

| MPI Operation | Purpose | TupleSpace Pattern |
|---------------|---------|-------------------|
| **MPI_Scatter** | Distribute matrix rows to workers | `("scatter", "matrix_rows", worker_id, row_data)` |
| **MPI_Bcast** | Broadcast vector to all workers | `("broadcast", "vector", vector_data)` |
| **MPI_Barrier** | Synchronize all workers | framework `barrier` on the shard group (no tuples) |
| **MPI_Gather** | Collect results from workers | `("gather", "partial_result", worker_id, partial_result, compute_micros)` |

### Workflow

```
Phase 1: SCATTER (Master → Workers)
┌────────┐
│ Master │ →→→ [Row 0-3] →→→ Worker 0
│        │ →→→ [Row 4-7] →→→ Worker 1
└────────┘

Phase 2: BROADCAST (Master → All)
┌────────┐
│ Master │ →→→ Vector [1,2,3,4] →→→ All Workers
└────────┘

Phase 3: COMPUTE (Workers in parallel)
Worker 0: [1,2,3,4] × rows → [30,70,10,20]
Worker 1: [1,2,3,4] × rows → [30,40,50,60]

Phase 4: BARRIER (Synchronize)
Master casts Compute to each shard, then barrier(group, "compute", round 0):
each shard acks only after processing the Compute ahead of it in its mailbox

Phase 5: GATHER (Workers → Master)
Worker 0 →→→ [30,70,10,20] →→→ ┐
Worker 1 →→→ [30,40,50,60] →→→ ├→ Master assembles [30,70,10,20,30,40,50,60]
```

## Running the Example

### Quick Start (Local Mode)

```bash
# Default: 4 workers, 2000x2000 matrix
cargo run --release

# Override the problem size through environment variables
MATRIX_VECTOR_MPI_NUM_ROWS=16 \
MATRIX_VECTOR_MPI_NUM_COLS=8 \
MATRIX_VECTOR_MPI_NUM_WORKERS=4 \
cargo run --release
```

### Configuration

`MatrixVectorConfig` is loaded with `ConfigBootstrap::load_from_env_with_prefix("MATRIX_VECTOR_MPI")`.
Unset values fall back to `num_rows = 2000`, `num_cols = 2000`, `num_workers = 4`; `num_rows` must be at least `num_workers`.

### Using Test Scripts

```bash
# Run all tests (unit, integration, E2E with metrics)
./scripts/run_tests.sh

# Run E2E test only (shows detailed metrics)
./scripts/run_e2e.sh
```

## Key Framework Features Used

1. **SDK Annotations**: `#[event_actor]` for GenEvent behavior, `#[plexspaces_handlers(event)]` for handler dispatch
2. **Shard groups**: `ShardGroupClientLocal` creates the worker group; the behavior is registered in the node's `BehaviorRegistry`
3. **Shard-group barrier**: framework-owned synchronization of the compute phase
4. **SDK Message Helpers**: `cast_message()` for fire-and-forget messages
5. **ConfigBootstrap**: environment-driven configuration
6. **NodeBuilder**: Fluent API for node creation
7. **Scoped TupleSpace**: Dataflow for scatter, broadcast and gather

## Implementation Details

### Worker Actors

Worker actors (`WorkerActor`) use SDK annotations:
- `#[event_actor]` - GenEvent behavior (fire-and-forget)
- `#[plexspaces_handlers(event)]` - Generates EventHandler dispatch
- `#[handler("Compute", cast)]` - Handles Compute messages

Worker behavior:
- Read assigned matrix rows from the scoped TupleSpace (scatter pattern)
- Read the broadcast vector
- Compute the local matrix-vector product and time it
- Write the partial result and compute time back for the gather

The worker does not signal completion: the framework barrier does.

**File**: `src/worker_actor.rs`

### Orchestration

`src/runner.rs` (`multiply`) registers the worker behavior, creates the shard group, scatters and
broadcasts through the tuple space, casts `Compute` to every shard with
`ActorService::send`, calls the barrier, verifies that every shard arrived and gathers the
results. `src/main.rs` loads the configuration, runs `multiply`, checks the result against the
sequential product and prints the metrics.

### SDK Pattern Example

```rust
// Worker shards are created from a behavior registered on the node
registry.register_simple("matrix_vector_worker", move || async move {
    Ok(Box::new(WorkerActor::new(next_id())) as Box<dyn Actor>)
}).await;

let mut shard_groups = ShardGroupClientLocal::new(service_locator).await?
    .with_namespace("mpi", "matrix-vector");
let group = shard_groups
    .create_shard_group("matrix-vector-workers".into(), "matrix_vector_worker".into(),
                        num_workers, PartitionStrategy::PartitionStrategyHash, None)
    .await?;

// Cast Compute to each shard, then synchronize on the framework barrier
for shard in &group.shard_actor_ids {
    actor_service.send(&ctx, shard, cast_message(json!({ "action": "Compute" }))).await?;
}
shard_groups.barrier("matrix-vector-workers".into(), "compute".into(), 0, 0).await?;
```

## Performance Characteristics

### Compute vs Coordination Metrics

**Key Metric**: Granularity Ratio = Compute Time / Coordination Time

```
Good Granularity (16 rows, 8 cols per worker):
├─ Compute: 16 × 8 = 128 multiplications + 16 additions
├─ Coordinate: 3 TupleSpace ops (read rows, read vector, write result)
└─ Ratio: 144 / 3 = 48× (GOOD!)

Bad Granularity (2 rows, 4 cols per worker):
├─ Compute: 2 × 4 = 8 multiplications + 2 additions
├─ Coordinate: 3 TupleSpace ops
└─ Ratio: 10 / 3 = 3.3× (TOO LOW! Overhead dominates)
```

### Speedup Analysis

**Amdahl's Law:**
- Sequential fraction (scatter + gather): ~10%
- Parallel fraction (computation): ~90%
- Max speedup with N workers: ~9.5× (even with infinite workers)

## HPC Research Context

### Algorithms from HPC Literature

This example implements patterns from:

1. **ScaLAPACK** (Scalable Linear Algebra Package)
   - Row-wise matrix distribution
   - Collective communication for linear algebra

2. **MPI (Message Passing Interface)**
   - Standard for distributed-memory parallelism
   - Collective operations: Scatter, Gather, Broadcast, Reduce, Barrier

3. **Parallel Matrix-Vector Product**
   - Classic HPC kernel (used in iterative solvers)
   - Building block for matrix multiplication (GEMM), sparse solvers

### Key HPC Principles

| Principle | Implementation |
|-----------|---------------|
| **Data Parallelism** | Each worker processes independent rows |
| **SPMD** (Single Program Multiple Data) | Same worker code, different data partitions |
| **Collective Communication** | Efficient one-to-all, all-to-one patterns |
| **Synchronization** | Barrier ensures consistency |
| **Load Balancing** | Equal row distribution |

## Real-World Use Cases

This example demonstrates patterns used in:

1. **Scientific Computing**
   - Linear algebra operations (iterative solvers: CG, GMRES)
   - Sparse matrix-vector products
   - Finite element method (FEM) computations
   - Computational fluid dynamics (CFD)

2. **Machine Learning**
   - Distributed training (gradient computation)
   - Batch processing of feature vectors
   - Neural network forward/backward passes
   - Large-scale data transformations

3. **Data Processing**
   - Parallel data transformations
   - Batch processing pipelines
   - ETL (Extract, Transform, Load) operations
   - Distributed aggregations

4. **HPC Workloads**
   - Parallel algorithms requiring collective communication
   - Distributed memory parallelism
   - Scientific simulations
   - High-performance numerical computing

### When to Use This Pattern

- **Use when**: You need parallel computation with coordination (scatter/gather patterns)
- **Use when**: Problem can be decomposed into independent work units (rows, chunks)
- **Use when**: Collective communication patterns are needed (MPI-style operations)
- **Avoid when**: Problem is too small (coordination overhead dominates)
- **Avoid when**: Work units are highly dependent (not suitable for parallelization)

## Further Reading

- [SDK documentation](../../../../docs/sdk.md)
- [Architecture](../../../../docs/architecture.md)
- [Getting started](../../../../docs/getting-started.md)
- Shard-group client: `sdks/rust/plexspaces-sdk/src/shard_group.rs`
- Config bootstrap: `crates/node/src/config/bootstrap.rs`
- TupleSpace: `crates/tuplespace/src/lib.rs`
