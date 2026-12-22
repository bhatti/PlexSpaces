# CDC (Change Data Capture) Pipeline (Go)

Production-grade CDC pipeline — Go WASM implementation.

**Build tools:** `build.sh` needs `tinygo`, `wasm-tools`, `wasm-opt` (binaryen) and `jco`; see [docs/agents/wasm-actor-go.md](../../../../docs/agents/wasm-actor-go.md).

PostgreSQL-style WAL event capture, transformation with computed fields, fan-out to search index, analytics, and cache invalidation sinks.

## Architecture

- **LeaderActor**: Creates the shard group and, per batch, scatters a small query (`start_idx`, `event_count`, `seed`) to every worker; gathers results. Wall time is compute of the slowest shard per batch plus coordination.
- **WorkerActor**: Generates its own share of WAL events, then deduplicates, tracks positions, transforms and fans out

### Running the benchmarks

`test.sh` asks the leader actor `leader` for one basic run and then one strong-scaling run per shard
count in `SCALING_SHARDS` (default `2,4,8,16`). A leader instance lives for one message and has a
fixed memory limit, so the series is not run in one message; the first row is the baseline for speedup
and efficiency (`baseline_wall_ms`, `baseline_shards`). Total events are split evenly across workers (`event_count / worker_count` each, rounded down; the reply's `event_count` is the number actually processed), so strong scaling divides a fixed amount of work. `ScatterGather` broadcasts one query to all shards and does not split a payload; sending the events from the leader would give every shard the whole batch. `test.sh` asserts the transformed count stays within 3 sink writes per event to catch that regression.

### Pipeline Stages

1. **WAL Event Generation**: INSERT/UPDATE/DELETE on 4 tables (users, orders, products, inventory)
2. **CDC Position Tracking**: Per-table LSN watermarks for reliable replay
3. **Deduplication**: Event ID tracking to prevent double-processing
4. **Transformation**: Schema mapping, field renaming, computed fields (full_name, email_domain, available stock, utilization %)
5. **Fan-out**: Each event routes to 1-3 sinks based on operation type

### Sink Routing

| Operation | Search Index | Analytics | Cache Invalidation |
|-----------|:---:|:---:|:---:|
| INSERT | ✓ | ✓ | — |
| UPDATE | ✓ | ✓ | ✓ |
| DELETE | — | ✓ | ✓ |

## PlexSpaces Primitives

| Primitive | Usage |
|-----------|-------|
| Shard Groups | Partition events across workers |
| Scatter/Gather | Broadcast a batch query, collect results |
| Process Groups | Fan-out to sinks |
| Application Metrics | Compute vs coordination tracking |

## Quick Start

```bash
./build.sh
./test.sh 8091 8094
./undeploy.sh
```

## Benchmarks

- events/sec throughput at varying shard counts
- Compute (transformation) vs coordination (fan-out) breakdown
- Strong scaling with worker counts [2, 4, 8, 16]
- Weak scaling with fixed events per shard

## References

- [Architecture](../../../../docs/architecture.md)
- [Detailed Design](../../../../docs/detailed-design.md)
