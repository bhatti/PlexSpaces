# Distributed Tracing Pipeline (TypeScript)

Production-grade distributed tracing pipeline — TypeScript WASM implementation.

OTLP span ingestion → trace assembly (out-of-order) → tail-based sampling → service graph construction.

## Architecture

- **LeaderActor**: Scatters a small query (`span_count`, `seed`) to every worker per batch, merges results (service edges are merged from per-edge call counts and total latency). Wall time is the slowest shard's compute per batch plus coordination.
- **WorkerActor**: Generates its own share of whole traces (so a trace's spans are always on one shard, as tail sampling needs), assembles, samples and builds the service graph
- **WorkerActor**: Assembles traces from out-of-order spans, tail-based sampling, service graph edges

## Features

- 6 services with realistic call chains and latency distributions
- Out-of-order span arrival (shuffled before ingestion)
- Tail-based sampling: error-biased (100%), latency-biased (p99+), random (1%)
- Service graph: parent→child edge tracking with call counts and latencies
- ~5% error rate, ~3% high-latency traces
- Compute vs coordination metrics tracking

## PlexSpaces Primitives

| Primitive | Usage |
|-----------|-------|
| Shard Groups | One worker per shard; each owns the traces it generates |
| Scatter/Gather | Broadcast a batch query to all workers (it does not split a payload), collect results |
| GenServer | Request-reply for assembly + sampling |
| Virtual Actor | Lazy activation for workers |
| Application Metrics | Compute/coordination tracking |

## Quick Start

```bash
./build.sh
./test.sh 8091 8094
./undeploy.sh
```

## Benchmarks

- **Basic run**: spans/sec, traces assembled, sampling stats, service graph edges
- **Strong scaling**: Fixed 10K spans, vary workers [2, 4, 8, 16]
- **Weak scaling**: Fixed spans/shard, grow total

## References

- [Go version](../../../go/apps/tracing_pipeline/) (when available)
- [Python version](../../../python/apps/tracing_pipeline/) (when available)
- [Architecture](../../../../docs/architecture.md)
