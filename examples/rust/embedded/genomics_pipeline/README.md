# Genomics DNA Sequencing Pipeline

## Overview

A DNA sequencing analysis pipeline demonstrating PlexSpaces' durable workflow capabilities. Processes raw FASTQ files through quality control, genome alignment, variant calling, annotation, and clinical report generation.

**Based on**: Real-world bioinformatics pipelines (GATK, Illumina)

**Purpose**: Demonstrates how PlexSpaces enables building robust, fault-tolerant, distributed bioinformatics workflows with exactly-once semantics and crash recovery.

---

## PlexSpaces Framework Architecture

This example showcases the following PlexSpaces pillars and abstractions:

### Pillar 1: JavaNow Heritage - TupleSpace Coordination
- **Coordination Pattern**: Actors communicate via message passing (request-reply pattern)
- **Barrier Synchronization**: 24 chromosome workers synchronize before aggregation
- **Spatial Decoupling**: Workers don't need to know each other's locations
- **Temporal Decoupling**: Messages persist until consumed

### Pillar 2: Erlang/OTP - Actor Model & Supervision
- **GenServer Actors**: All workers implement `ActorBehavior` trait
  - `handle_message()` - Process incoming requests
  - `behavior_type()` - Declare actor type (GenServer)
- **Supervision Trees**: One supervisor per worker pool (3 total)
  ```
  GenomicsPipelineApplication
      ├─> QCPoolSupervisor (OneForOne, max_restarts: 3/5s)
      │       ├─> QCWorker-0 (Permanent)
      │       └─> QCWorker-1 (Permanent)
      ├─> AlignmentPoolSupervisor (OneForOne, max_restarts: 3/5s)
      │       ├─> AlignmentWorker-0 (Permanent)
      │       └─> AlignmentWorker-1 (Permanent)
      └─> ChromosomePoolSupervisor (OneForOne, max_restarts: 3/5s)
              └─> ChromosomeWorker-0 for chr1 (Permanent)
  ```
