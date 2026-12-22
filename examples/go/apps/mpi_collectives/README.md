# MPI Collectives (Go WASM)

Distributed MPI-style collective operations benchmark built on PlexSpaces
shard-group APIs.  A **Leader** actor orchestrates **5 collective phases per
round** over a dynamically-created shard group of **Worker** actors, closely
mirroring the canonical MPI collective communication model.

**Build tools:** `build.sh` needs `tinygo`, `wasm-tools`, `wasm-opt` (binaryen) and `jco`; see [docs/agents/wasm-actor-go.md](../../../../docs/agents/wasm-actor-go.md).

## MPI → PlexSpaces API Mapping

| MPI Operation | PlexSpaces API | Semantics |
|---------------|---------------|-----------|
| `MPI_Bcast` | `BroadcastShardGroup` | Leader → all workers (fan-out) |
| `MPI_Scatter` + `MPI_Gather` | `ScatterGather` | Unique chunk per worker, results collected |
| `MPI_Reduce` | `ReduceShardGroup` | Workers respond with local values → framework reduces → result at leader only |
| `MPI_Allreduce` | `AllReduceShardGroup` | Same as Reduce + framework broadcasts final result back to ALL workers |
| `MPI_Barrier` | `BarrierShardGroup` | All workers must acknowledge before proceeding |

> **Legacy path**: `MapShardGroup` covers arbitrary fan-out queries (used
> implicitly by older code).  The dedicated APIs above are preferred because
> they carry explicit semantic intent and let the framework optimise each
> collective internally.

---

## Architecture

```mermaid
flowchart LR
  C["Client"] --> L["Leader actor"]
  L --> SG["Shard Group\n(N workers)"]
  SG --> W1["Worker 0\n@node-A"]
  SG --> W2["Worker 1\n@node-A"]
  SG --> WN["Worker N\n@node-B"]
  W1 & W2 & WN --> L
  L --> R["Collective Report\n(metrics + per-node)"]
```

---

## Per-Round Sequence

```mermaid
sequenceDiagram
  participant Leader
  participant Workers

  note over Leader,Workers: Round r begins (scale = 1 + (r+1)×0.125)

  Leader->>Workers: BroadcastShardGroup(message_type="apply_broadcast", {round,scale})
  Workers-->>Leader: shard_responses [{status,actor_id,latency_ms}]

  Leader->>Workers: ScatterGather(message_type="process_scatter_chunk", {round,elements,base,scale})
  Workers-->>Leader: shard_responses [{partial_sum, scatter_checksum, elements_processed}]

  Leader->>Workers: ReduceShardGroup(message_type="partial_reduce", target="partial_sum", reduction="sum")
  Workers-->>Leader: shard_responses + result=Σ(partial_sum) [leader only]

  Leader->>Workers: AllReduceShardGroup(message_type="partial_reduce", target="partial_sum", reduction="sum")
  Workers-->>Leader: reduce phase: shard_responses + result=Σ(partial_sum)
  Leader->>Workers: [framework] broadcast message_type="event", payload=global_sum
  Workers-->>Leader: shard_responses (ack "event" handler)

  Leader->>Workers: BarrierShardGroup(barrier_id="round-barrier", round=0 /* next */)
  Workers-->>Leader: barrier acks

  note over Leader: round summary recorded
```

---

## Collective API Details

### BroadcastShardGroup → MPI_Bcast

Leader broadcasts a value to all shards.  Workers acknowledge with their
response.

```go
host.BroadcastShardGroup(plexspaces.BroadcastShardGroupRequest{
    GroupID:   groupID,
    Message:   map[string]any{"round": round, "scale": scale},
    MinAcks:   workerCount,
    TimeoutMs: 30000,
})
// response: map[string]any{"shard_responses": [...], "stats": {shards_queried, shards_responded, shards_failed}}
```

Worker handler:
```go
case "apply_broadcast":
    w.BroadcastScale = scale   // store for use in scatter phase
    return marshal({"status":"ok", "latency_ms": ...})
```

---

### ScatterGather → MPI_Scatter + MPI_Gather

Each worker receives the same query descriptor but computes independently
(scatter), then all responses are collected at the leader (gather).

```go
resp, err := host.ScatterGather(plexspaces.ScatterGatherRequest{
    GroupID: groupID,
    Query: map[string]any{
        "round": round, "elements_per_worker": N,
        "base_value": float64((round+1)*7), "scale": scale,
    },
    Aggregation:  "concat",
    MinResponses: workerCount,
    TimeoutMs:    30000,
})
// resp.ShardResponses is []map[string]any; resp.Stats is map[string]any
```

