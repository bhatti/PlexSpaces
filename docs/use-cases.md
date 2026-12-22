# PlexSpaces Use Cases

Pick the closest use case, see which framework features it uses, then open a working example.
Every example path below exists in this repo. Terms are in [concepts](concepts.md). Recipes are in [usage](usage.md).
Language folders: `examples/rust/embedded` (Rust, runs in-process), `examples/rust/apps`, `examples/go/apps`, `examples/python/apps`, `examples/typescript/apps` (WASM, deployed to a node). The index is [examples/README.md](../examples/README.md).

## Contents

1. [How to choose](#1-how-to-choose)
2. [AI agents and LLM automation](#2-ai-agents-and-llm-automation)
3. [Distributed applications](#3-distributed-applications)
4. [Data and compute pipelines](#4-data-and-compute-pipelines)
5. [Migration guides from other systems](#5-migration-guides-from-other-systems)
6. [Limits](#6-limits)

---

## 1. How to choose

| Your problem | Start with | Why |
|---|---|---|
| One object per user, order, agent or device | Actor, virtual actor | Private state, no locks, idle ones leave memory |
| Must survive crashes, no repeated work | `durability` facet, workflow | Journal and checkpoints, replay skips finished steps |
| Many workers share a queue | TupleSpace or channel | Writers and readers need not know each other |
| Same query on many data slices | Shard group | Scatter-gather, reduce, barrier |
| Scheduled or delayed work | `timer`, `reminder` facets | Reminders are durable, timers are not |
| Clients in Go, Python, TypeScript | WASM actors | Same runtime, same facets |
| HTTP in front of actors | REST route `/api/v1/actors/...` | GET asks, POST tells |

---

## 2. AI agents and LLM automation

An agent is an actor: it keeps its own history in state, receives tasks as messages, and calls an LLM or a tool through outbound HTTP (a named service link). The framework does not call a model for you. It provides everything around the model: the loop, memory, tools, coordination, retries, budgets and crash recovery. LLM calls go through `host.http` / service links (see [services](services.md)), so the node controls which endpoints a guest may reach.

| Need | Feature | Example |
|---|---|---|
| One conversational agent with history and a periodic summary | Actor, key-value store for history, durable alarm | [chat_agent (Go)](../examples/go/apps/chat_agent/README.md), [Python](../examples/python/apps/chat_agent/README.md), [TypeScript](../examples/typescript/apps/chat_agent/README.md), [Rust](../examples/rust/apps/chat_agent/README.md) |
| Prompt chaining, routing, reflection, LLM-as-judge | GenServer actors composed as stages | [llm_workflow_orchestrator (TypeScript)](../examples/typescript/apps/llm_workflow_orchestrator/README.md) |
| Retrieve, generate, validate, retry with guardrails | Workflow actor, shard groups for indexing | [agentic_rag_pipeline (Go)](../examples/go/apps/agentic_rag_pipeline/README.md), [data_lake_rag (Go)](../examples/go/apps/data_lake_rag/README.md) |
| Agents that find each other and split a task | Process groups, TupleSpace, message passing | [a2a_multi_agent (Go)](../examples/go/apps/a2a_multi_agent/README.md) |
| Ten coordination patterns: blackboard, scatter-gather, voting, pipeline, barrier | TupleSpace, process groups, shard groups | [multi_agent_coordination (Python)](../examples/python/apps/multi_agent_coordination/README.md), [TypeScript](../examples/typescript/apps/multi_agent_coordination/README.md) |
| Tool server for models (MCP style: list tools, call tool) | Actors as tools, tenant isolation, structured errors that don't crash the registry | [mcp_tool_server (Python)](../examples/python/apps/mcp_tool_server/README.md) |
| Whole agent frameworks built from actors | Actors for routing, tools, memory | [miniclaw (Go)](../examples/go/apps/miniclaw/README.md), [minihermes (Go)](../examples/go/apps/minihermes/README.md) |
| Agent harness and evals: checkpoint each scored scenario, trace runs, compare scores | Workflow, `execution_trace` and `schema_validation` facets | [minipi (Python)](../examples/python/apps/minipi/README.md), [Go](../examples/go/apps/minipi/README.md), [TypeScript](../examples/typescript/apps/minipi/README.md), [Rust](../examples/rust/embedded/minipi/README.md) |
| Pick a model tier by cost, GPU label or tenant budget | Labels and placement, FSM for budget state | [resource_aware_inference (Go)](../examples/go/apps/resource_aware_inference/README.md), [llm_serving (Python)](../examples/python/apps/llm_serving/README.md) |
| Parallel inference with broadcast and reduce | Shard groups with collectives | [parallel_ai_inference (Python)](../examples/python/apps/parallel_ai_inference/README.md), [Rust](../examples/rust/apps/parallel_ai_inference/README.md), [mpi_collectives (Go)](../examples/go/apps/mpi_collectives/README.md) |
| Federated learning | Aggregator and client actors | [federated_learning (Go)](../examples/go/apps/federated_learning/README.md) |
| Supervise AI workers that fail | Links, monitors, supervision trees | [ai_monitor_link_supervision (Rust)](../examples/rust/apps/ai_monitor_link_supervision/README.md) |

Why actors suit agents:
- Each agent has its own state, mailbox and failure boundary. One crash restarts one agent, not the fleet.
- Idle agents cost nothing (`virtual_actor`).
- A `durability` facet or a workflow keeps finished LLM steps from running, and being paid for, twice.
- A bounded mailbox and the outbox give backpressure when a model is slow.
- The tenant on every call keeps one customer's agents and memory away from another's.

---

## 3. Distributed applications

| Use case | Features | Example |
|---|---|---|
| Bank account, wallet, ledger | GenServer, `durability`, virtual actors | [bank_account (Rust)](../examples/rust/embedded/bank_account/README.md), [Python](../examples/python/apps/bank_account/README.md), [TypeScript](../examples/typescript/apps/bank_account/README.md) |
| Order processing, approvals, sagas | Workflow actor, timers for escalation | [order_processing (Rust)](../examples/rust/embedded/order_processing/README.md), [document_approval (Rust)](../examples/rust/embedded/document_approval/README.md) |
| Game or user sessions, millions of ids | Virtual actors with idle passivation | [player_session (Rust)](../examples/rust/embedded/player_session/README.md) |
| Session idle timeouts and heartbeats | Delayed self-messages (`send-after`) | [session_manager (Rust WASM)](../examples/rust/apps/session_manager/README.md) |
| Chat rooms, presence, fan-out | Process groups, FSM, WebSocket thin clients | [chat_room (Rust)](../examples/rust/embedded/chat_room/README.md), [Go](../examples/go/apps/chat_room/README.md), [ws_chat_room (Go)](../examples/go/apps/ws_chat_room/README.md) |
| Webhook receiver or HTTP function (FaaS style) | REST route to an actor, tenant header | [webhook_handler (Rust)](../examples/rust/embedded/webhook_handler/README.md), [calculator (Rust WASM)](../examples/rust/apps/calculator/README.md) |
| Event processing, audit logs | GenEvent actors, supervision | [audit_log (Python)](../examples/python/apps/audit_log/README.md), [realtime_stream_processor (Rust)](../examples/rust/embedded/realtime_stream_processor/README.md), [event_analytics (Rust)](../examples/rust/embedded/event_analytics/README.md) |
| Reliable job queue with backpressure | Bounded mailbox, outbox relay, AIMD limiter, dead letters | [job_queue (Rust)](../examples/rust/embedded/job_queue/README.md), [job_queue_outbox (Go)](../examples/go/apps/job_queue_outbox/README.md) |
| Subscriptions, billing, scheduled tasks | `timer` and durable `reminder` facets | [timers (Rust)](../examples/rust/embedded/timers/README.md), [reminders (Rust)](../examples/rust/embedded/reminders/README.md) |
| Feature flags, config service | Persistent actor state | [feature_flags (Python)](../examples/python/apps/feature_flags/README.md) |
| Leader election with a distributed lock | Locks (this example is marked incomplete in its README) | [leader_election (Python)](../examples/python/apps/leader_election/README.md) |
| Rate limiter (one sliding window per client) | GenServer per key | [migrating_erlang_otp (Go)](../examples/go/apps/migrating_erlang_otp/README.md) |
| Static asset cache | Blob storage | [cdn_cache (Python)](../examples/python/apps/cdn_cache/README.md) |
| Byzantine fault-tolerant consensus | Application framework, supervised actors | [byzantine (Rust)](../examples/rust/embedded/byzantine/README.md) |
| Replay-safe side effects and an event log inside a guest | Guest durability API | [durable_journal (Go)](../examples/go/apps/durable_journal/README.md) |
| Scatter-gather with plain Rust concurrency (CSP ideas) | tokio, no framework features | [csp_channels (Rust)](../examples/rust/embedded/csp_channels/README.md) |

---

## 4. Data and compute pipelines

| Use case | Features | Example |
|---|---|---|
| Log, metrics and trace pipelines | Actor per stage, shard groups, windowed aggregation | [log_pipeline (Python)](../examples/python/apps/log_pipeline/README.md), [metrics_aggregation (Go)](../examples/go/apps/metrics_aggregation/README.md), [tracing_pipeline (Go)](../examples/go/apps/tracing_pipeline/README.md) |
| Change data capture | Event actors, fan-out to sinks | [cdc_pipeline (Go)](../examples/go/apps/cdc_pipeline/README.md) |
| Feature store | Shard-group key-value serving | [feature_store (Python)](../examples/python/apps/feature_store/README.md) |
| Web crawl with a shared frontier | TupleSpace work queue | [web_crawl (Go)](../examples/go/apps/web_crawl/README.md), [Rust](../examples/rust/embedded/web_crawl/README.md) |
| Parameter server, ring all-reduce | Shard groups, collectives | [parameter_server (Python)](../examples/python/apps/parameter_server/README.md), [ring_allreduce (Rust)](../examples/rust/apps/ring_allreduce/README.md) |
| Simulation: n-body, heat diffusion, matrix math | Shard groups, barrier, reduce | [nbody (Python)](../examples/python/apps/nbody/README.md), [heat_diffusion (Rust)](../examples/rust/embedded/heat_diffusion/README.md), [matrix_vector_mpi (Rust)](../examples/rust/embedded/matrix_vector_mpi/README.md) |
| Genomics pipelines | Workflow, elastic pools | [genomic_workflow_pipeline (Rust)](../examples/rust/embedded/genomic_workflow_pipeline/README.md) |
| Batch ML across nodes | Shard-group scatter-gather with node placement | [batch_image_classification (Rust)](../examples/rust/apps/batch_image_classification/README.md) |
| Parameter sweeps on an elastic pool | Pool checkout and check-in, TupleSpace queue | [migrating_merlin (Python)](../examples/python/apps/migrating_merlin/README.md) |

---

## 5. Migration guides from other systems

Each folder re-implements a sample from another system on PlexSpaces, so you can compare the models.

| From | Example |
|---|---|
| Temporal | [Go](../examples/go/apps/migrating_temporal/README.md), [Python](../examples/python/apps/migrating_temporal/README.md), [TypeScript](../examples/typescript/apps/migrating_temporal/README.md), [Rust](../examples/rust/embedded/migrating_temporal/README.md) |
| Erlang/OTP | [Go](../examples/go/apps/migrating_erlang_otp/README.md) |
| Ray | [Python](../examples/python/apps/migrating_ray/README.md) |
| Cloudflare Workers and Durable Objects | [Go](../examples/go/apps/migrating_cloudflare_workers/README.md), [Python](../examples/python/apps/migrating_cloudflare_workers/README.md), [TypeScript](../examples/typescript/apps/migrating_cloudflare_workers/README.md) |
| Dapr | [Go](../examples/go/apps/migrating_dapr/README.md) |
| Azure Durable Functions, AWS Step Functions | [TypeScript](../examples/typescript/apps/migrating_azure_durable_functions/README.md), [Python](../examples/python/apps/migrating_aws_step_functions/README.md) |
| Orleans, Restate | [Orleans](../examples/typescript/apps/migrating_orleans/README.md), [Restate](../examples/typescript/apps/migrating_restate/README.md) |

More are in [examples/README.md](../examples/README.md).

---

## 6. Limits

- **Firecracker isolation is partial.** VM lifecycle and CLI only. There is no in-VM runtime yet. See [architecture](architecture.md#3-the-five-pillars).
- **Exactly-once means exactly-once effect on the journal, not on the outside world.** A message in flight at a crash is replayed, so handlers must be safe to repeat. Wrap external calls with the side-effect helper (`ctx.run`). See [durability](durability.md).
- **Timers are lost on restart. Reminders are durable and fire at least once.**
- **Examples need their toolchains.** Go examples need TinyGo, Python ones `componentize-py`, TypeScript ones `jco`. Each example README has a `build.sh` and a `test.sh`.

Next: [usage](usage.md) for recipes, [getting-started](getting-started.md) for a first run.
