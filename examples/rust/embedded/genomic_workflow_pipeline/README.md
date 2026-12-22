# Genomic Workflow Pipeline Example

## Overview

A simplified example demonstrating PlexSpaces **workflow orchestration** with a genomic analysis pipeline. This example showcases:

- **Workflow Definition**: Multi-step pipeline with typed configurations
- **Workflow Execution**: Real processing with simulated genomic operations
- **ConfigBootstrap**: Erlang/OTP-style configuration loading
- **NodeBuilder**: Unified embedded startup using the same release-config, migration, and service initialization path as the server
- **CoordinationComputeTracker**: Standardized metrics for tracking coordination vs compute
- **Durability**: Workflow state persistence via journaling (via SqlWorkflowStorage)
- **🔄 Automated Recovery**: Auto-recovery of interrupted workflows on node startup
- **💾 Multi-Database Support**: SQLite (testing/embedded) and PostgreSQL (production)

**Key Difference from genomics-pipeline**: This example uses the `plexspaces-workflow` crate to define and execute workflows, while the genomics-pipeline example uses actors directly with supervision trees.

## What This Demonstrates

### PlexSpaces Workflow Features
- ✅ **Workflow Definition**: Multi-step pipeline with typed configurations
- ✅ **Workflow Execution**: Real processing with simulated genomic operations
- ✅ **Workflow Storage**: File- or DB-backed storage for definitions and execution metadata
- ✅ **Metrics Tracking**: Compute vs coordinate overhead measurement

### CLAUDE.md Principle #6: Granularity vs Communication Cost
- ✅ **Metrics Tracking**: Compute vs coordinate overhead measurement
- ✅ **Granularity Ratio**: `compute_time / coordinate_time` calculation
- ✅ **Performance Evaluation**: Compares against 100× target ratio
- ✅ **Efficiency Metrics**: Shows overhead percentage

### Pipeline Steps
1. **Quality Control (QC)**: Filter low-quality sequence reads
2. **Genome Alignment**: Map reads to reference genome (hg38)
3. **Variant Calling**: Identify genetic variations

## Architecture

### Standalone Runner
The example uses a standalone runner (`main.rs`) that:
- Accepts number of reads as CLI argument
- Loads configuration via `ConfigBootstrap`
- Starts an embedded node with `build_started()` and `with_shared_db_connection_string(...)`
- Creates workflow definition with 3 steps
- Executes pipeline steps directly (simplified for demonstration)
- Tracks metrics using `CoordinationComputeTracker`
- Saves results to `pipeline_results.json`

### Actors (Optional)
The example includes actor implementations (`ActorBehavior`) that can be used for node-based deployment:
- `QcActorBehavior`: Quality control processing
- `AlignmentActorBehavior`: Genome alignment
- `VariantCallingActorBehavior`: Variant calling

These actors are available for integration with node-managed deployments in production.

## Running the Example

### Quick Start

```bash
# From example directory
cd examples/rust/embedded/genomic_workflow_pipeline

# Run with default 1000 reads
./scripts/run.sh

# Or specify number of reads
./scripts/run.sh 5000

# Or use cargo directly (debug by default)
cargo run -- 1000
```

### Workflow Recovery & Auto-Recovery

The example showcases **robust workflow recovery** with automated recovery on startup. See the `scripts/` directory (`test_recovery.sh`, `test_auto_recovery.sh`, `validate_recovery.sh`) for runnable recovery scenarios.

#### Manual Recovery

```bash
# Start a workflow (saves execution ID to last_execution_id.txt)
cargo run -- 1000

# If interrupted, resume using the execution ID
cargo run -- --resume <execution_id>

# Or resume using the saved execution ID
EXEC_ID=$(cat last_execution_id.txt)
cargo run -- --resume $EXEC_ID
```

#### Automated Recovery on Startup