Worker handler:
```go
case "process_scatter_chunk":
    // compute partial_sum over N elements, store in w.LastPartialSum
    return marshal({"status":"ok", "partial_sum": localSum, "scatter_checksum": ..., ...})
```

---

### ReduceShardGroup → MPI_Reduce

Framework queries all workers, extracts `target` path from each response, and
applies the built-in `reduction`.  Result available **at the leader only**.

```go
result, err := host.ReduceShardGroup(plexspaces.ReduceShardGroupRequest{
    GroupID:      groupID,
    MapFunction:  map[string]any{"round": round},
    Target:       "partial_sum",   // dot-path extracted from each response
    Reduction:    "sum",           // built-in: sum | min | max | product | concat | bool_and | bool_or
    MinResponses: workerCount,
    TimeoutMs:    30000,
})
// result["result"] is the global sum; result["shard_responses"] is []any
```

Worker handler:
```go
case "partial_reduce":
    return marshal({"status":"ok", "partial_sum": w.LastPartialSum, ...})
```

---

### AllReduceShardGroup → MPI_Allreduce

Identical reduce semantics **plus** the framework automatically broadcasts the
final result back to all workers as a `message_type="event"` message.

```go
result, err := host.AllReduceShardGroup(plexspaces.AllReduceShardGroupRequest{
    GroupID:      groupID,
    MapFunction:  map[string]any{"round": round},
    Target:       "partial_sum",
    Reduction:    "sum",
    MinResponses: workerCount,
    TimeoutMs:    30000,
})
// result["result"] is the global sum
// Side-effect: each worker receives message_type="event" with payload=global_sum
```

Worker handler for the broadcast-back:
```go
case "event":
    // payload is the raw JSON number (e.g. 42.5)
    w.LastReducedSum = result   // every worker now holds the global sum
    return marshal({"status":"ok", "reduced_sum": result, ...})
```

---

### BarrierShardGroup → MPI_Barrier

Synchronisation point: leader blocks until `min_acks` workers have
acknowledged, then the next round begins. Barrier rounds are sequential
per `barrier_id`: reuse one id and pass `Round: 0` (the next round) on every
call; a skipped or repeated round number is rejected.

```go
_, err = host.BarrierShardGroup(plexspaces.BarrierShardGroupRequest{
    GroupID:   groupID,
    BarrierID: "round-barrier",
    Round:     0,
    MinAcks:   workerCount,
    TimeoutMs: 30000,
})
// response: map[string]any{"shard_responses": [...], "stats": {...}}
```

---

## Collective Reduction Types

`ReduceShardGroup` and `AllReduceShardGroup` support these built-in
`reduction` strings (maps to `CollectiveReduction` proto enum):

| String | Proto enum | Semantics |
|--------|-----------|-----------|
| `"sum"` | `SUM` | Σ of all numeric values |
| `"min"` | `MIN` | Minimum numeric value |
| `"max"` | `MAX` | Maximum numeric value |
| `"product"` | `PRODUCT` | ∏ of all numeric values |
| `"concat"` | `CONCAT` | Concatenate arrays (scalars become single-element arrays) |
| `"bool_and"` | `BOOL_AND` | Logical AND of boolean values |
| `"bool_or"` | `BOOL_OR` | Logical OR of boolean values |

---

## Files

| File | Purpose |
|------|---------|
| `mpi_collectives_actor.go` | Leader + Worker actors; all 5 collective phases |
| `app-config.toml` | Reusable `leader` / `worker` child-type definitions |
| `build.sh` | Builds the Go/TinyGo WASM component |
| `test.sh` | Deploys, runs benchmark, prints per-round and per-node metrics |

## Quick Start

```bash
cd examples/go/apps/mpi_collectives
./build.sh
./test.sh
```

## What It Demonstrates

- All 5 MPI-style collective APIs in a single benchmark loop
- `BroadcastShardGroup` fan-out with explicit `message_type`
- `ScatterGather` with `message_type` dispatch and checksum verification
- `ReduceShardGroup` returning the aggregated value at the leader
- `AllReduceShardGroup` where the framework broadcasts the result to all workers via `"event"`
- `BarrierShardGroup` for end-of-round synchronisation
- Per-node and per-role metrics via `ApplicationMetricsAdd` / `ApplicationGetStatus`
- Registry-driven multi-node worker placement with actor-distribution skew tracking

## See also

[Getting started](../../../../docs/getting-started.md) · [Polyglot WASM actors](../../../../docs/polyglot.md) · [Go recipe](../../../../docs/agents/wasm-actor-go.md) · [Message routing and shard groups](../../../../docs/message-routing.md)