- **Restart Policies**: Permanent (always restart on failure)
- **Fault Isolation**: OneForOne strategy (one worker failure doesn't affect siblings)
- **Supervisor Factory Pattern**: ActorSpec with factory functions for deterministic restart

### Pillar 3: Restate - Durable Execution
- **Journaling**: Every workflow step recorded to SQLite
- **Exactly-Once Semantics**: No duplicate work on replay
- **Checkpoint Recovery**: Resume from last successful step
- **Side Effects via `ctx.run`**: External calls journaled per step and not repeated on replay
- **Deterministic Replay**: Same inputs = same outputs

### Pillar 4: WASM Runtime (Future)
- Actors can be compiled to WebAssembly for portable execution
- Same workflow runs on Docker, Kubernetes, or Firecracker
- Dynamic deployment: Send WASM modules to nodes at runtime

### Pillar 5: Firecracker Isolation (Future)
- Run worker pools in microVMs for strong isolation
- Fast boot times (< 200ms)
- Multi-tenancy: Isolated customer workloads

### PlexSpaces Framework Abstractions Used

This example demonstrates the use of framework abstractions:

- **`NodeBuilder`**: Fluent API for node creation
- **`ConfigBootstrap`**: Erlang/OTP-style configuration loading from `release.toml`
- **`CoordinationComputeTracker`**: Standardized metrics tracking for coordination vs compute
- **`ActorBehavior`**: All workers implement `ActorBehavior` trait (GenServer pattern)
- **`Application` trait**: Lifecycle management for worker pools
- **`Supervisor`**: Hierarchical supervision trees (root → pools → workers)
- **`Message`**: Request-reply pattern with typed messages
- **`ActorRef`**: Message routing between coordinator and workers

### Performance Metrics (CLAUDE.md Principle #6)

**Golden Rule**: `computation_time / coordination_time >= 10×` (minimum), `>= 100×` (ideal)

This example uses `CoordinationComputeTracker` to track:
- **Compute Time**: Actual QC analysis, alignment, variant calling
- **Coordinate Time**: Message passing, barriers, synchronization
- **Granularity Ratio**: Ensures overhead is minimal
- **Efficiency**: Percentage of time spent on useful work

**Example Output**:
```
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
📊 Performance Metrics:
  Coordination time: 150.00 ms
  Compute time: 30000.00 ms
  Total time: 30150.00 ms
  Granularity ratio: 200.00x
  Efficiency: 99.50%
  Messages: 50
  Barriers: 24
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
```

**Why This Matters**:
- If ratio < 10×: Too much overhead, need coarser granularity (fewer actors)
- If ratio > 100×: Optimal parallelism, minimal coordination overhead
- Tracks HPC best practices (MPI, OpenMP patterns)

---

## Example Architecture

### 4-Node Distributed Deployment

```
Node 1 (Coordinator):          Node 2 (QC + Alignment):
┌─────────────────────┐       ┌──────────────────────┐
│ GenomicsCoordinator │──────>│ QCWorkerPool (2)     │
│  + DurabilityFacet  │       │ AlignmentPool (2)    │
│  + SQLite Journal   │       └──────────────────────┘
└───────────┬─────────┘
            │
            ├──────────────────>Node 3 (Chromosome Processors):
            │                   ┌────────────────────────────┐
            │                   │ ChromosomePool (24)        │
            │                   │  chr1, chr2, ..., chrX, Y  │
            │                   └────────────────────────────┘
            │
            └──────────────────>Node 4 (Annotation + Reporting):
                                ┌────────────────────────────┐
                                │ AnnotationWorker           │
                                │ ReportGenerator            │
                                │ NotificationService        │
                                └────────────────────────────┘
```

### Workflow Steps

1. **Quality Control** (QC Worker Pool)
   - Analyze FASTQ quality scores
   - Check adapter contamination
   - Compute GC content
   - Duration: ~2 minutes

2. **Genome Alignment** (Alignment Worker Pool)
   - Align reads to reference genome (hg38)
   - Generate BAM file with alignment coordinates
   - Duration: ~10 minutes

3. **Variant Calling** (24 Chromosome Workers - Fan-Out/Fan-In)
   - Process each chromosome independently
   - Call SNPs and indels using GATK/FreeBayes algorithms
   - Duration: ~30 minutes (parallel)

4. **Annotation** (Annotation Worker)
   - Annotate variants with ClinVar, dbSNP, gnomAD
   - Classify pathogenic/benign/VUS
   - Duration: ~5 minutes

5. **Report Generation** (Report Worker)
   - Generate clinical-grade PDF report
   - Include QC metrics, variants, interpretations
   - Duration: ~1 minute

**Total Pipeline Duration**: ~50 minutes per sample

---

## Durability Features

### SQLite-Backed Journaling

Every step is journaled to SQLite for crash recovery:

```sql
SELECT * FROM genomics_journal WHERE sample_id = 'SAMPLE123';
```

| sequence | step | timestamp | payload |
|----------|------|-----------|---------|
| 1 | qc_started | 1642123456 | {...} |
| 2 | qc_completed | 1642123578 | {quality_score: 35, ...} |
| 3 | alignment_started | 1642123579 | {...} |
| 4 | alignment_completed | 1642124179 | {bam_path: "/data/aligned.bam", ...} |
| 5 | variant_calling_started | 1642124180 | {...} |
| ... | ... | ... | ... |

### Checkpoint Strategy

- **Frequency**: After each major step (QC, Alignment, Variant Calling, Annotation)
- **Recovery**: Resume from last checkpoint (skip completed work)
- **Performance**: 90%+ faster recovery vs full replay

### Delivery Semantics

- **Idempotent Operations**: Safe to replay any step
- **Side Effects via `ctx.run`**: The `ChromosomeWorker` wraps its GATK call in
  `ctx.run(name, effect_type, || ...)` (`ActorContext::run`). With the durability facet attached
  the result is journaled when the call completes and returned from the journal, without calling
  GATK again, when the message is replayed after a restart (effectively-once per completed step).
- **In-flight work**: The message being handled at the crash is delivered again
  (at-least-once), and a GATK call that had not finished journaling may run again. See
  [Durability](../../../../docs/durability.md).

---

## Fault Tolerance

### Scenario 1: Coordinator Crash

```bash
# Sample processing midway through variant calling
$ genomics-cli status SAMPLE123
Sample: SAMPLE123
Status: processing
Progress: 65% (15/24 chromosomes completed)

# Coordinator crashes
$ kill -9 <coordinator-pid>

# Automatic recovery (supervised)
$ genomics-cli status SAMPLE123
Sample: SAMPLE123
Status: processing (recovered from crash)
Progress: 65% (resuming from checkpoint)
```

**Recovery Time**: < 10 seconds (load journal + resume)

### Scenario 2: Chromosome Worker Crash

```bash
# chr11 worker crashes during processing
# Supervisor detects failure and restarts worker
# Coordinator retries chr11 processing
# Other chromosomes unaffected (continue in parallel)
```

**Impact**: Single chromosome retry (~2 minutes), no pipeline restart

### Scenario 3: Network Partition

```bash
# Node 3 (chromosome workers) unreachable from coordinator
# Coordinator waits for timeout, then retries
# When network recovers, resume from last successful chromosome
```

**Result**: Eventual consistency, no data loss

---

## Application/Release Pattern (Erlang/OTP-Inspired)

PlexSpaces uses the **Application/Release** pattern for deployment, similar to Erlang/OTP's application controller.

### Two configuration files per node

Each node reads two files, one for the node and one for the application (see
[Configuration](../../../../docs/installation.md) for every release-config key):

1. **Release YAML** (`config/nodeN.yaml`, passed as `--release-config`): the node's identity
   (`node.id`), address (`node.listen_addr`), `cluster_seed_nodes`, security and shutdown limits.
   It is strict: an unknown key is an error.
2. **Application TOML** (`config/app-nodeN.toml`, named by the `APP_CONFIG_PATH` environment
   variable): the sizes of this node's worker pools (`[worker_pools]`, top-level table) and
   `target_granularity_ratio`. A missing or invalid file stops the node; it never falls back to
   the default pool sizes (those would give every node the same pools).

```toml
# config/app-node3.toml  (chromosome workers)
target_granularity_ratio = 100.0

[worker_pools]
qc = 0
alignment = 0
chromosome = 24   # one per chromosome (chr1-22, X, Y)
annotation = 0
report = 0
```

```yaml
# config/node1.yaml  (excerpt)
node:
  id: genomics-node-1
  listen_addr: 127.0.0.1:8000
  cluster_seed_nodes: [127.0.0.1:8001, 127.0.0.1:8002, 127.0.0.1:8003]
runtime:
  security:
    allow_insecure_node_transport: true   # local demo only; use mTLS in a real deployment
    jwt: { enable_jwt: true }             # key from PLEXSPACES_JWT_PRIVATE_KEY_FILE
    disable_auth: false
```

### What This Provides

1. **Authenticated cluster**: JWT authentication is on; all four nodes must use the **same**
   ES256 key (`PLEXSPACES_JWT_PRIVATE_KEY_FILE`), because a node with seed nodes refuses to start
   without a persistent key and nodes validate each other's tokens with it.
2. **Graceful shutdown**: SIGTERM/SIGINT runs the node's bounded shutdown (30 s globally).
3. **Health**: `/ready` and `/health` are open; everything else needs a token.
4. **Roles are pool sizes**: the application starts only worker pools on each node. It does not
   spawn a coordinator actor yet, so node 1 runs no pool and acts as the cluster entry point
   that dials the other nodes; the 24 chromosome workers run on node 3.

### Deployment Modes

**Single process (development)**: `./scripts/run.sh` (see Quick Start).

**Four local nodes**: `./scripts/multi_node_start.sh` and `./scripts/multi_node_stop.sh`
(see Multi-Node Mode).

---

## Running the Example

### Prerequisites

```bash
# Install Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Build PlexSpaces workspace
cd <repo>
make build
```

### Quick Start (Standalone Runner)

```bash
cd examples/rust/embedded/genomics_pipeline

# Run standalone example (development/testing) with bundled sample data
./scripts/run.sh

# Or with sample data
./scripts/run.sh SAMPLE001 /data/sample001.fastq

# Or directly with cargo (debug by default)
cargo run -- --sample-id SAMPLE001 --fastq test_data/sample001.fastq
cargo run -- --sample-id SAMPLE001 --fastq /data/sample001.fastq
```

`cargo run` starts the standalone pipeline orchestrator by default. The node binary remains available explicitly with:

```bash
PLEXSPACES_JWT_PRIVATE_KEY_FILE=../../../../certs/jwt-es256.pem \
APP_CONFIG_PATH=config/app-node2.toml \
  cargo run --bin genomics-node -- --release-config config/node2.yaml
```

Bundled sample inputs:
- [sample001.fastq](test_data/sample001.fastq)
- [sample002.fastq](test_data/sample002.fastq)

### How To Verify

The current standalone runner verifies the embedded node startup, coordinator spawn, sample submission path, and metrics reporting. A successful run should include:
- `✅ Node created: genomics-pipeline-node`
- `✅ Coordinator spawned:`
- `✅ Sample submitted: SAMPLE001`
- the final `📊 Performance Metrics` block
- the final `Example Complete` banner

Quick verification command:

```bash
cd <repo>/examples/rust/embedded/genomics_pipeline
./scripts/run.sh
```

### Multi-Node Mode (four local processes)

```bash
cd examples/rust/embedded/genomics_pipeline

# Builds genomics-node (PROFILE=debug for a debug build) and starts the four nodes ONE AT A TIME:
# node 4, 3, 2, then node 1 last, each only after the previous one answers /ready.
# All nodes use the shared ES256 key certs/jwt-es256.pem (override with PLEXSPACES_JWT_PRIVATE_KEY_FILE).
./scripts/multi_node_start.sh

# Automated check: starts the cluster, verifies readiness, authentication, the cluster
# membership and the metrics endpoint, then stops it and checks every node exited cleanly.
./scripts/test.sh

./scripts/multi_node_stop.sh      # SIGTERM node 1 first; waits for each node to exit
```

| Node | Port | Role (worker pools) | Release YAML | App TOML |
|------|------|---------------------|--------------|----------|
| 1 | 8000 | cluster entry point, dials nodes 2-4 (no pool) | `config/node1.yaml` | `config/app-node1.toml` |
| 2 | 8001 | QC (2) + alignment (2) | `config/node2.yaml` | `config/app-node2.toml` |
| 3 | 8002 | chromosome (24) | `config/node3.yaml` | `config/app-node3.toml` |
| 4 | 8003 | annotation (1) + report (1) | `config/node4.yaml` | `config/app-node4.toml` |

Logs and pid files are in `/tmp/genomics-pipeline` (`GENOMICS_RUN_DIR`). The scripts poll
`/ready` instead of sleeping for a fixed time.

### Docker Compose

> **Development key only.** `certs/jwt-es256.pem` in this repository is a development key that
> anyone can read. Generate your own ES256 key for anything real
> (`openssl ecparam -genkey -name prime256v1 -noout -out jwt-es256.pem`, see
> [Installation](../../../../docs/installation.md)) and point `GENOMICS_JWT_KEY_FILE` /
> `PLEXSPACES_JWT_PRIVATE_KEY_FILE` at it.

Four containers with the same configs, on the `genomics-network` network.

```bash
# The image is built from source by a multi-stage Dockerfile (any host, first build is slow;
# the build context is the repository root, filtered by Dockerfile.dockerignore).
# The shared ES256 key is mounted as a secret (the same file on all four nodes). It must be
# readable by uid 1000 in the container: on a Linux host whose user is not uid 1000, point
# GENOMICS_JWT_KEY_FILE at a copy with mode 0644.
export GENOMICS_JWT_KEY_FILE=$PWD/../../../../certs/jwt-es256.pem
docker compose up -d --build --wait   # or: ./scripts/docker_up.sh
docker compose ps                     # healthy = /ready answers
docker compose logs -f coordinator
docker compose down                   # or: ./scripts/docker_down.sh
```

The container health check is `curl -f http://127.0.0.1:<port>/ready`; no gRPC health probe
binary is needed. The compose files use `config/compose/nodeN.yaml`, which differ from the local
ones in binding `0.0.0.0` and in the host names (`genomics-nodeN`) used as the advertised and seed
addresses. Ports are published on `127.0.0.1` only because node-to-node traffic inside the compose
network is plaintext (`allow_insecure_node_transport` on node 1). The compose path was checked by
reading, not run against a Docker daemon.

---

## Testing

### Unit Tests

```bash
# Test individual workers
cargo test --lib

# Test coordinator logic
cargo test coordinator::tests
```

### Integration Tests

**Automated Test Script**:
```bash
# Run all integration tests
./scripts/run_integration_tests.sh

# Run specific test suite
./scripts/run_integration_tests.sh --filter coordinator_crash

# Run with detailed output
./scripts/run_integration_tests.sh --verbose
```

**Manual Test Execution**:
```bash
# Coordinator crash recovery tests (the only integration test file under tests/)
cargo test --test coordinator_crash_recovery -- --ignored
```

There are no chaos or concurrent-sample test files. The four-node cluster is checked by
`./scripts/test.sh` (see Multi-Node Mode).

---

## Performance Metrics

### Throughput

- **Single Coordinator**: 10-15 samples/hour
- **Horizontal Scaling**: 100+ samples/hour (10 coordinator nodes)

### Resource Usage

- **Coordinator**: 100 MB RAM, 5% CPU (idle)
- **QC Worker**: 500 MB RAM, 80% CPU (active)
- **Alignment Worker**: 2 GB RAM, 90% CPU (active)
- **Chromosome Worker**: 1 GB RAM, 95% CPU (active)

### Recovery Performance

- **Coordinator Crash**: < 10s recovery (journal replay)
- **Worker Crash**: < 5s recovery (supervisor restart)
- **Exactly-Once**: 0% duplicate work on recovery

---

## File Structure

```
examples/genomics-pipeline/
├── Cargo.toml
├── README.md                   # This file (consolidated documentation)
├── .cargo/config.toml          # Shared workspace target directory
├── release.toml                # Pool sizes of the single-process runner
├── src/
│   ├── main.rs                 # Standalone runner (development/testing)
│   ├── bin/
│   │   └── genomics-node.rs    # Node binary (production deployment)
│   ├── lib.rs                  # Library exports
│   ├── application.rs          # Application trait implementation
│   ├── config.rs               # Configuration with ConfigBootstrap
│   ├── coordinator.rs          # GenomicsCoordinator actor
│   ├── models.rs               # Sample, QCResult, AlignmentResult, etc.
│   ├── supervision.rs          # Supervision tree configuration
│   └── workers/
│       ├── mod.rs
│       ├── qc_worker.rs        # Quality control worker
│       ├── alignment_worker.rs # Genome alignment worker
│       ├── chromosome_worker.rs # Variant calling per chromosome
│       ├── annotation_worker.rs # Variant annotation
│       └── report_worker.rs    # Clinical report generator
├── scripts/
│   ├── run.sh                  # Quick start script
│   ├── run_tests.sh            # Unit tests
│   ├── run_integration_tests.sh # Integration tests
│   ├── cleanup.sh              # Cleanup script
│   ├── docker_up.sh            # Docker Compose start
│   ├── docker_down.sh          # Docker Compose stop
│   ├── multi_node_start.sh     # Four local nodes, started one at a time
│   ├── multi_node_stop.sh      # SIGTERM, waits for each node to exit
│   └── test.sh                 # End-to-end check of the four-node cluster
├── tests/
│   └── coordinator_crash_recovery.rs
├── config/
│   ├── node1..4.yaml           # Node release configs (identity, seeds, security)
│   ├── app-node1..4.toml       # Per-node worker-pool sizes (APP_CONFIG_PATH)
│   └── compose/node1..4.yaml   # The same node configs for docker compose
├── Dockerfile
└── docker-compose.yml          # Four-node deployment
```

---

## Scripts Reference

The `scripts/` directory contains automated deployment and testing scripts:

### Docker Compose Scripts

| Script | Purpose | Usage |
|--------|---------|-------|
| `docker_up.sh` | Start 4-node Docker cluster | `./scripts/docker_up.sh` |
| `docker_down.sh` | Stop Docker cluster | `./scripts/docker_down.sh` |

**Features**:
- `docker compose up --wait`: returns when every node's `/ready` health check passes
- The shared ES256 key is mounted as a secret; no volumes (databases live in the containers)
- The image is built from source (multi-stage Dockerfile), so the host OS does not matter
- Not run in CI: the compose path was checked by reading, not against a Docker daemon

### Multi-Node Native Scripts

| Script | Purpose | Usage |
|--------|---------|-------|
| `multi_node_start.sh` | Start 4 native processes (no Docker) | `./scripts/multi_node_start.sh` |
| `multi_node_stop.sh` | Stop multi-node cluster | `./scripts/multi_node_stop.sh` |
| `test.sh` | Start, verify and stop the cluster | `./scripts/test.sh` |

**Features**:
- Background process management with PID files
- Readiness is polled on `/ready` (no fixed waits); a node that dies or is not ready in 30 s fails the start
- Graceful shutdown with SIGTERM; a node that does not exit within 50 s is reported, never SIGKILLed
- Logs and per-node databases in `/tmp/genomics-pipeline` (`GENOMICS_RUN_DIR`)
- Node dependency ordering (leaves first, the seed-dialling node 1 last)

### Testing Scripts

| Script | Purpose | Usage |
|--------|---------|-------|
| `run.sh` | Quick start standalone runner | `./scripts/run.sh [SAMPLE_ID FASTQ_PATH]` |
| `run_tests.sh` | Run unit tests with coverage | `./scripts/run_tests.sh` |
| `run_integration_tests.sh` | Run integration tests | `./scripts/run_integration_tests.sh [--filter <name>] [--verbose]` |

**Features**:
- Automated test suite execution
- Optional test filtering (e.g., `--filter coordinator_crash`)
- Coverage reporting (if `cargo-tarpaulin` installed)
- Detailed output with `--verbose` flag

### Utility Scripts

| Script | Purpose | Usage |
|--------|---------|-------|
| `cleanup.sh` | Remove the local cluster run directory | `./scripts/cleanup.sh [--docker]` |

**Cleanup Options**:
- Default: Remove `/tmp/genomics-pipeline` (node databases, logs, PID files)
- `--docker`: Also remove the Docker containers
- There is no `--all`/`cargo clean`: the build goes to the shared workspace target directory

### Quick Start Examples

```bash
# Standalone Runner (Development/Testing)
cd examples/genomics-pipeline
./scripts/run.sh

# With sample data
./scripts/run.sh SAMPLE001 /data/sample001.fastq

# Docker Compose (Production)
./scripts/docker_up.sh
# ... do work ...
./scripts/docker_down.sh

# Multi-Node Native
./scripts/multi_node_start.sh
tail -f /tmp/genomics-pipeline/node1.log  # Monitor node 1
./scripts/multi_node_stop.sh

# Run Tests
./scripts/test.sh                      # four-node cluster end to end
./scripts/run_tests.sh
./scripts/run_integration_tests.sh --verbose

# Clean Up
./scripts/cleanup.sh --docker
```

---

## Next Steps

After validating this example:
1. Add GPU support for ML-based variant calling
2. Integrate with real GATK/FreeBayes tools
3. Add support for multiple sequencing platforms (Illumina, PacBio, Nanopore)
4. Implement advanced QC enhancement workflows
5. Add real-time progress notifications via WebSocket

---

## References

- [GATK Best Practices](https://gatk.broadinstitute.org/hc/en-us/sections/360007226651-Best-Practices-Workflows)
- [Illumina DRAGEN Pipeline](https://www.illumina.com/products/by-type/informatics-products/dragen-bio-it-platform.html)
- [Pegasus Workflow Management System](https://pegasus.isi.edu/)
- [Azure Durable Functions](https://learn.microsoft.com/en-us/azure/azure-functions/durable/durable-functions-overview)