```bash
# Enable auto-recovery to automatically resume interrupted workflows
cargo run -- --auto-recover 1000

# Auto-recovery runs stale scans of the node's WorkflowRunner (`scan_once` needs the cross-tenant
# `RecoveryScope` proof, which `recover_on_startup` builds), each followed by a wait until the
# resumed workflows ended, and REPEATS until a scan claims nothing (one scan claims at most 16
# executions by default; at most 100 rounds). Each scan will:
# 1. Find RUNNING/PENDING workflows whose owner stopped heartbeating (a dead node, or this
#    node's previous run), in every tenant and namespace of the storage
# 2. Atomically claim them (claim_stale_execution: one node wins), then resume them with the
#    executor heartbeat, as many as the runner has free resume capacity
# 3. Leave workflows owned by nodes that are still alive alone; a workflow taken over too often
#    (default 5 times, with a growing wait between takeovers) is failed, not resumed again
# The scan interval and heartbeat interval come from `RunnerConfig::defaults_for(threshold)`.
```

#### Database Support

The example supports both SQLite and PostgreSQL:

```bash
# SQLite (default, for testing/embedded)
cargo run -- --storage workflow.db 1000

# PostgreSQL (for production multi-node deployments)
cargo run -- --storage "postgresql://user:pass@localhost/workflow_db" 1000
```

**How Recovery Works:**
1. **Unified Node Startup**: The example starts an embedded node with `NodeBuilder::build_started()` and `with_shared_db_connection_string(...)`, so release config loading, unified migrations, and service initialization happen before workflow execution begins.
2. **Persistent Storage**: Workflow state is saved to database (SQLite or PostgreSQL)
   - SQLite: File-based storage (default: `workflow.db`)
   - PostgreSQL: Connection string for multi-node deployments
   - Falls back to in-memory storage if database creation fails
3. **Execution State**: Each workflow execution has:
   - Unique execution ID
   - Status (PENDING, RUNNING, COMPLETED, FAILED)
   - Version (for optimistic locking)
   - Node ownership (for multi-node recovery)
   - Heartbeat (for health monitoring)
4. **Resume Capability**: Use `--resume <execution_id>` to continue from the last checkpoint
   - Checks execution status and resumes if in RUNNING/PENDING state
   - Uses `WorkflowExecutor::execute_from_state()` to continue execution: steps the history
     records as COMPLETED are skipped, the step that was in flight runs again as the next attempt
     (at-least-once, so its side effects must be idempotent)
5. **Auto-Recovery**: Use `--auto-recover` to automatically resume interrupted workflows on startup
   - Finds all RUNNING/PENDING workflows
   - Claims stale workflows (no heartbeat within the threshold) in one conditional write that
     checks staleness and changes the owner, so only one recovering node wins
   - Resumes the workflows it owns or has claimed automatically

**Recovery Scenarios:**
- **Node Crash**: Workflow state persists in database, resume with `--resume <execution_id>`
- **Interrupted Execution**: Execution ID saved to `last_execution_id.txt` for easy recovery
- **Failed Workflow**: Failed workflows can be restarted (new execution) or investigated
- **Completed Workflow**: Resuming a completed workflow shows completion status

**Recovery Implementation:**
- Uses node startup to run unified migrations before opening `SqlWorkflowStorage::new_file()` or `SqlWorkflowStorage::new_postgres()`
- `WorkflowExecutor::execute_from_state()` resumes from the last completed step (the plain
  `--resume` path of this single-process tool); everything else goes through the library's
  `WorkflowRunner` (`plexspaces_workflow`): `start_new_execution` is `runner.start(..)` followed by
  `runner.wait_until_idle()`, the executor keeps the heartbeat fresh and stops a run if another
  node takes it over
