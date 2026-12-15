// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// PlexSpaces TypeScript SDK
//
// Build actors with minimal boilerplate via inheritance (mirrors Python SDK's decorators).

export { PlexSpacesActor, WorkflowActor } from "./actor.js";
export { decodeWitPayloadUtf8, encodeWitPayloadUtf8 } from "./wit-payload.js";
export {
  actor,
  gen_server_actor,
  event_actor,
  fsm_actor,
  workflow_actor,
  handler,
  init_handler,
  run_handler,
  signal_handler,
  query_handler,
  getActorDefinition,
} from "./decorators.js";
export { Host, ProcessGroups, TupleSpace, Channel, Outbox, host, pgFirst, pgFirstOrThrow, ServiceHttpClient, EventLog, ActorRef, getActorRef, RegistryObjectType } from "./host.js";
export { Tasks, TaskStatus } from "./tasks.js";
export type { SubmitOptions, TaskImports, TaskRecord, TaskResult } from "./tasks.js";
export { Durability } from "./durability.js";
export type { ActorEvent, DurabilityImports, JournalEvent, JournalReadResponse } from "./durability.js";
export type { ChannelMessage, DiscoverOptions, DiscoverPage, ObjectRegistration } from "./host.js";
export { ActorRouter } from "./router.js";
export {
  defaultRetryConfig,
  withRetry,
  type RetryConfig,
} from "./workflow.js";
export {
  LeaderWorkerClient,
  listWorkerNodeIds,
} from "./leader_worker.js";
export { ActorID } from "./actor_id.js";
export type {
  CreateShardGroupOptions, CreateShardGroupResult,
  ScatterGatherOptions, ScatterGatherResult, ShardQueryResult,
  BroadcastShardGroupOptions, ReduceShardGroupOptions, AllReduceShardGroupOptions,
  BarrierShardGroupOptions, MapShardGroupOptions, BulkUpdateShardGroupOptions,
  NodePlacementOptions,
} from "./shard_types.js";
export {
  WsThinClient,
  type ThinClientOptions,
  type ThinNodePingResult,
} from "./ws_thin_client.js";
export {
  AgentLoop,
  agentActor,
  defaultAgentConfig,
  type AgentConfig,
  type AgentStep,
  type AgentTrajectory,
  type AgentStepKind,
} from "./agent.js";
