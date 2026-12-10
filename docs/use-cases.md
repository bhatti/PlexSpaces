# Use Cases

PlexSpaces excels at building scalable, fault-tolerant distributed systems. This document outlines the primary use cases and application patterns.


## Durable Workflows

Long-running business processes with automatic recovery:

- **Order Processing**: Validate → Payment → Ship → Confirm
- **Data Pipelines**: Extract → Transform → Load
- **Approval Workflows**: Multi-step approval processes
- **Saga Patterns**: Distributed transactions with compensation
- **Orchestration from actors and WASM guests**: an actor or guest `ask`s the workflow control
  actor (JSON `call` messages) to start, query, cancel, signal or resume executions in its own
  tenant, without gRPC; see [Workflow control actor](detailed-design.md#workflow-control-actor)

**Key Features**:
- Exactly-once execution
- Automatic recovery from failures
- Time-travel debugging
- Human-in-the-loop support

**Example**: See [Order Processing](../examples/rust/embedded/order_processing/) example.

## Stateful Microservices

Services that maintain state across requests:

- **Shopping Carts**: Per-user cart state
- **Game Sessions**: Player state and game logic
- **User Sessions**: Authentication and authorization state
- **Real-Time Collaboration**: Shared document state

**Key Features**:
- Automatic persistence
- Location transparency
- Fault tolerance
- Horizontal scaling

**Example**: See [WASM Calculator](../examples/rust/apps/calculator/) example.

## Distributed ML Workloads

Machine learning training and inference:

- **Parameter Servers**: Distributed model training
- **Data Parallelism**: Parallel data processing
- **Model Serving**: Distributed inference
- **Hyperparameter Tuning**: Parallel experiment execution

**Key Features**:
- Resource-aware scheduling
- Elastic worker pools (checkout/checkin via host pool API; see [Parameter sweep (migrating_merlin)](../examples/python/apps/migrating_merlin/README.md))
- Fault tolerance
- Checkpointing and recovery

**Examples**: [Parameter sweep (migrating_merlin)](../examples/python/apps/migrating_merlin/README.md) (Python, Go, TypeScript, Rust) — elastic pool + tuple space work queue; [Ray Comparison](../examples/python/apps/migrating_ray/) for Ray-style patterns.

## AI Agents and Workloads

Production AI agent systems with stateful, fault-tolerant, and multi-tenant execution:

- **Agentic RAG Pipelines**: Retrieve → Generate → Validate → Retry loops as durable workflows, with sharded indexing and guardrail validation
- **MCP Tool Calling**: Actors as Model Context Protocol (MCP) tool servers — tool discovery (`tools/list`), validated execution (`tools/call`), JSON-RPC 2.0 gateway with tenant isolation
- **Multi-Agent A2A Collaboration**: Orchestrator decomposes tasks, discovers specialist agents by capability, delegates via message passing, coordinates results via TupleSpace
- **Multi-Agent Coordination Patterns**: Ten coordination primitives — blackboard (TupleSpace Linda in/rd/out), scatter-gather, generator-verifier, pipeline, pub-sub (process groups), consensus/voting, dynamic task delegation, veto protocol, two-phase commit/barrier, capability discovery. Inspired by the METR/HuggingFace incident where ~1,200 agents self-organized via shared state
- **LLM Orchestration**: Prompt chaining, routing (classify → dispatch), reflection loops (generate → judge → refine), LLM-as-Judge quality gates, and Evol-Instruct prompt mutation
- **Parallel Inference**: Shard-group scatter-gather, elastic pool checkout/checkin, MPI collectives (broadcast, reduce, allreduce, barrier) for distributed model serving and training. Strong scaling benchmarks find the optimal shard count for a fixed workload; weak scaling benchmarks verify that adding capacity handles proportionally larger problems (ideal `Eff% ≈ 100%` at all shard counts)
- **Resource-Aware Inference**: Label-based model routing (GPU/memory tier), per-tenant budget enforcement, cost-aware tier selection with GenFSM budget state machine
- **Circuit Breakers**: GenFSM-based resilience for LLM call failures — closed/open/half-open with automatic recovery via `send_after`

**Key Features**:
- Actor-per-agent isolation — each agent has dedicated state, mailbox, and failure boundary
- `virtual_actor` facet — agents activate on demand, deactivate when idle (zero cost at rest)
- `durability` facet — agents survive node restarts with per-stage checkpointing
- `timer` facet — scheduled retries, heartbeats, circuit-breaker timeouts
- `metrics` facet — every agent interaction auto-instrumented in Prometheus
- All four behavior types: GenServer (stateful tools), GenEvent (fire-and-forget audit), GenFSM (quality/budget gates), WorkflowActor (durable orchestration)
- Multi-tenant JWT isolation — tenant namespace enforced at every `host.Ask()` boundary
- Polyglot — Python, Go, TypeScript, Rust agents on the same runtime

**Examples**:
- [parallel_ai_inference](../examples/python/apps/parallel_ai_inference/README.md) — all 4 parallelization mechanisms + MPI collectives (Python)
- [mcp_tool_server](../examples/python/apps/mcp_tool_server/README.md) — MCP tool discovery and execution (Python)
- [agentic_rag_pipeline](../examples/go/apps/agentic_rag_pipeline/README.md) — durable RAG with guardrails (Go)
- [a2a_multi_agent](../examples/go/apps/a2a_multi_agent/README.md) — multi-agent A2A collaboration (Go)
- [resource_aware_inference](../examples/go/apps/resource_aware_inference/README.md) — cost-aware model routing (Go)
- [llm_workflow_orchestrator](../examples/typescript/apps/llm_workflow_orchestrator/README.md) — prompt chaining, routing, reflection, LLM-as-Judge (TypeScript)
- [multi_agent_coordination](../examples/typescript/apps/multi_agent_coordination/README.md) — ten coordination patterns (blackboard, scatter-gather, generator-verifier, pipeline, pub-sub, voting, task delegation, veto, barrier, capability discovery) inspired by METR/HuggingFace incident (TypeScript + [Python](../examples/python/apps/multi_agent_coordination/README.md))


## Agent Harness and Eval Infrastructure

PlexSpaces provides the full infrastructure layer for production agent harness and eval — without touching model code. The key insight: **harness = agent − model** (loop control, tool calling, state, memory, coordination, durability).

- **OODA Loop Agents**: `@workflow_actor` + standalone `AgentLoop` class (observe/orient/decide/act helpers, token budget enforcement, suspend/resume) — structured loop without any model coupling
- **Durable Eval Pipelines**: `EvalRunnerActor` (Workflow) checkpoints each scored scenario — crash mid-suite, restart, already-scored scenarios skip; no re-burned tokens
- **Tool-Call Guardrails**: `SchemaValidationFacet` (priority 95) validates handler method input against JSON Schema (full draft-7 via `jsonschema` crate) before the actor sees them — invalid calls are short-circuited before DurabilityFacet journals them
- **Execution Trace Capture**: `ExecutionTraceFacet` (priority 85) captures ordered method-call steps with real wall-clock duration, exports `ExecutionTrace` to KV (`trace:{id}` + `trace_index:{actor_id}`) on completion — eval runner queries by actor_id
- **Parallel Eval Fan-out**: Spawn N AgentActors simultaneously, collect trajectories via TupleSpace blackboard, score in parallel
- **Regression Detection**: Compare trajectory scores across eval runs with configurable thresholds, step-level replay diff for diagnosis
- **Human-in-the-Loop**: `ApprovalGateActor` (GenFSM) provides durable wait — agent suspends, gate waits for days, resumes on signal
- **Benchmark Harness Configs**: BenchmarkActor fans out N `EvalRunnerActors` with different harness configs (token budget, max iterations, tool sets), produces comparison table

**Key Features**:
- `AgentLoop` standalone class — works with `@workflow_actor`, provides OODA step tracking, token budget, suspend/resume (no class injection)
- `SchemaValidationFacet` — full JSON Schema draft-7 validation at priority 95 (before durability), method-keyed, fails loudly on bad schema at deploy time
- `ExecutionTraceFacet` — ordered step capture at priority 85, exports to persistent KV (`trace:{id}`), bounded by max_steps/max_retained_traces
- Three improvement layers: Memory (cheapest) → Harness (most flexible) → Model (most expensive)
- Supervision trees — agent crashes → restart just that one, orchestrator keeps running
- Same runtime for production and eval — no separate eval infrastructure to maintain

**Examples**:
- [minipi](../examples/python/apps/minipi/README.md) — full harness + eval pipeline (Python)


## Event Processing

Real-time stream processing with exactly-once semantics:

- **Event Sourcing**: Complete audit trail
- **CQRS**: Command/Query separation
- **Stream Processing**: Real-time data transformation
- **Event-Driven Architecture**: Reactive systems

**Key Features**:
- Exactly-once processing
- Event replay
- Backpressure handling
- Scalable processing

**Example**: See [GenEvent Behavior](../examples/python/apps/audit_log/) example.

## Game Servers

Stateful game sessions with automatic migration:

- **Multiplayer Games**: Player state synchronization
- **Game Sessions**: Match state management
- **Leaderboards**: Real-time ranking updates
- **Inventory Systems**: Player item management

**Key Features**:
- Stateful actors per player/session
- Automatic migration for load balancing
- Fault tolerance (no lost progress)
- Low latency messaging

**Example**: See [Cloudflare Workers Comparison](../examples/go/apps/migrating_cloudflare_workers/) example.

## Edge Computing

Deploy actors to edge locations with automatic synchronization:

- **CDN Logic**: Edge-side computation
- **IoT Coordination**: Device state management
- **Geographic Distribution**: Low-latency regional processing
- **Offline-First**: Sync when online

**Key Features**:
- Edge deployment
- Automatic synchronization
- Conflict resolution
- Low latency

## Flow Control and Backpressure

Production flow control without shared infrastructure (no Kafka, no load balancer):

- **Thundering Herd Protection**: Admission control + AIMD concurrency prevents mass reconnection storms from overwhelming leader actors
- **Wave-Based Deployment**: Rolling config/firmware updates with per-wave backpressure — config servers reject excess requests, outbox relay backs off and retries
- **Heartbeat Coalescing**: OVERWRITE conflict resolution with idempotency keys — only the latest heartbeat survives in the queue, eliminating stale data
- **Telemetry Fast-Path**: Fire-and-forget `tell()` for happy path, automatic outbox fallback when receivers are at capacity
- **Reliable Offline Delivery**: SQLite-backed outbox channel with `send_at` deferred redelivery, `delivery_count` persistence across restarts, and dead letter queue for poison messages

**Key Features**:
- **Bounded mailbox** — backpressure at enqueue: `tell()` returns `MailboxFull` when receiver can't keep up → mapped to `DeliveryError::Capacity` → AIMD multiplicative decrease
- `ConcurrencyLimiter` — standalone AIMD algorithm (TCP-style congestion control); use directly for custom outbound throttling scenarios
- `OutboxRelay` — DB-backed store-and-forward with real exponential backoff via `send_at` timestamps
- `PartitionedOutboxRelay` — hash-routed scale-out for million-target scenarios
- OVERWRITE conflict resolution — last-write-wins for transient data (heartbeats, status updates)
- Dead letter queue — poison message quarantine after max retry attempts
- `tell_reliable()` — store-and-forward: tries direct `tell()` first, falls back to outbox channel on failure (SDK: `plexspaces_sdk::tell_reliable()`)
- `outbox_limiter(&ctx, &config)` / `default_outbox_limiter(&ctx)` — SDK helpers for per-tenant-scope AIMD limiters

**Examples**:
- [job_queue](../examples/rust/embedded/job_queue/README.md) — all 5 flow control use cases in Rust embedded (UC1-UC5)
- [job_queue_outbox (Go)](../examples/go/apps/job_queue_outbox/README.md) — AIMD-controlled outbox dispatch with UC1-UC5
- [job_queue_outbox (Python)](../examples/python/apps/job_queue_outbox/README.md) — same patterns in Python WASM
- [job_queue_outbox (TypeScript)](../examples/typescript/apps/job_queue_outbox/README.md) — same patterns in TypeScript WASM

**Documentation**:
- [Architecture: Outbox & Flow Control](architecture.md#outbox--flow-control) — system design
- [Detailed Design: Flow Control](detailed-design.md#flow-control-tuning-guide) — implementation details

## FaaS Platforms

Build serverless platforms with durable execution:

- **HTTP-Based Invocation**: Invoke actors via `AskReply` and `SendMessage` over REST paths such as `GET /api/v1/actors/{namespace}/{actor_type}` and `POST /api/v1/actors/{namespace}/{actor_type}`
- **AWS Lambda Integration**: Ready for AWS Lambda Function URLs and API Gateway
- **Serverless Functions**: Treat actors as serverless functions with automatic scaling
- **Multi-Tenant Isolation**: Built-in tenant-based access control
- **Load Balancing**: Automatic load distribution across actor instances

**Key Features**:
- FaaS-style HTTP invocation with explicit ask and tell endpoints
- AWS Lambda Function URL support
- API Gateway integration
- Automatic actor discovery by type
- Random load balancing when multiple actors exist
- Tenant isolation with JWT authentication

**Example**: See [Webhook Handler](../examples/rust/embedded/webhook_handler/) example.

**Documentation**:
- [Concepts: FaaS-Style Invocation](concepts.md#faas-style-invocation) - Core concepts
- [Architecture: FaaS Invocation](architecture.md#faas-invocation) - System design
- [Detailed Design: AskReply and SendMessage Services](detailed-design.md#askreply-and-sendmessage-services) - Implementation details

- **Function Orchestration**: Multi-function workflows
- **Stateful Functions**: Functions with memory
- **Long-Running Functions**: Beyond typical timeout limits
- **Function Composition**: Complex function pipelines

**Key Features**:
- Durable execution
- Automatic scaling
- Pay-per-use
- Multi-language support

**Example**: See [Azure Durable Functions Comparison](../examples/typescript/apps/migrating_azure_durable_functions/) example.

## Scientific Computing

HPC workflows and simulations:

- **Workflow Orchestration**: Multi-step scientific pipelines
- **Distributed Simulations**: Parallel physics simulations
- **Data Processing**: Large-scale data analysis
- **ML Training**: Distributed model training

**Key Features**:
- Workflow orchestration
- Resource scheduling
- Checkpointing
- Fault tolerance

**Example**: See [Merlin Comparison](../examples/python/apps/migrating_merlin/) and [eFlows4HPC Comparison](../examples/python/apps/migrating_eflows4hpc/) examples.

## Microservice Orchestration

Coordinate multiple microservices:

- **Service Mesh**: Inter-service communication
- **Circuit Breakers**: Fault tolerance patterns
- **Load Balancing**: Request distribution
- **Service Discovery**: Dynamic service location

**Key Features**:
- Service coordination
- Fault tolerance
- Load balancing
- Health monitoring

**Example**: See [Dapr Comparison](../examples/go/apps/migrating_dapr/) example.

## Real-Time Systems

Low-latency real-time applications:

- **Chat Systems**: Real-time messaging
- **Collaboration Tools**: Shared state synchronization
- **Live Updates**: Real-time data streaming
- **Gaming**: Low-latency game state

**Key Features**:
- Low latency messaging
- Real-time synchronization
- WebSocket support
- Pub/sub patterns

**Key Features**:
- Multiple backends: InMemory, Redis, Kafka, SQLite, NATS, UDP
- ACK/NACK semantics for reliable processing
- Dead Letter Queue (DLQ) for poisonous messages
- Graceful shutdown for non-memory channels
- Message recovery on restart
- UDP multicast for low-latency cluster messaging

**Example**: See [Channel Examples](../examples/rust/embedded/csp_channels/) example.

## Comparison with Other Solutions

| Use Case | Traditional Solution | PlexSpaces Advantage |
|----------|---------------------|---------------------|
| AI Agents / MCP | LangChain, AutoGen, standalone MCP servers | Stateful agents, durable workflows, multi-tenancy, MPI collectives, polyglot — all in one framework |
| LLM Orchestration | LangGraph, Temporal | Four behavior types (GenServer/GenEvent/GenFSM/Workflow) composable via config; per-stage checkpointing |
| Parallel Inference | Ray, Triton | Native MPI collectives, shard-group scatter-gather (strong + weak scaling), elastic pool |
| Distributed Training | Horovod, PyTorch DDP | Ring AllReduce native, parameter server built-in, no separate training cluster |
| Workflows | Temporal, AWS Step Functions | Unified with actors, better integration |
| Stateful Services | Redis, Memcached | Automatic persistence, fault tolerance |
| ML Workloads | Ray, Spark | Better resource scheduling, fault tolerance |
| Event Processing | Kafka, Pulsar | Exactly-once built-in, simpler model |
| Game Servers | Custom solutions | Automatic migration, fault tolerance |
| Edge Computing | Cloudflare Workers | Better state management, synchronization |
| FAAS | AWS Lambda, Azure Functions | Durable execution, longer timeouts |
| Scientific Computing | Slurm, HTCondor | Better workflow orchestration, fault tolerance |
| Log Pipelines | Vector, Fluentd | Actor-per-stage state, shard groups for parallel pipeline workers, same model as ML/workflow pipelines. See [log_pipeline examples](../examples/README.md). |
| Metrics Aggregation | Datadog Agent, CloudWatch, Prometheus | Window aggregation + cascading rollup + anomaly detection as actors, hash-partitioned shards for scale. See [metrics_aggregation examples](../examples/README.md). |
| Distributed Tracing | Jaeger, Zipkin, Datadog APM | Trace assembly with out-of-order spans, tail-based sampling, service graph — all as actors with durable state. See [tracing_pipeline examples](../examples/README.md). |
| Federated Learning | Flower, PySyft, FATE | Aggregator + client actors, FedAvg with differential privacy, gradient clipping — no external ML framework required. See [federated_learning examples](../examples/README.md). |
| Feature Stores | Feast, Tecton, SageMaker Feature Store | Versioned KV with consistent-hash routing, LRU cache, low-latency serving — all as shard-group actors. See [feature_store examples](../examples/README.md). |
| LLM Serving | Ray Serve, vLLM, TGI | Model tier actors, cost-aware routing, dynamic batching, health supervision — actors compose fault tolerance with serving. See [llm_serving examples](../examples/README.md). |
| CDC Pipelines | Debezium, Maxwell, AWS DMS | WAL event actors with LSN tracking, transformation, fan-out to multiple sinks — integrated with same actor framework as ML and observability. See [cdc_pipeline examples](../examples/README.md). |

## Getting Started

- [Getting Started Guide](getting-started.md): Learn the basics
- [Concepts Guide](concepts.md): Understand core concepts
- [Examples](../examples/README.md): Explore example applications
- [Architecture](architecture.md): Understand the system design