- `recovery.rs` is now a thin wrapper: `recover_on_startup()` is one `runner.scan_once()` plus the
  wait, `release_on_shutdown()` is `runner.stop_and_release(..)` (abort the runs, join them, then
  release the node's executions so another node claims them at once; `main` calls it at the end)
- Execution state tracked in `workflow_executions` table with version and heartbeat
- Step execution history preserved for debugging
- The stale scan is the one cross-tenant read (`RecoveryScope`, built from the system scope by the
  runner); each stale execution comes back with a context for its own tenant and namespace,
  which the claim and the resume use. It is node-wide, no longer limited to this example's scope
- The scan reads a bounded page at a time and claims only as many executions as the runner has
  free resume capacity; executions of live owners are never claimed. `RecoveryReport` counts what
  the scan claimed, lost to another node or failed
- The conditional claim prevents race conditions in multi-node deployments
- What moved out of this file into the library: the page loops over owned and stale executions,
  the claim/resume/report helpers and the shutdown release. Kept (deletion candidates): the
  public `update_heartbeats()`, which duplicates the executor's heartbeat, and
  `check_stale_workflows()`, the health check

### Recovery Best Practices

This implementation follows best practices from **Temporal** and **AWS Step Functions**:

#### Key Principles

1. **Durable Execution**: Workflows are "crash-proof" - state is persisted before each step
2. **Auto-Recovery on Startup**: Node/app queries for RUNNING/PENDING workflows on startup and automatically resumes them
3. **Optimistic Locking**: Version-based concurrency control prevents race conditions
4. **Node Ownership**: Each workflow owned by exactly one node at a time
5. **Health Monitoring**: Heartbeat-based detection of stale/dead nodes

#### Recovery Flow

1. **Find Interrupted Workflows**: Query for RUNNING/PENDING workflows of the configured scope
2. **Claim Ownership**: Take over stale ones with `claim_stale_execution` (atomic: stale check and owner change in one write)
3. **Recover Workflow**: Resume from last checkpoint using `WorkflowExecutor::execute_from_state()`

#### Recovery Scenarios

- **Normal Node Restart (Same node-id)**: Finds workflows owned by this node-id; fresh ones are heartbeated and resumed, silent ones are claimed again and resumed
- **Node-ID Changed**: The old node-id stops heartbeating, so its workflows become stale and are claimed by the new node-id
- **Dead Node Recovery**: Finds stale workflows (no heartbeat in X minutes), claims ownership, recovers
- **Concurrent Recovery (Multi-Node)**: The conditional claim lets only one node win; the others see a conflict and skip the workflow

#### Testing Recovery

**Manual Testing:**
```bash
# 1. Start workflow
cargo run -- 1000

# 2. Kill process (simulate crash)
kill -9 <pid>

# 3. Resume workflow
EXEC_ID=$(cat last_execution_id.txt)
cargo run -- --resume $EXEC_ID
```

**Automated Testing:**
```bash
# Run recovery validation script
./scripts/validate_recovery.sh

# Test auto-recovery
./scripts/test_auto_recovery.sh
```

**Database Inspection:**
```bash
# List all executions (if sqlite3 available)
sqlite3 workflow.db "SELECT execution_id, status, created_at FROM workflow_executions ORDER BY created_at DESC;"

# Find RUNNING workflows (for recovery)
sqlite3 workflow.db "SELECT execution_id, status, updated_at FROM workflow_executions WHERE status = 'RUNNING';"
```

### Configuration

Configuration is loaded via `ConfigBootstrap` from:
1. Environment variables (highest precedence)
2. `release.toml` file
3. Default values (lowest precedence)

Example `release.toml`:
```toml
[genomic_pipeline]
target_granularity_ratio = 100.0

[genomic_pipeline.node]
id = "genomic-pipeline-node"
listen_address = "0.0.0.0:9000"
```

### Expected Output

```
╔════════════════════════════════════════════════════════════╗
║    PlexSpaces Genomic Workflow Pipeline (With Metrics)    ║
╚════════════════════════════════════════════════════════════╝

📋 Configuration:
   Total reads: 1000
   Target ratio: 100× (compute/coordinate)

✓ Workflow definition created with 3 steps

✓ Generating 1000 test reads...
✓ Running QC...
✓ Running Alignment...
✓ Running Variant Calling...

━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
                    PIPELINE RESULTS
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

Throughput:
  Total reads:        1000
  QC passed:          950 (95.0%)
  Variants called:    850

Performance Metrics (CLAUDE.md Principle #6):
  ┌─────────────────────┬──────────┐
  │ Metric              │ Value    │
  ├─────────────────────┼──────────┤
  │ Compute Time        │      80ms │
  │ Coordinate Time     │       3ms │
  │ Total Time          │      83ms │
  ├─────────────────────┼──────────┤
  │ Granularity Ratio   │    26.7× │
  │ Efficiency          │   96.4% │
  └─────────────────────┴──────────┘

  Status:             ⚠  ACCEPTABLE
  Throughput:         11,743 reads/second

✓ Results saved to pipeline_results.json
```

## Code Structure

```
genomic-workflow-pipeline/
├── src/
│   ├── main.rs              # Standalone workflow runner
│   ├── config.rs            # Configuration using ConfigBootstrap
│   ├── types.rs             # Data structures (SequenceRead, QCResult, etc.)
│   ├── processor.rs         # Simulated genomic operations
│   ├── actors/              # Actor behaviors (optional, for node deployment)
│   │   ├── qc_actor.rs
│   │   ├── alignment_actor.rs
│   │   └── variant_calling_actor.rs
│   └── application.rs       # Application trait (for node deployment)
├── scripts/
│   ├── run.sh                # Build and run once (NUM_READS)
│   ├── test_basic.sh         # 10-read run into workflow.db, checks execution id and db file
│   ├── test_recovery.sh      # Run, then resume by execution id
│   ├── validate_recovery.sh  # Normal run, resume completed, resume unknown id
│   ├── test_auto_recovery.sh # Simulated crash (row set RUNNING) then --auto-recover
│   ├── test_local.sh         # Run without Docker, print result metrics
│   ├── test_docker.sh        # Single-container Docker run (Dockerfile path needs fixing)
│   └── test_multinode.sh     # Four-worker docker-compose cluster, aggregated metrics
├── release.toml             # Configuration file
└── README.md                # This file
```

## Framework Abstractions Used

This example demonstrates the use of:

1. **ConfigBootstrap**: Erlang/OTP-style configuration loading
   ```rust
   let config: GenomicPipelineConfig = ConfigBootstrap::load().unwrap_or_default();
   ```

2. **NodeBuilder**: Shared embedded startup path for release config, migrations, services, and runtime
   ```rust
   let node = NodeBuilder::new("genomic-pipeline-node")
       .with_shared_db_connection_string("workflow.db")
       .build_started()
       .await;
   ```

3. **CoordinationComputeTracker**: Standardized metrics tracking
   ```rust
   let mut metrics_tracker = CoordinationComputeTracker::new("genomic-pipeline".to_string());
   metrics_tracker.start_coordinate();
   // ... do work ...
   metrics_tracker.end_coordinate();
   let metrics = metrics_tracker.finalize();
   ```

4. **SqlWorkflowStorage** (behind `Arc<dyn WorkflowStorage>`): Workflow definition and execution metadata storage
   ```rust
   let storage: Arc<dyn WorkflowStorage> = Arc::new(SqlWorkflowStorage::new_in_memory().await?);
   storage.save_definition(&definition).await?;
   ```

5. **ActorBehavior**: Actor implementations for node-based deployment
   ```rust
   impl ActorBehavior for QcActorBehavior {
       async fn handle_message(&mut self, ctx: &ActorContext, msg: Message) -> Result<(), BehaviorError> {
           // Process message
       }
   }
   ```

## Testing

```bash
# Run unit tests
cargo test

# Run with different read counts
./scripts/run.sh 1000
./scripts/run.sh 5000
./scripts/run.sh 10000

# Test recovery functionality
./scripts/test_recovery.sh
./scripts/validate_recovery.sh
./scripts/test_auto_recovery.sh
```

## Notes

- **Workflow Execution**: Uses `WorkflowExecutor` to execute workflow definitions with proper state management
- **Durability & Recovery**: 
  - Workflow state persisted to SQLite database (`workflow.db` by default)
  - Falls back to in-memory storage if file creation fails
  - Resume interrupted workflows with `--resume <execution_id>`
  - Execution IDs saved to `last_execution_id.txt` for easy recovery
- **Metrics**: Tracks coordination vs compute metrics to demonstrate CLAUDE.md Principle #6 (Granularity vs Communication Cost)
- **Actors**: Actor implementations (`ActorBehavior`) provided for node-based deployment but not used in standalone runner
- **Storage**: Uses node-managed startup to prepare the shared database before `SqlWorkflowStorage::new_file()` / `SqlWorkflowStorage::new_postgres()` are used for persistence and recovery

## Related Examples

- `genomics-pipeline`: Similar example using actors directly with supervision trees
- `order-processing`: Complex workflow orchestration example
- `finance-risk`: Worker pool pattern with workflow coordination

## See also

[Getting started](../../../../docs/getting-started.md) · [SDK](../../../../docs/sdk.md) · [Actor system](../../../../docs/actor-system.md) · [Message routing and shard groups](../../../../docs/message-routing.md) · [Durability and workflows](../../../../docs/durability.md)
